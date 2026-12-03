# fix: validate Testnet Oracle installation before node startup

[Reth's implementation record](https://github.com/Galxe/gravity-reth/blob/codex/gamma-bridge-hardfork/docs/changelogs/2026-12-03-check-oracle-install-at-startup.md) describes the failure cases and shared checks.

## Startup and recovery

The chainspec parser rejects a stale Receiver hash using the same runtime derivation as Reth's installer. `gravity_node` checks the installed runtimes before launching the execution pipe. The recovered execution checkpoint and account state come from the same read-only database snapshot. If the persisted block has reached the configured timestamp and the check fails, the error includes the block and points operators to checkpoint restoration or replay.

## Verification and rollout

`cargo test --locked -p gravity_node --bin gravity_node oracle_task_install_parser` covers the valid Testnet configuration, malformed fields, Sender/hash mismatch and the Mainnet scope. Full recovery and installation acceptance uses the updated Reth and SDK candidate on Gravity Dev. The SDK uses the v1.10 Reth revision and retains the #850 baseline.
