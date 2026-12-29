#!/usr/bin/env python3
"""Fail-closed release controls. All network operations go through authenticated gh."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

REPOSITORY = 'Galxe/gravity-sdk'
REPO_API = 'repos/' + REPOSITORY
WORKFLOW = REPOSITORY + '/.github/workflows/release.yml'
BINARIES = ('gravity_node', 'gravity_cli')
ASSETS = (*BINARIES, *(name + '.sha256' for name in BINARIES),
          'release-manifest.json', 'binary-provenance.jsonl',
          'manifest-provenance.jsonl', 'image-provenance.jsonl')
TAG = re.compile(r'v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?')
SHA = re.compile(r'[0-9a-f]{40}')
DIGEST = re.compile(r'sha256:[0-9a-f]{64}')
MAX_GLIBC = (2, 35)  # Preserve the selected Ubuntu 22.04 build ABI ceiling.


def require(condition, message):
    if not condition:
        raise ValueError(message)


def gh(*args):
    return subprocess.check_output(['gh', *args], text=True).strip()


def api(path):
    return json.loads(gh('api', path))


def pages(path):
    return [item for page in json.loads(gh('api', '--paginate', '--slurp', path)) for item in page]


def validate_identity(tag, commit):
    require(TAG.fullmatch(tag), 'invalid release tag')
    require(SHA.fullmatch(commit), 'source commit must be a lowercase full SHA')


def check_abi(directory):
    """Inspect required ELF symbol versions without executing build outputs."""
    for binary in BINARIES:
        output = subprocess.check_output(['readelf', '--version-info', str(directory / binary)], text=True)
        versions = [tuple(map(int, value.split('.'))) for value in re.findall(r'\bGLIBC_([0-9]+\.[0-9]+(?:\.[0-9]+)?)\b', output)]
        require(versions, 'cannot establish required GLIBC ABI: ' + binary)
        require(max(versions) <= MAX_GLIBC, 'required GLIBC exceeds 2.35: ' + binary)


def check_policy(immutable, rulesets, environment, deployment_policies, *, request=None, preflight=False):
    """Accept a deliberately narrow, auditable policy shape; unknown shapes fail."""
    require(immutable.get('enabled') is True, 'immutable releases must be enabled')
    # Rulesets are cumulative. A single rule must independently cover both
    # operations, with either a visible empty bypass list or its own receipt.
    failure = 'active non-bypass update/deletion tag rules for refs/tags/v* required'
    for rule in rulesets:
        refs = rule.get('conditions', {}).get('ref_name', {})
        if (rule.get('target') != 'tag' or rule.get('enforcement') != 'active'
                or refs.get('exclude') != [] or not isinstance(refs.get('include'), list)
                or not any(pattern in refs['include'] for pattern in ('~ALL', 'refs/tags/v*'))):
            continue
        if not {'update', 'deletion'} <= {item.get('type') for item in rule.get('rules', [])}:
            continue
        if 'bypass_actors' not in rule:
            if request is None:
                failure = 'Administration read is insufficient to audit hidden bypass actors'
                continue
            # Only the unprivileged build may proceed pending an owner signature.
            if not preflight:
                import policy_receipt
                try:
                    policy_receipt.verify(rule, tag=request.tag, commit=request.commit,
                                          workflow_sha=request.workflow_sha, run_id=request.run_id,
                                          run_attempt=request.run_attempt)
                except ValueError as error:
                    failure = f'no covering ruleset verified: {error}'
                    continue
        elif rule['bypass_actors'] != []:
            continue
        break
    else:
        raise ValueError(failure)
    expected = request.environment if request else 'release'
    require(environment.get('name') == expected, 'wrong release environment')
    require(environment.get('can_admins_bypass') is False, 'environment administrator bypass must be disabled')
    reviewers = [rule for rule in environment.get('protection_rules', [])
                 if rule.get('type') == 'required_reviewers']
    require(any(rule.get('reviewers') and rule.get('prevent_self_review') is True
                for rule in reviewers), 'independent required release reviewer required')
    require(environment.get('deployment_branch_policy') == {
        'protected_branches': False, 'custom_branch_policies': True},
        'release environment must use explicit tag restrictions')
    if expected == 'release-backfill':
        branch = request.workflow_ref.removeprefix('refs/heads/')
        require(deployment_policies and all(p.get('type') == 'branch' and p.get('name') == branch
                                            for p in deployment_policies),
                'backfill environment must allow only the selected protected branch')
    else:
        require(deployment_policies and all(p.get('type') == 'tag' and p.get('name') == 'v*'
                                            for p in deployment_policies),
                'release environment must allow only v* tags')


def audit_policy(*, request=None, preflight=False):
    prefix = REPO_API
    summaries = pages(prefix + '/rulesets?includes_parents=true&per_page=100')
    rulesets = [api(prefix + '/rulesets/' + str(rule['id'])) for rule in summaries]
    env_path = prefix + '/environments/' + (request.environment if request else 'release')
    policies = api(env_path + '/deployment-branch-policies')
    # Deliberately reject truncated/malformed results rather than miss a broad policy.
    require(policies.get('total_count') == len(policies.get('branch_policies', [])),
            'incomplete deployment policy response')
    check_policy(api(prefix + '/immutable-releases'), rulesets,
                 api(env_path), policies['branch_policies'], request=request, preflight=preflight)


def assert_new(tag):
    releases = pages('repos/' + REPOSITORY + '/releases?per_page=100')
    require(not any(release.get('tag_name') == tag for release in releases),
            'release already exists (including drafts); choose a new version or investigate the failed draft')


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def check_build(record, tag, commit, run_id, run_attempt):
    """Bind the isolated build job's checkout to this invocation and independent pins."""
    require(record == dict(tag=tag, commit=commit, runner='github-hosted',
                           run_id=str(run_id), attempt=str(run_attempt)),
            'unexpected build checkout, runner or workflow attempt')


def make_manifest(directory, tag, commit, image_digest, run_id, run_attempt, *, request=None, build=None):
    validate_identity(tag, commit)
    require(DIGEST.fullmatch(image_digest), 'invalid OCI digest')
    require(str(run_id).isdigit() and str(run_attempt).isdigit(), 'invalid workflow run identity')
    artifacts = {}
    for binary in BINARIES:
        path = directory / binary
        require(path.is_file() and path.stat().st_size > 0 and not path.is_symlink(),
                'missing or empty binary: ' + binary)
        digest = sha256(path)
        artifacts[binary] = {'sha256': digest}
        (directory / (binary + '.sha256')).write_text(f'{digest}  {binary}\n')
    manifest = {'schema_version': 1, 'repository': REPOSITORY, 'tag': tag,
                'source_commit': commit, 'workflow': WORKFLOW,
                'run_id': str(run_id), 'run_attempt': str(run_attempt),
                'artifacts': artifacts,
                'image': {'name': 'ghcr.io/galxe/gravity_node', 'digest': image_digest}}
    if request and request.environment == 'release-backfill':
        check_build(build, tag, commit, run_id, run_attempt)
        manifest.update(schema_version=2, build=build, workflow_commit=request.workflow_sha,
                        workflow_ref=request.workflow_ref)
    (directory / 'release-manifest.json').write_text(json.dumps(manifest, indent=2, sort_keys=True) + '\n')
    return manifest


def verify_assets(directory, tag, commit, *, workflow_sha=None):
    validate_identity(tag, commit)
    require({p.name for p in directory.iterdir()} == set(ASSETS), 'release asset inventory is incomplete or unexpected')
    for name in ASSETS:
        path = directory / name
        require(path.is_file() and not path.is_symlink() and path.stat().st_size > 0,
                'missing, empty or linked asset: ' + name)
    manifest = json.loads((directory / 'release-manifest.json').read_text())
    require(manifest.get('schema_version') == (2 if workflow_sha else 1) and manifest.get('repository') == REPOSITORY
            and manifest.get('workflow') == WORKFLOW and manifest.get('tag') == tag
            and manifest.get('source_commit') == commit, 'manifest source identity mismatch')
    require(manifest.get('image', {}).get('name') == 'ghcr.io/galxe/gravity_node'
            and DIGEST.fullmatch(manifest['image'].get('digest', '')), 'invalid manifest image')
    for binary in BINARIES:
        digest = sha256(directory / binary)
        require(manifest.get('artifacts', {}).get(binary, {}).get('sha256') == digest,
                'manifest digest mismatch: ' + binary)
        require((directory / (binary + '.sha256')).read_text() == f'{digest}  {binary}\n',
                'checksum sidecar mismatch: ' + binary)
    # GitHub signs the triggering workflow revision. The signed manifest binds
    # the separately checked-out product and all digests to that trusted builder.
    if workflow_sha is not None:
        check_build(manifest.get('build'), tag, commit, manifest['run_id'], manifest['run_attempt'])
        ref = manifest.get('workflow_ref')
        require(SHA.fullmatch(workflow_sha) and manifest.get('workflow_commit') == workflow_sha
                and isinstance(ref, str) and ref.startswith('refs/heads/'),
                'unexpected backfill workflow identity')
        require(all(re.fullmatch(r'[1-9][0-9]*', manifest[k]) for k in ('run_id', 'run_attempt')),
                'invalid run identity')
        invocation = (f"https://github.com/{REPOSITORY}/actions/runs/"
                      f"{manifest['run_id']}/attempts/{manifest['run_attempt']}")
        policy = ['--cert-identity', f'https://github.com/{WORKFLOW}@{ref}', '--format', 'json']
    else:
        ref = 'refs/tags/' + tag
        policy = ['--signer-workflow', WORKFLOW]
    policy += ['--repo', REPOSITORY, '--predicate-type', 'https://slsa.dev/provenance/v1',
               '--signer-digest', workflow_sha or commit, '--source-ref', ref,
               '--source-digest', workflow_sha or commit, '--deny-self-hosted-runners']
    for subject, bundle in [*( (str(directory / binary), 'binary-provenance.jsonl') for binary in BINARIES),
                            (str(directory / 'release-manifest.json'), 'manifest-provenance.jsonl'),
                            ('oci://' + manifest['image']['name'] + '@' + manifest['image']['digest'],
                             'image-provenance.jsonl')]:
        verified = gh('attestation', 'verify', subject, '--bundle', str(directory / bundle), *policy)
        if workflow_sha is not None:
            require(any(item['verificationResult']['statement']['predicate']['runDetails']
                        ['metadata']['invocationId'] == invocation for item in json.loads(verified)),
                    'provenance does not match manifest run and attempt')
    return manifest


def check_tag(tag, commit):
    obj = api(f'{REPO_API}/git/ref/tags/{tag}')['object']
    if obj['type'] == 'tag':
        obj = api(f"{REPO_API}/git/tags/{obj['sha']}")['object']
    require(obj['type'] == 'commit' and obj['sha'] == commit, 'remote tag does not resolve to approved commit')


def download(asset_id, path):
    with path.open('xb') as destination:
        subprocess.run(['gh', 'api', f'{REPO_API}/releases/assets/{asset_id}',
                        '-H', 'Accept: application/octet-stream'], stdout=destination, check=True)


def read_draft(draft_id, tag, commit):
    draft = api(f'{REPO_API}/releases/{draft_id}')
    require(draft.get('id') == draft_id and draft.get('draft') is True
            and draft.get('published_at') is None and draft.get('prerelease') is ('-' in tag)
            and draft.get('tag_name') == tag and draft.get('target_commitish') == commit,
            'draft identity or state changed')
    return draft['assets']


def stage(directory, tag, commit, *, request=None):
    publication_token = os.environ.get('GH_TOKEN')
    policy_token = os.environ.get('RELEASE_POLICY_TOKEN')
    require(publication_token and policy_token, 'publication and policy-read identities required')
    try:
        os.environ['GH_TOKEN'] = policy_token
        audit_policy(request=request)
    finally:
        os.environ['GH_TOKEN'] = publication_token
    validate_identity(tag, commit)
    assert_new(tag)
    builder = request.workflow_sha if request and request.environment == 'release-backfill' else None
    manifest = verify_assets(directory, tag, commit, workflow_sha=builder)
    if request:
        require((manifest['run_id'], manifest['run_attempt']) == (request.run_id, request.run_attempt),
                'manifest does not belong to this run')
        if builder:
            require(manifest['workflow_ref'] == request.workflow_ref, 'wrong workflow ref')
    check_tag(tag, commit)
    image = manifest['image']['name'] + '@' + manifest['image']['digest']
    notes = (f'Awaiting operator review. Source: {commit}\n\nDocker: `{image}`\n\n'
             'Verify the signed manifest and review the release notes before publication.')
    created = json.loads(gh('api', REPO_API + '/releases', '--method', 'POST',
                            '-f', 'tag_name=' + tag, '-f', 'target_commitish=' + commit,
                            '-F', 'draft=true', '-F', 'prerelease=' + str('-' in tag).lower(),
                            '-f', 'name=' + tag, '-f', 'body=' + notes))
    draft_id = created['id']
    require(type(draft_id) is int and draft_id > 0 and created.get('draft') is True,
            'invalid draft creation response')
    # Bind every write to the new ID. No tag-based fallback, overwrite or publish.
    uploaded = {}

    def check_inventory():
        assets = read_draft(draft_id, tag, commit)
        require(len(assets) == len(uploaded)
                and {a['name']: a['id'] for a in assets if a['state'] == 'uploaded'} == uploaded,
                'remote asset inventory mismatch')

    for name in ASSETS:
        check_inventory()
        url = f'https://uploads.github.com/{REPO_API}/releases/{draft_id}/assets?name={name}'
        item = json.loads(gh('api', url, '--method', 'POST', '-H', 'Content-Type: application/octet-stream',
                             '--input', str(directory / name)))
        require(item['name'] == name and item['state'] == 'uploaded', 'asset upload incomplete')
        uploaded[name] = item['id']

    check_inventory()
    checksums = {}
    with tempfile.TemporaryDirectory(prefix='release-check-') as temporary:
        for name, asset_id in uploaded.items():
            path = Path(temporary) / name
            download(asset_id, path)
            checksums[name] = sha256(path)
            require(checksums[name] == sha256(directory / name), 'uploaded bytes differ: ' + name)
    check_tag(tag, commit)
    check_inventory()
    print(f'Verified draft ID {draft_id} for {tag} at {commit}. Review and publish manually. Docker: {image}')
    for name, digest in checksums.items():
        print(f'{digest}  {name}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    sub.add_parser('audit-policy')
    abi = sub.add_parser('check-abi')
    abi.add_argument('--directory', required=True, type=Path)
    check = sub.add_parser('assert-new')
    check.add_argument('--tag', required=True)
    for command in ('manifest', 'stage', 'verify-proofs'):
        cli = sub.add_parser(command)
        cli.add_argument('--directory', required=True, type=Path)
        cli.add_argument('--tag', required=True)
        cli.add_argument('--commit', required=True)
        if command == 'verify-proofs':
            cli.add_argument('--workflow-commit', help='Independently approved builder SHA for schema 2 only')
        if command == 'manifest':
            cli.add_argument('--image-digest', required=True)
            cli.add_argument('--run-id', required=True)
            cli.add_argument('--run-attempt', required=True)
    args = parser.parse_args()
    if args.command == 'audit-policy':
        audit_policy()
    elif args.command == 'check-abi':
        check_abi(args.directory)
    elif args.command == 'assert-new':
        require(TAG.fullmatch(args.tag), 'invalid release tag')
        assert_new(args.tag)
    elif args.command == 'verify-proofs':
        validate_identity(args.tag, args.commit)
        check_tag(args.tag, args.commit)
        verify_assets(args.directory, args.tag, args.commit, workflow_sha=args.workflow_commit)
    elif args.command == 'manifest':
        make_manifest(args.directory, args.tag, args.commit, args.image_digest, args.run_id, args.run_attempt)
    else:
        stage(args.directory, args.tag, args.commit)


if __name__ == '__main__':
    main()
