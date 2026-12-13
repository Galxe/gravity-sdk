# TestnetPostGamma installs the Testnet Bridge on v1.10

[Roadmap #161](https://github.com/Galxe/mono-grav/issues/161) tracks the rollout.
[Issue #131](https://github.com/Galxe/mono-grav/issues/131) covers the Testnet installation.
[Reth #469](https://github.com/Galxe/gravity-reth/pull/469) owns the transition and its validation.
The SDK retains the release branch's Gravity Aptos revision and #850 quorum verification.

Historical Gamma stays unchanged. TestnetPostGamma uses the existing installation keys.
[Mainnet #145](https://github.com/Galxe/mono-grav/issues/145) separately upgrades
to the final corrected contracts in one step, preserving the Receiver, Task,
callback, nonce and history.

## Startup

On chain `7771625`, configure `oracleTaskInstallTime` after `gammaTime` and supply
`oracleTaskInstall` with the source ID, task name, task bytes, Receiver runtime hash
and trusted bridge. Omitting both keys disables installation. Other networks ignore
these fields. The parser checks the Receiver hash against the source and bridge.
Roll out the same binary and checked configuration to all four validators before
T. The Testnet schedule registers TestnetPostGamma. At the start of the first block H
with `parent.timestamp < T <= block.timestamp`, Reth installs from the empty
Bridge state. H's metadata, epoch reconfiguration and user transactions all
see the new contracts. Begin Bridge delivery only after installation.
No public activation time is set here.

The installation verifies the contract runtimes in H. Later upgrades do not
require changing startup checks. SDK catch-up uses the same ordered block pipe as live execution.
Committed RPC replay uses the same crossing. Simulation skips the migration.

## Verification

Run `cargo test --locked -p gravity_node --bin gravity_node oracle_task_install_parser`.
Use the [Gravity DEV acceptance tools](https://github.com/Galxe/mono-grav/pull/189)
with the same node binary for the four callback messages and twelve installation
messages, including recovery from the original database. The public rollout needs
its own Sepolia inputs and source receipts.
