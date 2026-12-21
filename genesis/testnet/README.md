# Longevity testnet upgrade

On chain `7771625`, the node schedules TestnetPostGamma for **2026-12-22
11:00 Beijing (03:00 UTC, Unix time 1797908400)**. The binary overrides
`config.oracleTaskInstallTime` even when the field is missing. The first block
whose timestamp reaches or passes this time installs the Bridge before metadata.

The v1.10.2 binary uses the previous deadline (December 21 at 03:00 UTC).
Use a binary with the revised schedule. Editing the Genesis time alone
cannot change the schedule in v1.10.2. If a node crossed the old boundary
with v1.10.2, compare its block hash and state root with the canonical chain
before reusing its database. Keep the latest validator signing state during
recovery.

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
