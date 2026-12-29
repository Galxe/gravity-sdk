# Owner receipt for a hidden tag ruleset bypass list

GitHub [omits `bypass_actors` for readers without ruleset write access](https://docs.github.com/en/rest/repos/rules#get-a-repository-ruleset).
A Galxe owner with that visibility can attest to an empty list for one ruleset
and one release run attempt. The policy App stays read-only. Keep both the
owner's GitHub credentials and the signing key on an isolated workstation.

## Set up once

Use a reviewed checkout, Python 3, GitHub CLI authenticated to github.com and
OpenSSH with `ssh-keygen -Y` support. Generate a dedicated passphrase-protected
Ed25519 key. Choose an unused path and decline any overwrite prompt.

```sh
key="$HOME/.ssh/gravity-release-policy"
ssh-keygen -t ed25519 -f "$key" -C gravity-release-policy
ssh-keygen -lf "$key.pub"
gh variable set RELEASE_POLICY_SIGNER -R Galxe/gravity-sdk < "$key.pub"
```

The repository variable holds one OpenSSH public key. Record its fingerprint
independently and check it before approval. Restrict who can change the variable,
the protected environment and the workflow. A replacement trust key can
authorize a different signer.

## Prepare, inspect and sign each attempt

While the job waits for environment approval, set `RUN_ID`, `ATTEMPT` and
`RULE_ID` from the selected Actions run and the applicable tag ruleset.
For a branch backfill use `release-backfill`. For a direct tag run use `release`
and replace `--backfill` with `--tag`. Set `RELEASE_TAG` and
`APPROVED_SOURCE_SHA` from the independently reviewed release record.

```sh
repo=Galxe/gravity-sdk
environment=release-backfill
key="$HOME/.ssh/gravity-release-policy"
work=$(mktemp -d)
gh api "repos/$repo/actions/runs/$RUN_ID" \
  --jq '{html_url,path,event,head_branch,head_sha,run_attempt,status}'
gh api "repos/$repo/rulesets/$RULE_ID"
python3 scripts/release/policy_receipt.py --backfill "$RELEASE_TAG" \
  --source-commit "$APPROVED_SOURCE_SHA" --run-id "$RUN_ID" \
  --run-attempt "$ATTEMPT" --rule-id "$RULE_ID" > "$work/policy.json" &&
  python3 -m json.tool "$work/policy.json"
```

**Stop on any error or discrepancy.** Open the run and inspect the actual
`.github/workflows/release.yml` at the reported SHA. Compare it with the
independently reviewed workflow commit. Check the selected ref, dispatch input,
build log, source commit and lockfile. The run API alone cannot confirm the
dispatch input. For a branch dispatch the helper
requires an explicit reviewed commit and independently resolves the tag to it.
Direct tag runs must use the tag commit as the workflow commit.

Confirm the active tag ruleset covers this repository and includes `~ALL` or
`refs/tags/v*`, excludes no refs and restricts updates and deletion. The owner
must see an explicit `"bypass_actors": []`. If it is missing or populated, stop.
Sign the original file byte for byte, leaving the formatted preview untouched.

```sh
ssh-keygen -Y sign -f "$key" -n gravity-sdk-release-policy-v1 "$work/policy.json" &&
  gh secret set RELEASE_POLICY_RECEIPT -R "$repo" --env "$environment" < "$work/policy.json.sig"
```

Only the armored detached signature goes into the protected environment secret.
Wait for the secret update to succeed before an independent reviewer approves.
Serialize approvals sharing this secret. Generate a fresh signature for each
new attempt, changed ruleset or different run.

## CI contract and limits

Call `policy_receipt.verify(rule, tag=tag, commit=commit, workflow_sha=workflow_sha, run_id=run_id, run_attempt=run_attempt)`
with a fresh GitHub ruleset detail response and trusted strings from the release
workflow. Supply the signer and receipt as environment variables of the same
names. Success returns `None`. Treat any `ValueError` as a failed audit.

CI reconstructs the expected statement as compact, sorted JSON plus a final
newline. It binds the repository, workflow path and SHA, tag, source SHA, run ID,
attempt, ruleset ID, source and type, exact `updated_at`, target, enforcement,
conditions, rules and empty bypass list. A visible nonempty list disqualifies that rule. When policies overlap,
one rule must independently protect both operations without exceptions.
The same attempt can recheck the signature against fresh reads. Detection of
hidden changes relies on GitHub updating `updated_at`. Changes between checks
or within one timestamp tick can escape detection. The receipt covers a single
ruleset snapshot. Workflow authorization, tag resolution, environment approval
and artifact verification remain separate checks.
