# Validator ordered recovery

This case reproduces the legacy weighted randomness stall with four real
validators and stake proportions `[1m, 1m, 0.7m, 1.3m]`. It requires a binary
containing the recovery changes, built with `api/failpoints`; it does not use
`randomness_disabled`, mocked shares, database edits, or the new rounding rule.

```sh
RUSTFLAGS="--cfg tokio_unstable" cargo build --bin gravity_node --profile quick-release --features api/failpoints
GRAVITY_RECOVERY_BINARY="$PWD/target/quick-release/gravity_node" python3 gravity_e2e/runner.py validator_ordered_recovery --force-init -x
```

An existing `target/debug/gravity_node` built with `api/failpoints` is also valid;
the hook does not require a release profile or build a binary. `api/failpoints`
enables both runtime injection and the `aptos-config` sanitizer's support for
test-only YAML failpoints. To run one
acceptance scenario, add `-k single-node1-repeated`, `-k dual-simultaneous`, or
`-k dual-staggered`. Each is an independent pytest parameter and result file.

The hook copies the supplied binary into suite artifacts and records its SHA256.
It rejects a genesis containing `dkgRoundingTime` or the invalid old spelling
`dkgQuorumRoundingTime`, verifies ports are
free, and configures `consensus::send::broadcast_sync_info=return` on every node,
including after restart. SyncInfoRequest handling stays enabled. The hook also enables INFO logging for these nodes, independent of the caller’s
RUST_LOG setting, so fresh configuration and commit evidence survives restarts. The test also
checks the failpoint endpoint, so a build without fault injection fails early.

A 30-second genesis epoch permits DKG startup. Normal governance transactions
set the following epoch to two hours to cover all three acceptance scenarios.
They pay the maximum of the RPC gas estimate, 100 gwei, and twice the latest base
fee: empty-block GPO estimates can fall below Gravity's 50 gwei fee floor. The
node's fee validation and the transactions' receipt checks remain enabled.
Before injecting a fault, the case
requires nonzero, matching randomness on every node, four DKG participants,
and each running node's `RandConfig` log containing `t: 4`, `n: 4`, and weights
`[1, 1, 1, 1]`. It never treats a new t=3 session as a successful recovery test.

The scenarios are separate acceptance dimensions:

- `single-node1-repeated`: pause node1's RandManager, wait for its feature-gated
  metadata pause marker, then pause `consensus::process_proposal_msg` before
  RoundManager can import newer QCs. Restart only node1 and repeat once more.
  Node2–node4 PIDs must stay unchanged. Before each restart, a healthy peer must
  return the selected target QC while node1 returns HTTP 404 for that same QC.
- `dual-simultaneous`: pause both node1 and node2 RandManagers, then run their
  restart operations concurrently. Node3 and node4 PIDs must stay unchanged.
- `dual-staggered`: pause both RandManagers, restart node1 to RPC readiness,
  wait five seconds, then restart node2. Node3 and node4 PIDs stay unchanged.

The fault blocks the RandManager immediately before ordered-block metadata,
including its share-request handling. A marker compiled only with `failpoints`
confirms that actor reached its pause before metadata/share side effects; the
single-node case then freezes only node1's RoundManager. Healthy validators
continue consensus until backpressure. Dual-node cases leave both faulty
nodes' RoundManagers running so the cluster can still order with quorum. Each scenario requires all healthy nodes to report vote
backpressure, each node's own committed height and ledger info to stay unchanged
for 20 seconds, and all healthy nodes' ledger infos to agree. All four nodes must
also agree on the hash and randomness at their common committed height. A paused
node may be one block behind because its preceding randomness decision was queued. Only faulty nodes restart, using their existing
storage and identity. Every node must commit the next common block within
180 seconds of the **first** restart request. Each restarted node must log an
active SyncInfo request response and retain a real legacy t=4 RandConfig.
Start and RPC-ready times for each restart are recorded in the evidence.
Recovery configuration and SyncInfo evidence is read only after a log byte offset
captured once the old PID has exited; old append-only or rotated log entries do
not count. New RandConfig lines are awaited within the same 180-second deadline.

Before restart, the highest healthy `ordered_round` observed in pending-latency
logs selects an existing pending target. Its round must exceed every stalled LI
round; each healthy node's block API must return the same full 64-hex consensus
ID, parent ID, and block number N, with N above every stalled execution height.
A run with no such target (or no missing node1 QC in the single-node case) fails
rather than silently testing a weaker recovery path.

Recovery also requires every node's **new** `commit blocks` log to contain that
original `(HashValue(full-ID), N)` pair and every execution height to reach N.
The test then compares Ethereum block N's execution hash and nonzero randomness
across all four nodes. The commit log's N connects consensus identity to the
execution block; consensus IDs are never compared directly with Ethereum hashes.
This demonstrates the original ordered target was committed, rather than merely
observing unrelated newer block production. Short display hashes do not count.

After each scenario's last recovery, five minutes of observation checks common
block hashes and nonzero randomness every five seconds and rejects a 30-second
stall. Each scenario must stay in the same epoch. Evidence, including failures,
is saved separately to `artifacts/recovery-single-node1-repeated.json`,
`artifacts/recovery-dual-simultaneous.json`, and
`artifacts/recovery-dual-staggered.json`. A successful repeated single-node run
does not satisfy either dual-node criterion. The expected full-suite runtime
is approximately 20–30 minutes after setup; explicit timeouts bound failures.

This suite is excluded from default discovery because it requires a special
binary and deliberately stalls consensus. The runner now cleans up only PIDs
from the selected cluster's PID files and checks the exact binary path before
sending a signal. It never uses host-wide process-name cleanup. The test uses
ports 28180–28263 and `/tmp/gravity-cluster-validator-ordered-recovery`; do not
run two instances of this same suite concurrently.

This file describes the acceptance criteria, not a claim that a run passed.
