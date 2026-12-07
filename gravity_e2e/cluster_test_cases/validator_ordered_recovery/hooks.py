"""Install an explicit failpoints binary; never compile or touch other clusters."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
try:
    import tomllib
except ImportError:
    import tomli as tomllib


def pre_deploy(test_dir: Path, env: dict, pytest_args: list[str]):
    value = env.get("GRAVITY_RECOVERY_BINARY")
    if not value:
        raise RuntimeError("Set GRAVITY_RECOVERY_BINARY to a binary built with api/failpoints")
    binary = Path(value).expanduser().resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise RuntimeError(f"Not an executable recovery binary: {binary}")
    artifacts = test_dir / "artifacts"
    artifacts.mkdir(exist_ok=True)
    destination = artifacts / "gravity_node"
    if binary == destination.resolve():
        raise RuntimeError("Recovery binary must be outside generated suite artifacts")
    temporary = destination.with_suffix(".tmp")
    shutil.copy2(binary, temporary)
    os.replace(temporary, destination)
    digest = hashlib.sha256()
    with binary.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    (artifacts / "binary.json").write_text(json.dumps({
        "source": str(binary), "sha256": digest.hexdigest(),
    }, indent=2) + "\n")
    for summary in artifacts.glob("recovery-*.json"):
        summary.unlink()
    genesis = json.loads((artifacts / "genesis.json").read_text())
    forbidden = {"dkgRoundingTime", "dkgQuorumRoundingTime"}.intersection(genesis.get("config", {}))
    if forbidden:
        raise RuntimeError(f"Legacy t=4 fixture must omit rounding activation fields: {sorted(forbidden)}")


def pre_start(test_dir: Path, env: dict, pytest_args: list[str]):
    with (test_dir / "cluster.toml").open("rb") as source:
        config = tomllib.load(source)
    base = Path(config["cluster"]["base_dir"])
    for node in config["nodes"]:
        # Port conflicts must fail rather than query another suite's RPC.
        for key, port in node.items():
            if key.endswith("_port"):
                with socket.socket() as listener:
                    listener.bind(("127.0.0.1", int(port)))
        path = base / node["id"] / "config" / "validator.yaml"
        text = path.read_text()
        if "\nfailpoints:" in text:
            raise RuntimeError(f"Unexpected configured failpoints in {path}")
        text = text.replace("consensus:\n", "consensus:\n  vote_back_pressure_limit: 7\n", 1)
        text += '\nfailpoints:\n  "consensus::send::broadcast_sync_info": "return"\n'
        path.write_text(text)
        # Preserve evidence across restarts even when the invoking shell sets
        # RUST_LOG=warn; the acceptance assertions require consensus INFO logs.
        reth_path = base / node["id"] / "config" / "reth_config.json"
        reth = json.loads(reth_path.read_text())
        reth.setdefault("env_vars", {})["RUST_LOG"] = "info"
        reth_path.write_text(json.dumps(reth, indent=2) + "\n")
