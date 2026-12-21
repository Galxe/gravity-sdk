# Attested release drafts for v1.10

The [release workflow](../.github/workflows/release.yml) ends with **a new,
verified draft**. Only an authorized human publishes it. Publishing locks
the attachments immediately under GitHub's [immutable release policy](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases).
Create the protected tag first. Never pre-create a Release or draft.

## Required platform setup

**Rollout is blocked.** At the last platform review only the `default`
environment was visible. The required `release` environment still needs
configuration. The policy App also lacks the visibility required to audit
the tag rules. This change applies no settings and grants no exception.

- Require reviewed source and workflow changes. Separately restrict who
  can **create** version tags. Apply and read back the
  [tag ruleset](../scripts/release/tag-ruleset.json) or an active matching
  policy with explicit `refs/tags/v*`, no exclusions, no bypass actors and
  both update and deletion restrictions. The audit accepts this narrow
  form. An inherited catch-all rule alone does not satisfy the checker.
  Keep immutable releases enabled.
- Create `release` with required independent reviewers, prevent self-review,
  disable admin bypass and allow only the custom tag policy `v*`.
  Require platform support for attestations and these protections.
- The candidate App uses `RELEASE_POLICY_APP_ID` and
  `RELEASE_POLICY_APP_PRIVATE_KEY` for short-lived installation tokens
  scoped to this repository with Administration read and Environments
  read. The former can read immutable settings. The
  [ruleset API](https://docs.github.com/en/rest/repos/rules#get-a-repository-ruleset)
  exposes `bypass_actors` only with ruleset-write visibility. An omitted
  list fails closed. An owner must approve an isolated audit design with
  sufficient visibility and review key scope and rotation before rollout.
  Do not silently grant a workflow write access to rulesets. The policy
  job runs **before** environment approval, so an environment-only key
  cannot supply that job. The App key does not sign the build.
- Allow the pinned actions, GitHub-hosted Ubuntu 22.04 runners and GHCR
  writes to `ghcr.io/galxe/gravity_node`. Verify runner availability,
  storage, memory, build duration and CLI support in a controlled trial.
  Disable historical shared-runner publication and old-tag dispatch by
  platform policy. Old tags retain their old workflows and proofs cannot
  be added retroactively to their binaries.

## Build and staging

Use a fresh reviewed version tag pointing directly to the approved commit
or a single annotated tag for it. The tag push triggers CI. A manual
dispatch must select the same existing protected tag as ref and input.
Runs for a ref serialize. PRs run offline helper tests only in this workflow.

Policy, test and build jobs have read-only repository tokens. Policy checks
the live settings with its separate App identity. A fresh hosted VM builds
the locked quick-release binaries with the pinned Rust toolchain, isolated
Cargo and Rustup directories and no shared cache. The GLIBC ceiling is
2.35. The runtime-host-binary Docker target tests both version commands
and curl and compares both executables byte for byte. This cannot establish
node health or bit-for-bit reproducibility across runner and base image changes.

Review the exact tag, SHA, run, dependencies and candidate **before**
approving the `release` environment. Staging alone has contents, packages,
attestations and OIDC write permissions. It fetches the exact Actions
artifact ID, rechecks policy and refuses existing drafts and releases.
It pushes a potentially public image **before draft review**, using only
`sha-<commit>-run-<id>-attempt-<attempt>`. It pulls the pushed digest back
and checks the image ID. Neither a version alias nor `latest` is written.

CI signs both binaries, the OCI digest and the v1 manifest with GitHub
Actions OIDC. The manifest records repository, workflow, tag, source
commit, run ID, attempt, both binary hashes and image name and digest.
The helper verifies all four SLSA v1 subjects, creates a draft, uploads by
its new ID, reads back every attachment by asset ID and checks every
SHA-256. It confirms the tag and `draft=true` again and prints the draft ID.
There is no publication or Latest step. If any check fails, stop. Preserve
the run, draft ID and any orphaned image for investigation. Never overwrite
files, move tags or rerun against a partial draft. Use a fresh reviewed
version for corrected content.

## Review and complete the draft

Use a trusted checkout of the reviewed source and a private working
directory. Get `TAG`, the full lowercase `COMMIT`, and both configuration
SHA-256 pins from independent approval records. Confirm the logged draft
ID, tag, target SHA, run ID and attempt against GitHub. Download its eight
attachments into an empty `$WORK/ci` directory, preserving names.

- `gravity_node`, `gravity_cli`, `gravity_node.sha256`, `gravity_cli.sha256`
- `release-manifest.json`, `binary-provenance.jsonl`,
  `manifest-provenance.jsonl`, `image-provenance.jsonl`

Use authenticated GitHub CLI and GHCR access for proof verification.
Even saved bundles can require online trust metadata and OCI access.
The exact certificate identity is
`https://github.com/Galxe/gravity-sdk/.github/workflows/release.yml@refs/tags/<tag>`.
The helper pins the repository, source ref, source and signer commit,
SLSA v1 predicate and GitHub-hosted runners. It uses a single exact
`--cert-identity` selector. Combining mutually exclusive workflow selectors
breaks some CLI versions. An unsupported verifier or missing proof stops review.

```bash
set -euo pipefail
tool=scripts/release/release.py
identity=(--tag "$TAG" --commit "$COMMIT")
pins=(--genesis-sha256 "$GENESIS_SHA256" --relayer-sha256 "$RELAYER_SHA256")
python3 "$tool" verify-proofs --directory "$WORK/ci" "${identity[@]}"
image=$(jq -er '.image | .name + "@" + .digest' "$WORK/ci/release-manifest.json")
docker pull "$image"
for binary in gravity_node gravity_cli; do
  docker run --rm --entrypoint /usr/bin/cat "$image" "/usr/local/bin/$binary" |
    cmp - "$WORK/ci/$binary"
  docker run --rm --entrypoint "/usr/local/bin/$binary" "$image" --version
done
```

Keep the exact `ghcr.io/galxe/gravity_node@sha256:…` reference in the notes
and deployment instructions. Users of `:$TAG` must switch to the recorded
digest. Retain the unique run reference so registry cleanup preserves it.
Check release versions, target-host compatibility and startup with the
intended configuration separately.

For releases carrying both operator-approved public JSONs, review network,
effective fork settings, relayer mappings and absence of private endpoints
or credentials. Set `GENESIS` and `RELAYER` to those approved files. Run
the following offline command in the same Bash session. It checks the
eight-file inventory, manifest identity, binary hashes, sidecars and both
JSON pins. It creates a new directory and preserves the exact input bytes.
It does not repeat the cryptographic proof verification above.

```bash
python3 "$tool" prepare --directory "$WORK/ci" "${identity[@]}" "${pins[@]}" \
  --genesis "$GENESIS" --relayer "$RELAYER" --output "$WORK/additions"
```

Record the printed SHA-256 of `SHA256SUMS` as `SUMS_SHA256` independently
of the download. In the same draft ID, add only `genesis.json`,
`relayer_config.json` and `SHA256SUMS` from `additions`. Save as draft.
The regenerated checksum file covers all ten other files. These three
additions are operator-reviewed and outside the CI attestations. Never
edit the signed manifest. Stop on a name collision or concurrent change.
Download **all eleven** attachments again into a fresh `$WORK/final`
directory and run the offline check against the saved pins.

```bash
python3 "$tool" verify-final --directory "$WORK/final" "${identity[@]}" "${pins[@]}" \
  --sums-sha256 "$SUMS_SHA256"
```

**Stop for explicit publication approval.** Confirm draft ID, tag and
source, all bytes, notes, stable or prerelease classification, Latest choice
and live protections again. Coordinate exclusive access during review.
Environment approval authorized staging only. After separate human publication,
confirm `immutable=true`, `draft=false`, the intended classification and
Latest state, then repeat download and verification against the saved pins.
Deployment teams must independently approve the full commit and hashes,
verify their own compatible provenance policy and check installed and
running bytes and node health. This workflow cannot grant mono-grav approval.

Before official use, exercise the whole process on an authorized disposable
protected version, including wrong-source and modified-byte rejection,
GHCR pull by digest, clean-host startup, draft inspection and immutable
post-publication readback. Offline regression checks can run without credentials.

```bash
python3 -B -m unittest discover -s scripts/release -p 'test_*.py' -v
```
