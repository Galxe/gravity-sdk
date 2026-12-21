# Stage attested v1.10 releases for operator review

Future protected tags use an isolated, locked GitHub-hosted build and a
separate approval-gated staging job. CI attests both executables, the release
manifest and the GHCR digest. It reads back all eight uploaded files and
stops at a new draft. Existing releases and drafts are refused.

Use the manifest's exact Docker digest in place of a version alias.
The [release runbook](../release-security.md) covers configuration byte
checks, aggregate checksums and separate human approval before immutable
publication. Rollout requires the release environment and an approved way
to audit ruleset bypass actors. Existing releases and node behavior are unchanged.
