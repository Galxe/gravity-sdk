# Longevity testnet upgrade

On chain `7771625`, the node schedules TestnetPostGamma for **2026-12-22
15:00 UTC (Unix time 1797951600)**. The binary overrides
`config.oracleTaskInstallTime` even when the field is missing. The first block
whose timestamp reaches or passes this time installs the Bridge before metadata.

The original v1.10.2 binary schedules activation for December 21 at 03:00 UTC.
The superseded 9110ae30 build schedules it for December 22 at 03:00 UTC.
Use a binary with the revised 15:00 UTC schedule. Editing Genesis alone
cannot change a binary's schedule. If a node ran across either earlier
boundary, compare its persisted block hash and state root with the canonical
chain before reusing its database. If they differ, keep signing disabled,
preserve the latest validator signing state and coordinate recovery from
a verified canonical checkpoint preceding the first divergence.

**Before starting a full node**, supply the approved `config.oracleTaskInstall`
object in your operator copy of [genesis.json](genesis.json). The repository
file alone lacks this object. All nodes must use the same `sourceId`,
`taskName`, `taskConfig`, `receiverCodeHash` and `trustedBridge`.
Reth rejects missing inputs or a mismatched Receiver hash at startup, even
before activation. Running `init` alone does not perform this check.

Upgrade all validators before activation. Verify the historical Gamma runtimes,
an empty Bridge source list, zero default and source-specific callbacks, and
a Receiver address with no code and zero nonce. A conflict prevents installation.

Use SDK catch-up to replay the activation block. Native Reth execution-stage
sync and ExEx backfill do not apply this migration. Do not downgrade after
activation. If an old binary executed past the boundary, verify the database
against canonical state before reuse. Later blocks never install the Bridge
retroactively.

Follow the
[rollout checklist](https://github.com/Galxe/mono-grav/issues/161) and
[installation checks](https://github.com/Galxe/mono-grav/issues/131) before
starting Bridge delivery.
