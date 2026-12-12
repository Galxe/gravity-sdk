# Delta installs the Testnet Bridge on v1.10

[Roadmap #161](https://github.com/Galxe/mono-grav/issues/161) tracks the rollout.
[Issue #131](https://github.com/Galxe/mono-grav/issues/131) covers the Testnet installation.
[Reth #469](https://github.com/Galxe/gravity-reth/pull/469) owns the transition and its validation.
The SDK retains the release branch's Gravity Aptos revision and #850 quorum verification.

Historical Gamma stays unchanged. Delta uses the existing installation keys.
[Mainnet #145](https://github.com/Galxe/mono-grav/issues/145) separately upgrades
to the final corrected contracts in one step, preserving the Receiver, Task,
callback, nonce and history.

## Startup

On chain `7771625`, configure `oracleTaskInstallTime` after `gammaTime` and supply
`oracleTaskInstall` with the source ID, task name, task bytes, Receiver runtime hash
and trusted bridge. Omitting both keys disables installation. Other networks ignore
these fields. The parser checks the Receiver hash against the source and bridge.
Roll out the same binary and checked configuration to all four validators before
T. The chain spec parses Delta once. The first eligible block with the Gamma
NativeOracle installs at block end from the empty Bridge state. Transactions see
the new contracts in the next block. Later blocks skip installation by code hash.
No public activation time is set here.

At startup the node checks the recovered execution header and account state in
one database snapshot. A checkpoint at or beyond activation must contain the expected
NativeOracle, OracleTaskConfig and Receiver runtimes. A node that missed installation must restore a valid checkpoint
or replay from before activation. Later governance changes to the task or callback
remain valid. The execution hook has no independent parent-time check. Standalone
history replay must use a verified starting state because feeding a missed
post-T Gamma state directly to the hook could cause late installation.

## Verification

Run `cargo test --locked -p gravity_node --bin gravity_node oracle_task_install_parser`.
Use the [Gravity DEV acceptance tools](https://github.com/Galxe/mono-grav/pull/189)
with the same node binary for the four callback messages and twelve installation
messages, including recovery from the original database. The public rollout needs
its own Sepolia inputs and source receipts.
