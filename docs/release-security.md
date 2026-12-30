# Official release security

This implements the SDK portion of [mono-grav #165](https://github.com/Galxe/mono-grav/issues/165), children [#167](https://github.com/Galxe/mono-grav/issues/167), [#168](https://github.com/Galxe/mono-grav/issues/168) and [#169](https://github.com/Galxe/mono-grav/issues/169). It changes release tooling; platform enablement and controlled acceptance below remain necessary. It does not issue the [#164 emergency hotfix](https://github.com/Galxe/mono-grav/issues/164).

## Required platform setup

A repository administrator must review and apply these settings separately. The workflow stops if it cannot verify the required protections, except when GitHub omits the tag bypass list as described below. This PR does not change live settings.

1. Confirm the GitHub plan supports artifact attestations, protected environments with required reviewers, tag rulesets and immutable releases. The SDK is currently public. Private/internal repository attestations require GitHub Enterprise Cloud; do not silently downgrade verification when plan or visibility changes.
2. Enable immutable releases in repository/organization settings. The policy reader checks `GET /repos/Galxe/gravity-sdk/immutable-releases` for `enabled=true`. This API requires **Administration read**, which the ordinary `GITHUB_TOKEN` cannot request.
3. The policy App requests **Administration read** and **Environments read**, scoped to gravity-sdk. Supply its numeric ID as `RELEASE_POLICY_APP_ID` and its PEM key as `RELEASE_POLICY_APP_PRIVATE_KEY` at repository scope or via organization settings limited to this repository. The key authenticates policy queries. GitHub OIDC signs artifacts. Never grant the runner ruleset write access.
4. Require at least one active tag ruleset that covers `~ALL` or `refs/tags/v*` with no exclusions. The same ruleset must restrict both updates and deletions. An inherited organization rule can satisfy this. Use the [version tag template](../scripts/release/tag-ruleset.json) only if the existing rule is insufficient. Separately restrict initial tag creation to release maintainers.
5. Use one **release** environment. Require at least one designated release owner/team, enable **Prevent self-review** and disable administrator bypass. Under **Selected branches and tags**, always keep **Tag `v*`**. To enable backfills, add **Branch `main`** or one other explicitly chosen protected branch in its place. Use a literal branch name such as `main` or `stable/v1.10`. Each slash-separated component must start with an ASCII letter, digit or underscore and may also contain dots and hyphens after the first character. Names containing `+`, wildcards or other unsupported characters stop both release paths. No extra refs are allowed. Administrators must protect that branch and require review of workflow changes. Reviewers check the exact source SHA, dependencies and expected version before approval.
6. Permit the job token only the requested capabilities: policy/test/build `contents:read`; staging `contents:write`, `packages:write`, `attestations:write`, `id-token:write`. Organization Actions policy must allow the exact pinned upstream action commits. Ensure GHCR `gravity_node` permits this repository's job token to publish.
7. Provision consumers with a compatible trusted `gh` CLI and authenticated API/registry access as required. Check `gh attestation verify --help` for `--signer-digest`, `--source-ref`, `--source-digest` and `--deny-self-hosted-runners`. Missing support is a hard error. Local development verified CLI **2.74.2** with these flags; runner availability must be confirmed in controlled acceptance.

`tag-ruleset.json` is a template pending administrator application, not evidence of active policy. Retain the applied ruleset ID and read back `gh api repos/Galxe/gravity-sdk/rulesets?includes_parents=true` plus its detailed rules and the release environment before accepting rollout. The App key remains a long-lived read-only policy credential; owner must confirm actual repository/environment secret scope and rotation. This change does not claim it is already environment-scoped or eliminate the key.

Direct tag releases and branch backfills check live policy before the build, after environment approval before pushing or signing, and again before creating a draft. Each check applies the same rules to the detailed ruleset response.

- An explicit `bypass_actors: []` confirms an empty bypass list for that ruleset.
- If GitHub omits `bypass_actors`, the checker warns and accepts the visible restrictions. **The checker cannot determine whether anyone can bypass them.** A passing check cannot rule out someone moving or deleting the tag before publication.
- A nonempty list, `null` or any other malformed value disqualifies that ruleset. The check fails unless another ruleset independently qualifies.

Direct tag runs and standalone audits accept either the tag-only policy or the shared policy with one branch. Only a branch dispatch checks that the selected branch is protected, matches the configured name and uses the approved workflow SHA. Run a standalone audit with the read-only App token as `GH_TOKEN`.

```bash
python3 scripts/release/release.py audit-policy
```

API errors, incomplete deployment policies, broad environment filters, self-review or environment administrator bypass stop the check. The checker never modifies repository settings.

## Build, approval and publication

For ordinary releases, push a new protected version tag or dispatch from that tag with the same tag input. The workflow and product then use the same revision and schema 1. Manual builds of earlier tags use the separate procedure below. Both routes serialize by product tag and refuse existing drafts and published releases. A read token may miss private drafts, so the writer repeats this check before the registry push. Stable versions stay stable and tags with a suffix are prereleases.

Each policy/build/stage job runs in its own fresh GitHub-hosted Ubuntu 22.04 VM. PR validation runs the offline helper tests and never enters policy/build/stage. The build job has no release App key, publication token, package write or OIDC permission. It installs the pinned Rust toolchain from `rust-toolchain.toml`, uses `cargo build --locked` with ordinary production features, fresh Cargo/Rustup directories and no restored caches. Root/package installation and Docker access are confined to the disposable hosted VM; Docker does not connect to the historical self-hosted runner or its socket. The source build must still be trusted and reviewed.

The build logs OS/glibc/toolchain, rejects either ELF binary requiring a GLIBC symbol newer than 2.35 (the selected Ubuntu 22.04 build ceiling), and checks both executable versions, compares their image bytes to the standalone files and smoke-tests curl. `readelf --version-info` inspects actual artifact requirements without executing them; missing/unreadable version information fails closed. This guard limits build-image/sysroot drift and does not prove target-host compatibility. Ubuntu 22.04's glibc baseline must be tested on supported deployment OSes; lower build glibc alone is not full ABI acceptance. Toolchain/lockfile are fixed, but hosted-image and apt/runtime-image inputs still evolve: this provides recorded provenance and isolation, **not bit-for-bit reproducible builds**. Do not add shared writable caches as an optimization without reviewing the isolation boundary.

Build output transfer uses the exact immutable Actions artifact ID from this run. The approved staging job loads the image without executing it, pushes a unique `sha-<commit>-run-<run>-attempt-<attempt>` reference and records its canonical OCI digest. The image can be accessible in GHCR while the GitHub Release is still a draft. The job creates only the unique run reference. Consumers pin `ghcr.io/galxe/gravity_node@sha256:...`; GHCR tags themselves are not protected by GitHub release immutability.

The staging job uses a fresh read-only App token for both policy checks after approval. It generates GitHub artifact attestations for both binary files, the OCI digest and `release-manifest.json`. It verifies all four subjects against strict provenance, creates a new draft, uploads without replacement, downloads **every complete asset**, compares the exact inventory and SHA-256 for every file, and checks that the same release is still a draft. The job logs the draft ID, source commit and OCI digest. Registry credentials are logged out; App installation tokens are revoked by the pinned action and the hosted VMs are discarded.

After the staging job succeeds, open the draft on the repository's **Releases** page. Match the draft ID, tag and source commit to the staging log. Download the current eight CI assets from that draft and compare each SHA-256 with the staging log. Complete the release notes and confirm the prerelease classification and Latest selection. Environment approval authorizes the staging job.

**Immediately before clicking Publish release**, read the live tag from GitHub again, peeling any annotated tag. Stop if the lookup fails or the commit differs from the independently approved product SHA. After publishing, confirm that the Release API reports `immutable=true` and `draft=false` and that the classification matches your selection.

An interruption leaves a draft or orphan OCI content for an owner to investigate. Reruns cannot modify drafts or published versions. Do not automatically remove the draft, overwrite bytes or reuse a version. Publish corrected content under a new version and record its source/change reason. A policy change raced by a privileged administrator remains within the platform administrator trust boundary; the operator must escalate any failure of the post-publication immutability check.

## Build an existing protected tag with reviewed release tooling

Use this route when the original tag predates a release workflow fix. Keep the
tag and the product code unchanged. The protected dispatch branch supplies
the workflow and all release tooling. Its name does not select the product.
Use any protected SDK version tag in the supported format, including
prereleases, with a compatible toolchain, lockfile and Dockerfile. The release
owner supplies the independently approved **product commit** for each dispatch.
An input alone does not establish approval. Check it against the reviewed
release record before granting the environment approval. A new version does
not require editing this workflow.

1. Review the complete builder commit, including its actions and scripts. Set
   the repository variable `RELEASE_WORKFLOW_SHA` to the full reviewed
   commit at the head of the dispatch branch. Update this pin after review
   if the branch moves. Confirm that `release` allows Tag `v*` and the exact
   protected dispatch branch (`main` in the example below). Older tags with
   tag-only policy scripts will reject this additional branch. Dispatch from
   the reviewed branch to build those tags without changing them.
2. Check for drafts with a writer identity. Stop on any existing draft or
   release. For a notes-only placeholder, preserve the text and get explicit
   approval to retire that empty draft separately, retaining the tag. The
   workflow cannot overwrite or delete anything.
3. After approval to start a release run, use Actions → Release → Run workflow.
   Select the reviewed branch and supply `tag` and `source_commit`. Use
   the full lowercase 40-character commit SHA, peeling any annotated tag.
   For direct tag runs, the tag commit is implicit. A supplied pin must agree.
   For example, set `RELEASE_TAG` and `APPROVED_SOURCE_SHA` from the approved
   release record, then run:

   ```sh
   gh workflow run release.yml --repo Galxe/gravity-sdk --ref main \
     -f tag="$RELEASE_TAG" -f source_commit="$APPROVED_SOURCE_SHA"
   ```

4. Compare the run's builder SHA with the approved pin and check the product
   tag and SHA in the log. The build VM checks out `control/` and `product/`
   separately, checks both HEADs and the tag, and builds with the product's
   toolchain, lockfile and Dockerfile. The writer uses only the control
   checkout and this run's immutable artifact ID. Review the build record and
   any policy warnings before approving the environment. On retry, re-run all
   jobs. The writer rejects a policy result from an earlier attempt.
5. Stop at the verified draft. Review the release notes and the image digest.
   No public release or deployment is authorized by these steps.

### Verify a schema 2 draft

Use the verifier from the independently reviewed **builder** checkout.
Keep the expected builder and product SHA pins outside the downloaded
files. Never derive those pins from the manifest. With all eight assets
in an otherwise empty directory, authenticated registry access and a
compatible GitHub CLI, run:

```sh
python3 scripts/release/release.py verify-proofs --directory "$ASSET_DIR" \
  --tag "$RELEASE_TAG" --commit "$APPROVED_SOURCE_SHA" \
  --workflow-commit "$APPROVED_BUILDER_SHA"
```

The verifier also checks the live GitHub tag against the approved product SHA.
Schema 2 retains the schema 1 fields below and adds `workflow_ref`,
`workflow_commit` and `build`. The build job records its actual checkout
tag, HEAD, runner class, run ID and attempt before compiling. The writer checks
this record before pushing the image and includes it in the signed manifest.
The consumer checks it against the approved product and the attested run.

GitHub's certificate identifies the triggering workflow commit and ref.
The verifier requires
the SDK workflow path, approved builder SHA, GitHub-hosted runners and
matching invocation ID for all four subjects. The signed manifest binds
the separately checked product tag and commit to the binary and image
digests. This depends on the reviewed builder enforcing its checkout rules.
The trigger alone cannot prove which source was built.

The schema 1 commands below remain specific to direct tag releases.
Existing deployment checks that require the tag in the signer certificate
will reject schema 2. Before rollout, have the consumer owners review and
adopt the dual-pin verification, retaining their independent binary
checksums. Do not replace a failed verification with a checksum-only check.

## Provenance and manifest contract

The release contains exactly these files:

- `gravity_node`, `gravity_cli` and their `.sha256` sidecars.
- `release-manifest.json`.
- `binary-provenance.jsonl`, `manifest-provenance.jsonl`, `image-provenance.jsonl` (Sigstore bundles, also discoverable through GitHub attestations; image proof is pushed to GHCR).

Manifest version 1:

```json
{
  "schema_version": 1,
  "repository": "Galxe/gravity-sdk",
  "tag": "vX.Y.Z",
  "source_commit": "<full lowercase 40-character commit SHA>",
  "workflow": "Galxe/gravity-sdk/.github/workflows/release.yml",
  "run_id": "<decimal workflow run ID>",
  "run_attempt": "<decimal attempt>",
  "artifacts": {
    "gravity_node": {"sha256": "<64 lowercase hex>"},
    "gravity_cli": {"sha256": "<64 lowercase hex>"}
  },
  "image": {"name": "ghcr.io/galxe/gravity_node", "digest": "sha256:<64 lowercase hex>"}
}
```

Consumers obtain the expected tag/source SHA and binary hashes from reviewed deployment configuration; never trust a same-origin checksum/manifest alone. The manifest is itself attested. For the direct tag workflow the signer commit and source commit are the same approved SHA. Verify each downloaded binary before installation, retaining the full expected SHA256 check:

```bash
gh attestation verify ./gravity_node \
  --repo Galxe/gravity-sdk \
  --signer-workflow Galxe/gravity-sdk/.github/workflows/release.yml \
  --signer-digest "$APPROVED_SOURCE_SHA" \
  --source-ref "refs/tags/$APPROVED_TAG" \
  --source-digest "$APPROVED_SOURCE_SHA" \
  --deny-self-hosted-runners
```

Repeat for CLI and the manifest, or append `--bundle ./binary-provenance.jsonl` for a saved binary bundle. Use the identical policy for `oci://ghcr.io/galxe/gravity_node@sha256:...` and the image bundle. Verify content/digest and the expected origin; an arbitrary valid signature or repository-only match is insufficient. Do not invent `--source-repo` (not a CLI verification flag). Fail closed for absent proof, unknown source/workflow/ref, tampered bytes, unsupported verifier or network errors. Source claims/predicate metadata do not replace certificate-bound identity policy. An attestation identifies the approved workflow/source; it does not prove harmless source or uncompromised dependencies.

After installation, consumers must rehash the installed and running executable content and confirm health/version/convergence according to their deployment contract. A verified build and PR CI do not establish deployed runtime state.

## Legacy versions and controlled acceptance

Existing mutable/unsigned versions (including v1.10.1) do not become signed or immutable retroactively. Keep exact independently reviewed repository/tag/asset/SHA pins in a **consumer-owned, narrowly scoped, expiring migration allowlist** if continued use is necessary. Record owner, trust basis, fixed removal date and replacement version; no generic missing-proof skip flag. This SDK producer provides no bypass. New releases use this workflow and require proofs. Mainnet/Testnet consumers own their actual legacy entries and sunset policies.

Before enabling this path for an official release, the release owner must preserve the old runner's incident evidence, configure the platform prerequisites and execute a disposable protected version through the entire path. Record run URLs, source SHA, full binary hashes, OCI digest, attestation verification results, OS smoke test and environment approval. Demonstrate:

1. Another PR/E2E job's marker/cache/HOME/credentials are absent in the hosted release VM; hosts and Docker daemons are distinct. Do not populate secret probe files with actual credentials.
2. Authentic node/CLI and OCI content pass the consuming policy; tampered, unsigned, wrong-repository/workflow/tag/commit content is rejected.
3. After publication, asset replacement, version-tag movement/deletion and rerun cannot change the published content. Perform these destructive rejection checks only against the controlled test version, with separate owner authorization.
4. A supported target OS starts the exact verified binaries/image, and deployment consumers retain their pre/post-install byte checks.

Historical tags still contain their historical workflow definitions: manual dispatch against an old tag can execute that old path. Before activation, the infrastructure owner must prevent old shared-runner release execution and old ref dispatch through runner access/Actions policy while preserving incident evidence; new workflow code cannot retroactively replace tagged workflows. Confirm ordinary hosted VM CPU/memory/disk capacity for the full Rust build, or provision a fresh hosted larger runner after review; no candidate build capacity has yet been demonstrated.

No release, historical-runner cleanup, platform settings change or production rollout was executed for this implementation. Do not mark #167/#168/#169 operationally complete until those acceptance records exist. If setup fails, stop publication; keep historical release paths disabled and fix the configuration or publish a new reviewed workflow version. Do not roll back by restoring shared-runner publication or overwrite behavior.

References: [GitHub immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases), [GitHub artifact attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations), [GitHub CLI verification policy](https://cli.github.com/manual/gh_attestation_verify), [GitHub App installation-token action](https://github.com/actions/create-github-app-token).
