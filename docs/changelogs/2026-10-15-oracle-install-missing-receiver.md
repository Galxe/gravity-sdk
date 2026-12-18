# TestnetPostGamma installs the Testnet Bridge on v1.10

[Roadmap #161](https://github.com/Galxe/mono-grav/issues/161) tracks the rollout.
[Issue #131](https://github.com/Galxe/mono-grav/issues/131) covers the Testnet installation.
[Reth #469](https://github.com/Galxe/gravity-reth/pull/469) owns the transition and its validation.
SDK Rust sources match `branch-v1.10`, including #850 quorum verification.
Both manifests and the lockfile pin Reth. The Gravity Aptos revision stays unchanged.

Historical Gamma stays unchanged. TestnetPostGamma uses the existing installation keys.
[Mainnet #145](https://github.com/Galxe/mono-grav/issues/145) separately upgrades
to the final corrected contracts in one step, preserving the Receiver, Task,
callback, nonce and history.

## Startup

On chain `7771625`, the SDK pins TestnetPostGamma to **2026-12-21 11:00 Beijing
(03:00 UTC, Unix time 1797822000)**. The binary overrides a missing or
conflicting `oracleTaskInstallTime`. Every full node must supply the same
`oracleTaskInstall` object in its genesis, including the source ID, task name,
task bytes, Receiver runtime hash and trusted bridge. See the
[operator instructions](../../genesis/testnet/README.md) before upgrading.
Other networks do not schedule TestnetPostGamma. Reth checks the configuration and derived Receiver hash in
`GravityExecutorBuilder::build_evm`, after database initialization and before
the transaction pool and network start. Standalone `init` skips this check.

Roll out the same binary and checked configuration to all four validators before
T. The Testnet schedule registers TestnetPostGamma. At the start of the first block H
with `parent.timestamp < T <= block.timestamp`, Reth installs from the empty
Bridge state. H's metadata, epoch reconfiguration and user transactions all
see the new contracts. Begin Bridge delivery only after installation.

The installation verifies the contract runtimes in H. Later upgrades do not
require changing startup checks. SDK catch-up uses the same ordered block pipe as live execution.
Committed RPC replay uses the same crossing. Simulation skips the migration.

## Verification

Use the Reth node startup tests in [#469](https://github.com/Galxe/gravity-reth/pull/469).
Check that the full node rejects malformed inputs and a stale Receiver hash.
Use the [Gravity DEV acceptance tools](https://github.com/Galxe/mono-grav/pull/189)
with the same node binary for the four callback messages and twelve installation
messages, including recovery from the original database. The public rollout needs
its own Sepolia inputs and source receipts.
