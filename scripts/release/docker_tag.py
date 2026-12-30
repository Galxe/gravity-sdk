"""Associate a published SDK version with its verified GHCR manifest."""
import base64
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

import release
from release import require

WORKFLOW = release.REPOSITORY + '/.github/workflows/docker-tag.yml'
PACKAGE = 'galxe/gravity_node'
MANIFESTS = '/v2/' + PACKAGE + '/manifests/'
MEDIA = ('application/vnd.docker.distribution.manifest.v2+json',
         'application/vnd.oci.image.manifest.v1+json',
         'application/vnd.docker.distribution.manifest.list.v2+json',
         'application/vnd.oci.image.index.v1+json')


def decimal(value):
    return isinstance(value, str) and re.fullmatch('[1-9][0-9]{0,19}', value)


def resolve(env):
    ref, sha, tag = env['GITHUB_REF'], env['GITHUB_SHA'], env['INPUT_TAG']
    release.validate_identity(tag, sha)
    require(len(tag) <= 128, 'version exceeds OCI tag length')
    require(env['GITHUB_REPOSITORY'] == release.REPOSITORY and env['REF_PROTECTED'] == 'true'
            and env['GITHUB_WORKFLOW_REF'] == WORKFLOW + '@' + ref and env['GITHUB_WORKFLOW_SHA'] == sha
            and env['RUNNER_KIND'] == 'github-hosted', 'unexpected workflow identity or runner')
    require(decimal(env['GITHUB_RUN_ID']) and decimal(env['GITHUB_RUN_ATTEMPT'])
            and env['GH_TOKEN'] and re.fullmatch(r'[a-zA-Z0-9-]+(?:\[bot\])?', env['GITHUB_ACTOR']),
            'invalid workflow run or actor')
    if env['GITHUB_EVENT_NAME'] == 'release':
        require(env['RELEASE_ACTION'] == 'published' and decimal(env['RELEASE_ID'])
                and ref == 'refs/tags/' + tag, 'expected matching publication event')
    else:
        require(env['GITHUB_EVENT_NAME'] == 'workflow_dispatch' and ref == release.MAIN_REF
                and not env['RELEASE_ID'], 'manual tagging requires protected main')
    return tag


def inventory(tag, expected_id):
    info = release.api(f'{release.REPO_API}/releases/tags/{tag}')
    rid, assets = info['id'], info['assets']
    require(type(rid) is int and rid > 0 and (not expected_id or str(rid) == expected_id)
            and info['tag_name'] == tag and info['draft'] is False
            and isinstance(info['published_at'], str) and info['published_at'] and info['immutable'] is True,
            'expected immutable published release')
    require(len(assets) == len(release.ASSETS) and {a['name'] for a in assets} == set(release.ASSETS)
            and all(type(a['id']) is int and a['id'] > 0 and a['state'] == 'uploaded' for a in assets)
            and len({a['id'] for a in assets}) == len(assets), 'unexpected release inventory')
    return rid, {a['name']: (a['id'], a['size'], a['digest']) for a in assets}


def builder_sha(manifest):
    version = manifest['schema_version']
    run_id, attempt = manifest['run_id'], manifest['run_attempt']
    require(type(version) is int and version in (1, 2) and decimal(run_id) and decimal(attempt),
            'invalid schema or release run identity')
    if version == 1:
        return None  # The live product tag pins the direct signer.
    run = release.api(f'{release.REPO_API}/actions/runs/{run_id}/attempts/{attempt}')
    # head_branch alone cannot distinguish a branch from a tag named main.
    # verify_assets also enforces the exact certificate ref, SHA and invocation.
    require(type(run['id']) is int and str(run['id']) == run_id
            and type(run['run_attempt']) is int and str(run['run_attempt']) == attempt
            and run['repository']['full_name'] == run['head_repository']['full_name'] == release.REPOSITORY
            and run['path'] == '.github/workflows/release.yml' and run['event'] == 'workflow_dispatch'
            and run['head_branch'] == 'main' and release.SHA.fullmatch(run['head_sha'])
            and run['status'] == 'completed' and run['conclusion'] == 'success',
            'expected successful SDK release workflow attempt on main')
    return run['head_sha']


def download(tag, path):
    # Published releases are public. Build the URL from the validated version
    # and fixed inventory, and keep package credentials out of the download.
    url = f'https://github.com/{release.REPOSITORY}/releases/download/{tag}/{path.name}'
    subprocess.run(['curl', '-q', '--fail', '--silent', '--show-error', '--location',
                    '--proto', '=https', '--proto-redir', '=https', '--retry', '2',
                    '--connect-timeout', '15', '--max-time', '300', '--output', str(path), url],
                   check=True, env={k: v for k, v in os.environ.items() if k != 'GH_TOKEN'})


def verified_digest(tag, expected_id, event_sha):
    commit = release.resolve_tag(tag)
    require(not expected_id or commit == event_sha, 'publication commit differs from live tag')
    rid, assets = inventory(tag, expected_id)
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        for name, (_, size, digest) in assets.items():
            path = directory / name
            download(tag, path)
            require(path.stat().st_size == size and 'sha256:' + release.sha256(path) == digest,
                    'release asset mismatch: ' + name)
        builder = builder_sha(json.loads((directory / 'release-manifest.json').read_bytes()))
        manifest = release.verify_assets(directory, tag, commit, workflow_sha=builder)
    release.check_tag(tag, commit)
    require(inventory(tag, str(rid)) == (rid, assets), 'release inventory changed')
    print(f'Verified release {rid} for {tag} at {commit}, builder {builder or commit}')
    return manifest['image']['digest']


def request(method, path, headers, body=None):
    # HTTPSConnection never follows redirects. No challenge or asset supplies a host.
    conn = http.client.HTTPSConnection('ghcr.io', timeout=30)
    try:
        conn.request(method, path, body, headers)
        response = conn.getresponse()
        return response.status, response.headers, response.read()
    finally:
        conn.close()


def authorization(actor=None, token=None):
    headers = {}
    scope = 'pull'
    if actor:
        credentials = base64.b64encode(f'{actor}:{token}'.encode()).decode()
        headers['Authorization'] = 'Basic ' + credentials
        scope = 'pull,push'
    status, _, data = request('GET', f'/token?service=ghcr.io&scope=repository:{PACKAGE}:{scope}', headers)
    require(status == 200, f'GHCR token request returned {status}')
    bearer = json.loads(data)['token']
    require(isinstance(bearer, str) and re.fullmatch(r'[A-Za-z0-9._~+/-]+=*', bearer),
            'invalid GHCR bearer token')
    return {'Authorization': 'Bearer ' + bearer, 'Accept': ', '.join(MEDIA)}


def fetch(ref, digest, auth, *, allow_missing=False):
    status, headers, data = request('GET', MANIFESTS + ref, auth)
    if allow_missing and status == 404:
        errors = json.loads(data).get('errors')
        require(isinstance(errors, list) and len(errors) == 1 and errors[0]['code'] == 'MANIFEST_UNKNOWN',
                'unexpected registry error for tag')
        return None
    require(status == 200, f'GHCR manifest lookup returned {status}')
    require('sha256:' + hashlib.sha256(data).hexdigest() == digest
            and headers.get('Docker-Content-Digest') == digest, 'GHCR digest conflict')
    media = headers.get('Content-Type')
    require(media in MEDIA and json.loads(data)['mediaType'] == media, 'unexpected GHCR media type')
    return media, data


def promote(tag, digest, actor, token):
    reader = authorization()
    media, data = fetch(digest, digest, reader)
    if fetch(tag, digest, reader, allow_missing=True):
        return
    writer = authorization(actor, token)
    if fetch(tag, digest, writer, allow_missing=True) is None:
        status, headers, _ = request('PUT', MANIFESTS + tag,
                                     {**writer, 'Content-Type': media, 'If-None-Match': '*'}, data)
        require(status == 201 and headers.get('Docker-Content-Digest') == digest,
                f'GHCR manifest write not confirmed (HTTP {status})')
    # A concurrent write may be visible to the writer before anonymous pulls work.
    fetch(tag, digest, reader)


def main():
    tag = resolve(os.environ)
    digest = verified_digest(tag, os.environ['RELEASE_ID'], os.environ['GITHUB_SHA'])
    promote(tag, digest, os.environ['GITHUB_ACTOR'], os.environ['GH_TOKEN'])
    print(f'Confirmed ghcr.io/{PACKAGE}:{tag} at {digest}')


if __name__ == '__main__':
    main()
