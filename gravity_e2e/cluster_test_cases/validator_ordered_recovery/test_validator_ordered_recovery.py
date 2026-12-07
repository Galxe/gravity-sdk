"""Real weighted randomness: recover by restarting only the injected faulty validators."""
from __future__ import annotations

import asyncio
import hashlib
import json
import os
from pathlib import Path
import re
import time
import urllib.request
import urllib.error

import pytest
from eth_abi import encode
from web3 import Web3

from gravity_e2e.cluster.manager import Cluster
from gravity_e2e.utils import oracle_test_support as governance

SUITE = Path(__file__).resolve().parent
EPOCH_CONFIG = Web3.to_checksum_address("0x00000000000000000000000000000001625F1005")
RECONFIGURATION = Web3.to_checksum_address("0x00000000000000000000000000000001625F2003")
NODE_IDS = ("node1", "node2", "node3", "node4")
BLOCK_FAULT = "rand_manager::before_metadata"
BROADCAST_FAULT = "consensus::send::broadcast_sync_info"
PROPOSAL_FAULT = "consensus::process_proposal_msg"
PAUSE_MARKER = "E2E randomness metadata pause reached"
RECOVERY_SECONDS = 180
OBSERVATION_SECONDS = 300
LONG_EPOCH_MICROS = 7_200_000_000
RAND_CONFIG_LOGS = {}


def _api(cluster, node_id, path, payload=None):
    config = next(node for node in cluster.config["nodes"] if node["id"] == node_id)
    data = None if payload is None else json.dumps(payload).encode()
    request = urllib.request.Request(
        f"http://127.0.0.1:{config['https_port']}{path}", data=data,
        headers={"Content-Type": "application/json"},
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=5) as response:
        return json.load(response)


def _failpoint(cluster, node_id, name, actions):
    response = _api(cluster, node_id, "/set_failpoint", {"name": name, "actions": actions})
    assert response.get("response") == f"Set failpoint {name}", response


def _contract_u64(node, address, signature):
    return int.from_bytes(node.w3.eth.call({
        "to": address, "data": Web3.keccak(text=signature)[:4],
    }), "big")


def _epoch(node):
    return _contract_u64(node, RECONFIGURATION, "currentEpoch()")


def _pids(cluster):
    result = {}
    for node_id in NODE_IDS:
        pid = int(cluster.get_node(node_id).pid_file.read_text().strip())
        assert pid > 1
        os.kill(pid, 0)
        result[node_id] = pid
    return result


def _assert_peers_unchanged(cluster, original):
    current = _pids(cluster)
    assert {key: current[key] for key in original} == original, current


def _heights(cluster):
    return {node_id: cluster.get_node(node_id).get_block_number() for node_id in NODE_IDS}


def _logs(cluster, node_id):
    return sorted((cluster.base_dir / node_id / "consensus_log").glob("validator.log*"))


def _log_offsets(cluster, node_id):
    # Follow file identity across rotation so a renamed old log cannot be
    # mistaken for bytes emitted by the restarted process.
    result = {}
    for path in _logs(cluster, node_id):
        stat = path.stat()
        result[(stat.st_dev, stat.st_ino)] = stat.st_size
    return result


def _log_text(cluster, node_id, offsets=None):
    chunks = []
    for path in _logs(cluster, node_id):
        with path.open("rb") as source:
            stat = os.fstat(source.fileno())
            start = (max(0, stat.st_size - 8_000_000) if offsets is None
                     else offsets.get((stat.st_dev, stat.st_ino), 0))
            # A logger may truncate its file on restart; in that case start at zero.
            source.seek(start if start <= stat.st_size else 0)
            chunks.append(source.read().decode(errors="replace"))
    return "\n".join(chunks)


def _log_u64(line, field):
    # Aptos log output can be JSON structured fields or human-readable key=value.
    match = re.search(rf'(?<![A-Za-z_]){re.escape(field)}["\\]*\s*[:=]\s*["\\]*(\d+)', line)
    return int(match.group(1)) if match else None


def _commit_identities(text):
    identities = set()
    for line in text.splitlines():
        if "commit blocks:" in line:
            identities.update(
                (block_id.lower(), int(number))
                for block_id, number in re.findall(
                    r'\(HashValue\((?:0x)?([0-9a-fA-F]{64})\),\s*(\d+)\)', line,
                )
            )
    return identities


def _consensus_identity(block):
    block_id = block["block_id"].removeprefix("0x").lower()
    parent_id = block["parent_id"].removeprefix("0x").lower()
    assert re.fullmatch(r"[0-9a-f]{64}", block_id), block
    assert re.fullmatch(r"[0-9a-f]{64}", parent_id), block
    assert block["block_number"] is not None, block
    return {"epoch": int(block["epoch"]), "round": int(block["round"]),
            "block_id": block_id, "parent_id": parent_id, "block_number": int(block["block_number"])}


async def _wait_for_metadata_pause(cluster, node_id, offsets, epoch):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        for line in _log_text(cluster, node_id, offsets).splitlines():
            if PAUSE_MARKER in line and _log_u64(line, "epoch") == epoch:
                return line
        await asyncio.sleep(0.05)
    raise AssertionError(f"{node_id}: configured randomness pause was never reached")


def _pending_target(cluster, peers, offsets, epoch, stall, require_node1_gap):
    candidates = []
    for node_id in peers:
        for line in _log_text(cluster, node_id, offsets[node_id]).splitlines():
            if "Pipeline pending latency on proposal creation" in line:
                ordered = _log_u64(line, "ordered_round")
                if ordered is not None:
                    candidates.append((ordered, node_id, line))
    assert candidates, "no healthy peer's pending ordering frontier was observed"
    ordered_round, source, log = max(candidates)
    assert ordered_round > max(int(li["round"]) for li in stall["ledgerInfos"].values()), log
    targets = {
        node_id: _consensus_identity(_api(cluster, node_id, f"/consensus/block/{epoch}/{ordered_round}"))
        for node_id in peers
    }
    target = targets[source]
    assert all(block == target for block in targets.values()), targets
    assert target["epoch"] == epoch and target["round"] == ordered_round
    assert target["block_number"] > max(stall["heights"].values()), target
    gap = False
    if require_node1_gap:
        # The same API must return a certified block on a healthy peer and 404
        # on node1; otherwise this run did not exercise certificate catch-up.
        _api(cluster, source, f"/consensus/qc/{epoch}/{ordered_round}")
        try:
            _api(cluster, "node1", f"/consensus/qc/{epoch}/{ordered_round}")
        except urllib.error.HTTPError as error:
            assert error.code == 404, f"unexpected missing-QC response: {error}"
            gap = True
        assert gap, "node1 already has the target QC; active missing-certificate recovery was not exercised"
    return {"identity": target, "healthyCopies": targets, "frontierLog": log,
            "node1MissingQc": gap}


def _legacy_config_log(cluster, node_id, epoch, offsets=None, required=True):
    # Configuration is immutable for this PID/epoch. Keep the original observed
    # startup log when healthy peers rotate their logs during later scenarios.
    cache_key = (str(cluster.base_dir), node_id, _pids(cluster)[node_id], epoch)
    # Recovery evidence must come from this restart's new bytes, even if a
    # matching PID/epoch cache entry happens to exist. Startup RPC readiness
    # does not imply that the ConsensusEngine has logged its RandConfig yet.
    if offsets is None and cache_key in RAND_CONFIG_LOGS:
        return RAND_CONFIG_LOGS[cache_key]
    for line in reversed(_log_text(cluster, node_id, offsets).splitlines()):
        if f"start_new_epoch: epoch={epoch}, rand_config=Some" in line:
            assert re.search(r"ThresholdConfig\s*\{\s*t:\s*4,\s*n:\s*4", line), line
            assert re.search(r"weight:\s*\[1,\s*1,\s*1,\s*1\]", line), line
            RAND_CONFIG_LOGS[cache_key] = line
            return line
    if required:
        raise AssertionError(f"{node_id}: no real legacy 4/4 RandConfig log for epoch {epoch}")
    return None


def _agree_at_height(cluster, height):
    blocks = {node_id: cluster.get_node(node_id).w3.eth.get_block(height) for node_id in NODE_IDS}
    hashes = {Web3.to_hex(block["hash"]) for block in blocks.values()}
    randomness = {Web3.to_hex(block.get("mixHash", block.get("mix_hash"))) for block in blocks.values()}
    assert len(hashes) == 1, f"canonical hash disagreement at {height}: {hashes}"
    assert len(randomness) == 1 and next(iter(randomness)) != "0x" + "00" * 32, (
        f"missing/different real randomness at {height}: {randomness}"
    )
    return {"height": height, "hash": next(iter(hashes)), "randomness": next(iter(randomness))}


def _database_identity(cluster, node_id):
    import yaml
    config = yaml.safe_load((cluster.base_dir / node_id / "config" / "validator.yaml").read_text())
    directory = Path(config["storage"]["dir"])
    assert (directory / "secure_storage.json").is_file(), "persisted consensus safety storage is missing"
    assert any(directory.rglob("CURRENT")), "no persisted RocksDB database to recover"
    identity = cluster.base_dir / node_id / "config" / "identity.yaml"
    return {
        "storage": str(directory), "inode": directory.stat().st_ino,
        "identitySha256": hashlib.sha256(identity.read_bytes()).hexdigest(),
    }


async def _warm_up(cluster):
    node1 = cluster.get_node("node1")
    # Short first epoch supplies real DKG. All parameterized scenarios then
    # run in one long epoch; no epoch reset may mask recovery behavior.
    if _contract_u64(node1, EPOCH_CONFIG, "epochIntervalMicros()") != LONG_EPOCH_MICROS:
        # Empty-block GPO estimates may be zero. Pay above Gravity's 50 gwei
        # floor without changing transaction-pool or execution validation.
        gas_price = max(
            node1.w3.eth.gas_price, 100_000_000_000,
            2 * (node1.w3.eth.get_block("latest").get("baseFeePerGas") or 0),
        )
        receipt = await governance.execute_governance_proposal(
            node1.w3, governance.faucet_voting_pool(node1.w3), [EPOCH_CONFIG],
            [Web3.keccak(text="setForNextEpoch(uint64)")[:4] + encode(["uint64"], [LONG_EPOCH_MICROS])],
            "validator-ordered-recovery-long-epoch",
            gas_price=gas_price,
        )
        assert receipt["status"] == 1
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        heights = _heights(cluster)
        epochs = {_epoch(cluster.get_node(node_id)) for node_id in NODE_IDS}
        if len(epochs) == 1 and all(
            _contract_u64(cluster.get_node(n), EPOCH_CONFIG, "epochIntervalMicros()") == LONG_EPOCH_MICROS
            for n in NODE_IDS
        ):
            height = min(heights.values())
            block = node1.w3.eth.get_block(height)
            if height > 2 and Web3.to_hex(block.get("mixHash", block.get("mix_hash"))) != "0x" + "00" * 32:
                epoch = epochs.pop()
                # The reconfiguration transaction commits before every
                # ConsensusEngine finishes installing/logging the new epoch.
                logs = {
                    node_id: _legacy_config_log(cluster, node_id, epoch, required=False)
                    for node_id in NODE_IDS
                }
                if all(logs.values()):
                    statuses = []
                    for node_id in NODE_IDS:
                        try:
                            statuses.append(_api(cluster, node_id, "/dkg/status"))
                        except urllib.error.HTTPError as error:
                            # A committed reconfiguration can precede the
                            # config provider's view at that exact LI height.
                            if error.code != 404:
                                raise
                            break
                    if len(statuses) == len(NODE_IDS):
                        assert all(status["participating_nodes"] == 4 for status in statuses), statuses
                        # Contract state and RandConfig may enter the next epoch
                        # before its first commit. Start the fault only after
                        # every durable LI belongs to the tested epoch.
                        if all(int(status["epoch"]) == epoch and int(status["round"]) > 0
                               for status in statuses):
                            return epoch, _agree_at_height(cluster, height), logs
        await asyncio.sleep(1)
    raise AssertionError("real DKG/legacy t=4 randomness did not start on all four nodes")


async def _wait_for_stall(cluster, peers, offsets, epoch):
    deadline = time.monotonic() + 120
    previous = None
    unchanged_since = time.monotonic()
    while time.monotonic() < deadline:
        _assert_peers_unchanged(cluster, peers)
        assert {_epoch(cluster.get_node(n)) for n in NODE_IDS} == {epoch}
        heights = _heights(cluster)
        ledger_infos = {node_id: _api(cluster, node_id, "/consensus/latest_ledger_info") for node_id in NODE_IDS}
        snapshot = (heights, ledger_infos)
        if snapshot != previous:
            previous, unchanged_since = snapshot, time.monotonic()
        pressure = {
            node_id: "Vote back pressure is set" in _log_text(cluster, node_id, offsets[node_id])
            for node_id in peers
        }
        healthy_commits = {
            (ledger_infos[node_id]["epoch"], ledger_infos[node_id]["round"],
             ledger_infos[node_id]["block_number"], ledger_infos[node_id]["block_hash"])
            for node_id in peers
        }
        if all(pressure.values()) and len(healthy_commits) == 1 and time.monotonic() - unchanged_since >= 20:
            # Pausing RandManager can race its previous decision_rx event. The
            # faulty process may legitimately remain one committed block behind.
            # Require every frontier to stay stable, healthy LIs to agree, and
            # all nodes to agree at a common committed height instead of equality.
            common_height = min(min(heights.values()), *(int(info["block_number"]) for info in ledger_infos.values()))
            return {"heights": heights, "ledgerInfos": ledger_infos,
                    "commonBlock": _agree_at_height(cluster, common_height),
                    "backpressure": pressure, "stableSeconds": 20}
        await asyncio.sleep(1)
    raise AssertionError(f"did not reproduce stable committed frontiers/backpressure: snapshot={previous}")


async def _recover_once(cluster, peers, epoch, attempt, fault_nodes, restart_mode):
    offsets = {node_id: _log_offsets(cluster, node_id) for node_id in NODE_IDS}
    for node_id in fault_nodes:
        _failpoint(cluster, node_id, BLOCK_FAULT, "pause")
    pause_markers = {}
    for node_id in fault_nodes:
        pause_markers[node_id] = await _wait_for_metadata_pause(cluster, node_id, offsets[node_id], epoch)
    if restart_mode == "single":
        # Rand must be parked first: otherwise its RequestShare handler can
        # synthesize the missing share even while RoundManager is stopped.
        _failpoint(cluster, "node1", PROPOSAL_FAULT, "pause")
    stall = await _wait_for_stall(cluster, peers, offsets, epoch)
    pending_target = _pending_target(cluster, peers, offsets, epoch, stall, restart_mode == "single")
    old_pids = {node_id: _pids(cluster)[node_id] for node_id in fault_nodes}
    db_before = {node_id: _database_identity(cluster, node_id) for node_id in fault_nodes}
    before_height = max(stall["heights"].values())
    recovery_offsets = {node_id: _log_offsets(cluster, node_id) for node_id in NODE_IDS}
    started = time.monotonic()
    restart_events = []

    async def restart(node_id):
        event = {"node": node_id, "startedSeconds": round(time.monotonic() - started, 3)}
        restart_events.append(event)
        node = cluster.get_node(node_id)
        assert await node.stop(), f"{node_id} did not stop before restart"
        # Capture the append-only log boundary after the old PID has exited.
        # Every accepted RandConfig/SyncInfo line must now belong to the new run.
        recovery_offsets[node_id] = _log_offsets(cluster, node_id)
        await asyncio.sleep(0.5)
        assert await node.start(rpc_timeout=90), f"{node_id} restart failed"
        event["rpcReadySeconds"] = round(time.monotonic() - started, 3)

    # Runtime pauses disappear only in the restarted processes. YAML continues
    # suppressing standalone SyncInfo broadcasts in all three restart modes.
    if restart_mode == "simultaneous":
        await asyncio.gather(*(restart(node_id) for node_id in fault_nodes))
    else:
        for index, node_id in enumerate(fault_nodes):
            if index:
                await asyncio.sleep(5)
            await restart(node_id)
            _assert_peers_unchanged(cluster, peers)
    new_pids = {node_id: _pids(cluster)[node_id] for node_id in fault_nodes}
    assert all(new_pids[node_id] != old_pids[node_id] for node_id in fault_nodes)
    _assert_peers_unchanged(cluster, peers)
    db_after = {node_id: _database_identity(cluster, node_id) for node_id in fault_nodes}
    assert db_before == db_after, "restart replaced persistent state or identity"
    restarted_configs = {}
    first_commit_seconds = None
    target = pending_target["identity"]
    target_identity = (target["block_id"], target["block_number"])
    deadline = started + RECOVERY_SECONDS
    while time.monotonic() < deadline:
        _assert_peers_unchanged(cluster, peers)
        assert {_epoch(cluster.get_node(n)) for n in NODE_IDS} == {epoch}
        heights = _heights(cluster)
        if first_commit_seconds is None and min(heights.values()) > before_height:
            first_commit_seconds = round(time.monotonic() - started, 3)
        for node_id in fault_nodes:
            if node_id not in restarted_configs:
                line = _legacy_config_log(
                    cluster, node_id, epoch, recovery_offsets[node_id], required=False,
                )
                if line is not None:
                    restarted_configs[node_id] = line
        requested_sync_info = all(
            "advancing block sync from peer" in _log_text(cluster, node_id, recovery_offsets[node_id])
            for node_id in fault_nodes
        )
        committed_original = {
            node_id: target_identity in _commit_identities(_log_text(cluster, node_id, recovery_offsets[node_id]))
            for node_id in NODE_IDS
        }
        if (min(heights.values()) >= target["block_number"] and requested_sync_info and
                len(restarted_configs) == len(fault_nodes) and all(committed_original.values())):
            return {
                "attempt": attempt, "faultNodes": list(fault_nodes), "restartMode": restart_mode,
                "stall": stall, "oldPids": old_pids, "newPids": new_pids,
                "databases": db_after, "restartEvents": restart_events, "pauseMarkers": pause_markers,
                "restartedRandConfigs": restarted_configs, "pendingTarget": pending_target,
                "originalTargetCommitted": committed_original,
                "firstCommitSeconds": first_commit_seconds,
                "targetCommitSeconds": round(time.monotonic() - started, 3),
                "firstBlock": _agree_at_height(cluster, before_height + 1),
                "originalTargetExecutionBlock": _agree_at_height(cluster, target["block_number"]),
            }
        await asyncio.sleep(1)
    raise AssertionError(f"no common new commit within {RECOVERY_SECONDS}s after {restart_mode} restart of {fault_nodes}")


@pytest.mark.asyncio
@pytest.mark.randomness
@pytest.mark.longrun
@pytest.mark.parametrize(
    "fault_nodes,restart_mode,attempt_count",
    [
        pytest.param(("node1",), "single", 2, id="single-node1-repeated"),
        pytest.param(("node1", "node2"), "simultaneous", 1, id="dual-simultaneous"),
        pytest.param(("node1", "node2"), "staggered", 1, id="dual-staggered"),
    ],
)
async def test_faulty_validator_restart_recovers_legacy_weighted_randomness(
    cluster: Cluster, fault_nodes, restart_mode, attempt_count,
):
    assert set(cluster.nodes) == set(NODE_IDS), "this fixture requires exactly four validators"
    scenario = "single-node1-repeated" if restart_mode == "single" else f"dual-{restart_mode}"
    evidence = {"scenario": scenario, "faultNodes": list(fault_nodes), "restartMode": restart_mode,
                "status": "failed", "attempts": [], "samples": []}
    peers = {key: value for key, value in _pids(cluster).items() if key not in fault_nodes}
    evidence["peerPids"] = peers
    try:
        for node_id in NODE_IDS:
            _failpoint(cluster, node_id, BROADCAST_FAULT, "return")
        epoch, initial, configs = await _warm_up(cluster)
        evidence.update({"epoch": epoch, "initial": initial, "effectiveRandConfigs": configs})
        for attempt in range(1, attempt_count + 1):
            evidence["attempts"].append(await _recover_once(
                cluster, peers, epoch, attempt, fault_nodes, restart_mode,
            ))
        last_height = min(_heights(cluster).values())
        observed_since = last_progress = time.monotonic()
        while time.monotonic() - observed_since < OBSERVATION_SECONDS:
            _assert_peers_unchanged(cluster, peers)
            assert {_epoch(cluster.get_node(n)) for n in NODE_IDS} == {epoch}
            height = min(_heights(cluster).values())
            if height > last_height:
                evidence["samples"].append(_agree_at_height(cluster, height))
                last_progress, last_height = time.monotonic(), height
            assert time.monotonic() - last_progress < 30, "chain stalled again during five-minute observation"
            await asyncio.sleep(5)
        evidence.update({"status": "passed", "observationSeconds": round(time.monotonic() - observed_since, 3)})
    finally:
        # Failed runs preserve evidence. Runner cleanup is scoped to this suite's PID files.
        (SUITE / "artifacts").mkdir(exist_ok=True)
        (SUITE / "artifacts" / f"recovery-{scenario}.json").write_text(json.dumps(evidence, indent=2) + "\n")


def test_restart_config_evidence_excludes_append_only_history(tmp_path, monkeypatch):
    from types import SimpleNamespace

    cluster = SimpleNamespace(base_dir=tmp_path)
    directory = tmp_path / "node1" / "consensus_log"
    directory.mkdir(parents=True)
    log = directory / "validator.log"
    config = "start_new_epoch: epoch=9, rand_config=Some(RandConfig { wconfig: WeightedConfig { tc: ThresholdConfig { t: 4, n: 4 }, weight: [1, 1, 1, 1] } })"
    old_line = "old-process " + config
    new_line = "new-process " + config
    log.write_text(old_line + "\n")
    monkeypatch.setitem(globals(), "_pids", lambda _: {"node1": 12345})
    offsets = _log_offsets(cluster, "node1")
    # Even a cache hit for the newly observed PID cannot stand in for fresh bytes.
    assert _legacy_config_log(cluster, "node1", 9) == old_line
    assert _legacy_config_log(cluster, "node1", 9, offsets, required=False) is None
    # Rotating the old append-only file must not relabel its history as new.
    log.rename(directory / "validator.log.1")
    log.touch()
    assert _legacy_config_log(cluster, "node1", 9, offsets, required=False) is None
    with log.open("a") as output:
        output.write(new_line + "\n")
    assert _legacy_config_log(cluster, "node1", 9, offsets, required=False) == new_line


@pytest.mark.asyncio
async def test_stall_accepts_faulty_validator_with_queued_previous_commit(monkeypatch):
    from types import SimpleNamespace

    cluster = SimpleNamespace(get_node=lambda node_id: node_id)
    peers = {"node2": 2, "node3": 3, "node4": 4}
    heights = {"node1": 10, "node2": 11, "node3": 11, "node4": 11}
    clock = [0.0]

    async def advance_clock(_):
        clock[0] += 1

    def ledger_info(_, node_id, path):
        height = heights[node_id]
        return {"epoch": 9, "round": height, "block_number": height, "block_hash": str(height)}

    monkeypatch.setitem(globals(), "time", SimpleNamespace(monotonic=lambda: clock[0]))
    monkeypatch.setitem(globals(), "asyncio", SimpleNamespace(sleep=advance_clock))
    monkeypatch.setitem(globals(), "_assert_peers_unchanged", lambda *_: None)
    monkeypatch.setitem(globals(), "_epoch", lambda _: 9)
    monkeypatch.setitem(globals(), "_heights", lambda _: heights)
    monkeypatch.setitem(globals(), "_api", ledger_info)
    monkeypatch.setitem(globals(), "_log_text", lambda *_: "Vote back pressure is set")
    monkeypatch.setitem(globals(), "_agree_at_height", lambda _, height: {"height": height})
    result = await _wait_for_stall(cluster, peers, {node_id: {} for node_id in NODE_IDS}, 9)
    assert result["heights"]["node1"] == 10
    assert result["ledgerInfos"]["node2"]["block_number"] == 11
    assert result["commonBlock"]["height"] == 10
    assert result["stableSeconds"] == 20


def test_pending_identity_parser_requires_full_hash_and_matching_number():
    full_id = "ab" * 32
    line = json.dumps({"message": f"commit blocks: [(HashValue({full_id}), 42)]"})
    assert _commit_identities(line) == {(full_id, 42)}
    assert (full_id, 43) not in _commit_identities(line)
    assert not _commit_identities("commit blocks: [(HashValue(abcd1234), 42)]")
    assert _log_u64('{"data":{"ordered_round":"20608"}}', "ordered_round") == 20608
    assert _log_u64("oldest_not_committed_round=20607 ordered_round=20608", "ordered_round") == 20608
    assert _log_u64('{"epoch":206,"first_round":8,"message":"E2E randomness metadata pause reached"}', "epoch") == 206
