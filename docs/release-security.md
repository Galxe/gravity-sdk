# v1.10 release runbook

CI builds and verifies a GitHub Draft Release. A release maintainer reviews
the draft and clicks **Publish release**.

## Stage the release

1. Push a new protected version tag pointing to the reviewed commit. To start
   CI manually, select that same tag as the workflow ref and input. The
   workflow creates the draft and refuses an existing release or draft with
   the same tag.
2. Approve the `release` environment to let CI stage the assets. CI verifies
   the provenance and reads back all eight attachments. Open the draft ID
   printed by the successful staging job.

## Review and publish

1. Match the draft ID, tag and source commit to the CI run. Download the eight
   CI attachments into an empty directory and check their hashes and proofs.

   ```bash
   python3 scripts/release/release.py verify-proofs \
     --directory "$ASSET_DIR" --tag "$TAG" --commit "$COMMIT"
   ```

2. Complete the release notes. Use the GHCR image digest from the manifest
   in deployment instructions. CI pushes that image during staging under a
   run-specific reference.
3. Check the prerelease and Latest selections, then click **Publish release**.
   Confirm that the published release is immutable. If staging fails, keep
   any partial draft for investigation.

## Before enabling the workflow

Configure the `release` environment and resolve the policy App's missing
visibility into ruleset bypass actors. The [shared release security guide](https://github.com/Galxe/gravity-sdk/blob/cc3d7a1361877ab7fbc417f8be47769c1fdd19c5/docs/release-security.md)
covers platform setup and build isolation. See the [Mono Repo testnet runbook](https://github.com/Galxe/mono-grav/blob/main/docs/testnet/testnet_upgrade.md)
for rollout and node verification.
