# Longevity testnet upgrade

On chain `7771625`, the node schedules TestnetPostGamma for **2026-12-21
11:00 Beijing (03:00 UTC, Unix time 1797822000)**. The binary overrides
`config.oracleTaskInstallTime` even when the field is missing. The first block
whose timestamp reaches or passes this time installs the Bridge before metadata.

**Before starting a full node**, supply the approved `config.oracleTaskInstall`
object in your operator copy of [genesis.json](genesis.json). The repository
file alone lacks this object. All nodes must use the same `sourceId`,
`taskName`, `taskConfig`, `receiverCodeHash` and `trustedBridge`.
Reth rejects missing inputs or a mismatched Receiver hash at startup, even
before activation. Running `init` alone does not perform this check.

Upgrade all validators before activation. Follow the
[rollout checklist](https://github.com/Galxe/mono-grav/issues/161) and
[installation checks](https://github.com/Galxe/mono-grav/issues/131) before
starting Bridge delivery.
