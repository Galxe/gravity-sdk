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
WORKFLOW = REPOSITORY + '/.github/workflows/release.yml'
BINARIES = ('gravity_node', 'gravity_cli')
ASSETS = (*BINARIES, *(name + '.sha256' for name in BINARIES),
          'release-manifest.json', 'binary-provenance.jsonl',
          'manifest-provenance.jsonl', 'image-provenance.jsonl')
CONFIGS = ('genesis.json', 'relayer_config.json')
REPO_API = 'repos/' + REPOSITORY
IMAGE = 'ghcr.io/galxe/gravity_node'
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


def check_policy(immutable, rulesets, environment, deployment_policies):
    """Accept a deliberately narrow, auditable policy shape; unknown shapes fail."""
    require(immutable.get('enabled') is True, 'immutable releases must be enabled')
    protected = False
    for rule in rulesets:
        refs = rule.get('conditions', {}).get('ref_name', {})
        if (rule.get('target') == 'tag' and rule.get('enforcement') == 'active'
                and refs.get('exclude') == [] and 'refs/tags/v*' in refs.get('include', [])):
            require('bypass_actors' in rule,
                    'ruleset bypass_actors is hidden: complete audit requires ruleset-write visibility; '
                    'Administration read is insufficient. Stop publication and obtain an approved '
                    'policy-reader design; do not treat omitted bypass actors as empty')
            if rule['bypass_actors'] != []:
                continue
            types = {item.get('type') for item in rule.get('rules', [])}
            if {'update', 'deletion'} <= types:
                protected = True
    require(protected, 'active non-bypass update/deletion tag rules for refs/tags/v* required')
    require(environment.get('name') == 'release', 'release environment required')
    require(environment.get('can_admins_bypass') is False, 'environment administrator bypass must be disabled')
    reviewers = [rule for rule in environment.get('protection_rules', [])
                 if rule.get('type') == 'required_reviewers']
    require(any(rule.get('reviewers') and rule.get('prevent_self_review') is True
                for rule in reviewers), 'independent required release reviewer required')
    require(environment.get('deployment_branch_policy') == {
        'protected_branches': False, 'custom_branch_policies': True},
        'release environment must use explicit tag restrictions')
    require(deployment_policies and all(p.get('type') == 'tag' and p.get('name') == 'v*'
                                       for p in deployment_policies),
            'release environment must allow only v* tags')


def audit_policy():
    prefix = REPO_API
    summaries = pages(prefix + '/rulesets?includes_parents=true&per_page=100')
    rulesets = [api(prefix + '/rulesets/' + str(rule['id'])) for rule in summaries]
    policies = api(prefix + '/environments/release/deployment-branch-policies')
    # Deliberately reject truncated/malformed results rather than miss a broad policy.
    require(policies.get('total_count') == len(policies.get('branch_policies', [])),
            'incomplete deployment policy response')
    check_policy(api(prefix + '/immutable-releases'), rulesets,
                 api(prefix + '/environments/release'), policies['branch_policies'])


def assert_new(tag):
    releases = pages(REPO_API + '/releases?per_page=100')
    require(not any(release.get('tag_name') == tag for release in releases),
            'release already exists (including drafts); choose a new version or investigate the failed draft')


def sha256(path):
    digest = hashlib.sha256()
    with path.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def make_manifest(directory, tag, commit, image_digest, run_id, run_attempt):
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
                'image': {'name': IMAGE, 'digest': image_digest}}
    (directory / 'release-manifest.json').write_text(json.dumps(manifest, indent=2, sort_keys=True) + '\n')
    return manifest


def verify_assets(directory, tag, commit, *, final=False):
    validate_identity(tag, commit)
    names = (*ASSETS, *CONFIGS, 'SHA256SUMS') if final else ASSETS
    require({p.name for p in directory.iterdir()} == set(names), 'release asset inventory is incomplete or unexpected')
    for name in names:
        path = directory / name
        require(path.is_file() and not path.is_symlink() and path.stat().st_size > 0,
                'missing, empty or linked asset: ' + name)
    manifest = json.loads((directory / 'release-manifest.json').read_text())
    require(manifest.get('schema_version') == 1 and manifest.get('repository') == REPOSITORY
            and manifest.get('workflow') == WORKFLOW and manifest.get('tag') == tag
            and manifest.get('source_commit') == commit, 'manifest source identity mismatch')
    require(manifest.get('image', {}).get('name') == IMAGE
            and DIGEST.fullmatch(manifest['image'].get('digest', '')), 'invalid manifest image')
    for binary in BINARIES:
        digest = sha256(directory / binary)
        require(manifest.get('artifacts', {}).get(binary, {}).get('sha256') == digest,
                'manifest digest mismatch: ' + binary)
        require((directory / (binary + '.sha256')).read_bytes() == f'{digest}  {binary}\n'.encode(),
                'checksum sidecar mismatch: ' + binary)
    return manifest


def verify_proofs(directory, tag, commit):
    manifest = verify_assets(directory, tag, commit)
    # This workflow signs directly. Use one exact SAN selector, including the tag.
    policy = ['--repo', REPOSITORY, '--cert-identity', f'https://github.com/{WORKFLOW}@refs/tags/{tag}',
              '--predicate-type', 'https://slsa.dev/provenance/v1',
              '--signer-digest', commit, '--source-ref', 'refs/tags/' + tag,
              '--source-digest', commit, '--deny-self-hosted-runners']
    for subject, bundle in [*((str(directory / binary), 'binary-provenance.jsonl') for binary in BINARIES),
                            (str(directory / 'release-manifest.json'), 'manifest-provenance.jsonl'),
                            ('oci://' + manifest['image']['name'] + '@' + manifest['image']['digest'],
                             'image-provenance.jsonl')]:
        gh('attestation', 'verify', subject, '--bundle', str(directory / bundle), *policy)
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
            and draft.get('tag_name') == tag and draft.get('target_commitish') == commit,
            'draft identity or state changed')
    return draft['assets']


def stage(directory, tag, commit):
    publication_token = os.environ.get('GH_TOKEN')
    policy_token = os.environ.get('RELEASE_POLICY_TOKEN')
    require(publication_token and policy_token, 'publication and policy-read identities required')
    try:
        os.environ['GH_TOKEN'] = policy_token
        audit_policy()
    finally:
        os.environ['GH_TOKEN'] = publication_token
    validate_identity(tag, commit)
    assert_new(tag)
    manifest = verify_proofs(directory, tag, commit)
    check_tag(tag, commit)
    image = IMAGE + '@' + manifest['image']['digest']
    notes = (f'Awaiting operator review. Source: {commit}\n\nDocker: `{image}`\n\n'
             'Verify the signed manifest and complete the configuration and checksum review before publication.')
    created = json.loads(gh('api', REPO_API + '/releases', '--method', 'POST',
                            '-f', 'tag_name=' + tag, '-f', 'target_commitish=' + commit,
                            '-F', 'draft=true', '-f', 'name=' + tag, '-f', 'body=' + notes))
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
    with tempfile.TemporaryDirectory(prefix='release-check-') as temporary:
        for name, asset_id in uploaded.items():
            path = Path(temporary) / name
            download(asset_id, path)
            require(sha256(path) == sha256(directory / name), 'uploaded bytes differ: ' + name)
    check_tag(tag, commit)
    check_inventory()
    print(f'Verified draft ID {draft_id} for {tag} at {commit}. STOP for human review. Docker: {image}')


def approved_config(path, expected):
    require(path.is_file() and not path.is_symlink(), 'expected regular configuration file')
    data = path.read_bytes()
    require(hashlib.sha256(data).hexdigest() == expected, 'configuration differs from approved digest')
    require(isinstance(json.loads(data.decode('utf-8')), dict), 'expected JSON object')
    return data


def checksums(directory, configs):
    hashes = {name: sha256(directory / name) for name in ASSETS}
    hashes.update({name: hashlib.sha256(data).hexdigest() for name, data in configs.items()})
    return ''.join(f'{hashes[name]}  {name}\n' for name in sorted(hashes)).encode()


def supplement(args):
    final = args.command == 'verify-final'
    verify_assets(args.directory, args.tag, args.commit, final=final)
    paths = [args.directory / name for name in CONFIGS] if final else [args.genesis, args.relayer]
    pins = [args.genesis_sha256, args.relayer_sha256]
    configs = {name: approved_config(path, pin) for name, path, pin in zip(CONFIGS, paths, pins)}
    sums = checksums(args.directory, configs)
    digest = hashlib.sha256(sums).hexdigest()
    if final:
        require(digest == args.sums_sha256 and (args.directory / 'SHA256SUMS').read_bytes() == sums,
                'final inventory differs from locally prepared checksums')
    else:
        args.output.mkdir(mode=0o700)
        for name, data in {**configs, 'SHA256SUMS': sums}.items():
            with (args.output / name).open('xb') as destination:
                destination.write(data)
    print(f'{digest}  SHA256SUMS')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    sub.add_parser('audit-policy')
    abi = sub.add_parser('check-abi')
    abi.add_argument('--directory', required=True, type=Path)
    check = sub.add_parser('assert-new')
    check.add_argument('--tag', required=True)
    check.add_argument('--commit', required=True)
    for command in ('manifest', 'stage', 'verify-proofs', 'prepare', 'verify-final'):
        cli = sub.add_parser(command)
        cli.add_argument('--directory', required=True, type=Path)
        cli.add_argument('--tag', required=True)
        cli.add_argument('--commit', required=True)
        if command == 'manifest':
            cli.add_argument('--image-digest', required=True)
            cli.add_argument('--run-id', required=True)
            cli.add_argument('--run-attempt', required=True)
        if command in ('prepare', 'verify-final'):
            cli.add_argument('--genesis-sha256', required=True)
            cli.add_argument('--relayer-sha256', required=True)
        if command == 'prepare':
            cli.add_argument('--genesis', required=True, type=Path)
            cli.add_argument('--relayer', required=True, type=Path)
            cli.add_argument('--output', required=True, type=Path)
        if command == 'verify-final':
            cli.add_argument('--sums-sha256', required=True)
    args = parser.parse_args()
    if args.command == 'audit-policy':
        audit_policy()
    elif args.command == 'check-abi':
        check_abi(args.directory)
    elif args.command == 'assert-new':
        validate_identity(args.tag, args.commit)
        check_tag(args.tag, args.commit)
        assert_new(args.tag)
    elif args.command == 'manifest':
        make_manifest(args.directory, args.tag, args.commit, args.image_digest, args.run_id, args.run_attempt)
    elif args.command == 'stage':
        stage(args.directory, args.tag, args.commit)
    elif args.command == 'verify-proofs':
        verify_proofs(args.directory, args.tag, args.commit)
    else:
        supplement(args)


if __name__ == '__main__':
    main()
