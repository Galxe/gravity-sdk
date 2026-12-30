"""Offline release and GHCR boundaries for Docker version tagging."""
import base64
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

import docker_tag
import release
from test_dispatch import context, CONTROL, SOURCE, TAG
import dispatch

MEDIA = 'application/vnd.docker.distribution.manifest.v2+json'
RAW = json.dumps(dict(schemaVersion=2, mediaType=MEDIA), indent=2).encode() + b'\n'
DIGEST = 'sha256:' + hashlib.sha256(RAW).hexdigest()
WORKFLOW = release.REPOSITORY + '/.github/workflows/docker-tag.yml'


def trigger(auto=False):
    ref = 'refs/tags/' + TAG if auto else release.MAIN_REF
    sha = SOURCE if auto else CONTROL
    return context(ref, GITHUB_EVENT_NAME='release' if auto else 'workflow_dispatch',
                   GITHUB_WORKFLOW_REF=WORKFLOW + '@' + ref, GITHUB_WORKFLOW_SHA=sha,
                   GITHUB_SHA=sha, RELEASE_ID='42' if auto else '',
                   RELEASE_ACTION='published' if auto else '', GITHUB_ACTOR='octo', GH_TOKEN='fake')


class TriggerTests(unittest.TestCase):
    def test_only_protected_product_tag_or_manual_main(self):
        for auto in (True, False):
            env = trigger(auto)
            self.assertEqual(docker_tag.resolve(env), TAG)
            for update in [dict(GITHUB_REPOSITORY='fork/gravity-sdk'), dict(REF_PROTECTED='false'),
                           dict(RUNNER_KIND='self-hosted'), dict(GITHUB_EVENT_NAME='push'),
                           dict(GITHUB_WORKFLOW_REF=release.WORKFLOW + '@' + env['GITHUB_REF']),
                           dict(GITHUB_WORKFLOW_SHA='0' * 40), dict(GITHUB_RUN_ID='１２'),
                           dict(GITHUB_RUN_ATTEMPT='0'), dict(GH_TOKEN=''), dict(GITHUB_ACTOR='a:b'),
                           dict(GITHUB_REF='refs/heads/test', GITHUB_WORKFLOW_REF=WORKFLOW+'@refs/heads/test'),
                           dict(INPUT_TAG='../foo'), dict(INPUT_TAG='latest'), dict(INPUT_TAG=TAG+'\n'),
                           dict(INPUT_TAG=TAG+'a'*128)]:
                with self.subTest(update=update), self.assertRaises(ValueError):
                    docker_tag.resolve(dict(env, **update))
        for update in (dict(INPUT_TAG='v1.2.3'), dict(RELEASE_ACTION='edited'), dict(RELEASE_ID='01')):
            with self.assertRaises(ValueError):
                docker_tag.resolve(dict(trigger(True), **update))

    def test_workflow_limits(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/docker-tag.yml').read_text()
        self.assertEqual(re.findall(r'^      (\w+):', workflow.split('    inputs:')[1].split('\n\n')[0], re.M),
                         ['tag'])
        self.assertIn('types: [published]', workflow)
        self.assertIn('group: docker-tag-${{ inputs.tag || github.event.release.tag_name }}', workflow)
        self.assertIn('environment: release', workflow)
        self.assertRegex(workflow, r'actions/checkout@[0-9a-f]{40}\b')
        self.assertIn('persist-credentials: false', workflow)
        self.assertEqual(re.findall(r'([\w-]+): write', workflow), ['packages'])
        self.assertNotIn('secrets.', workflow)
        self.assertIn('GH_TOKEN: ${{ github.token }}', workflow)
        self.assertNotRegex(workflow, r'run:.*\$\{\{')


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        for name in release.ASSETS:
            (self.dir / name).write_bytes(b'content')
        self.build = dict(commit=SOURCE, tag=TAG, runner='github-hosted', attempt='2', run_id='123')
        self.manifest = release.make_manifest(self.dir, TAG, SOURCE, DIGEST, '123', '2',
                                              request=dispatch.resolve(context()), build=self.build)
        self.info = dict(id=42, draft=False, immutable=True, tag_name=TAG, published_at='2026-12-30T01:02:03Z')
        repo = dict(full_name=release.REPOSITORY)
        self.run = dict(id=123, run_attempt=2, event='workflow_dispatch', path='.github/workflows/release.yml',
                        repository=repo, head_repository=repo, head_branch='main', head_sha=CONTROL,
                        status='completed', conclusion='success')
        self.proof = (Path(__file__).parent / 'fixtures/gh-2.74.2-verified-run.json').read_text().replace(
            'actions/attest-demo/actions/runs/8788389601/attempts/1',
            'Galxe/gravity-sdk/actions/runs/123/attempts/2')
        self.refresh()

    def refresh(self):
        self.info['assets'] = [dict(name=n, id=i, state='uploaded', size=(self.dir / n).stat().st_size,
                                    digest='sha256:' + release.sha256(self.dir / n))
                               for i, n in enumerate(release.ASSETS, 1)]

    def exercise(self, auto=False):
        def download(cmd, *, check, env):
            self.assertTrue(check)
            self.assertEqual(cmd[:2], ['curl', '-q'])
            self.assertNotIn('GH_TOKEN', env)
            self.assertNotIn('fake', ' '.join(cmd))
            self.assertEqual(cmd[cmd.index('--proto') + 1], '=https')
            self.assertEqual(cmd[cmd.index('--proto-redir') + 1], '=https')
            out = Path(cmd[cmd.index('--output') + 1])
            self.assertEqual(cmd[-1], f'https://github.com/Galxe/gravity-sdk/releases/download/{TAG}/{out.name}')
            out.write_bytes((self.dir / out.name).read_bytes())

        responses = {'/git/ref/tags/'+TAG: {'object': dict(type='commit', sha=SOURCE)},
                     '/releases/tags/'+TAG: self.info, '/actions/runs/123/attempts/2': self.run}
        with patch.dict(os.environ, trigger(auto), clear=True), \
                patch.object(release, 'api', side_effect=lambda path: responses[path.removeprefix(release.REPO_API)]), \
                patch.object(subprocess, 'run', side_effect=download), \
                patch.object(release, 'gh', return_value=self.proof) as gh, \
                patch.object(docker_tag, 'promote') as promote:
            docker_tag.main()
            promote.assert_called_once_with(TAG, DIGEST, 'octo', 'fake')
            self.assertEqual(gh.call_count, 4)
            return [call.args for call in gh.call_args_list]

    def test_public_download_failure_stops_before_promotion(self):
        with patch.object(subprocess, 'run', side_effect=subprocess.CalledProcessError(22, ['curl'])), \
                patch.object(docker_tag, 'promote') as promote, self.assertRaises(subprocess.CalledProcessError):
            docker_tag.download(TAG, self.dir / 'gravity_cli')
        promote.assert_not_called()

    def test_manual_backfill_and_direct_publication_verify_all_subjects(self):
        for args in self.exercise():
            self.assertIn('https://github.com/' + release.WORKFLOW + '@refs/heads/main', args)
            self.assertEqual(args[args.index('--signer-digest')+1], CONTROL)
        release.make_manifest(self.dir, TAG, SOURCE, DIGEST, '123', '2')
        self.refresh()
        for args in self.exercise(True):
            self.assertIn('refs/tags/' + TAG, args)
            self.assertEqual(args[args.index('--signer-digest')+1], SOURCE)

    def test_release_metadata_and_inventory(self):
        assets = self.info['assets']
        for change in [dict(draft=True), dict(immutable=1), dict(published_at=None), dict(id=43),
                       dict(published_at=True), dict(tag_name='v1.0.0'), dict(assets=assets[:-1]),
                       dict(assets=assets+[assets[0]])]:
            with self.subTest(change=change), patch.dict(self.info, change), self.assertRaises(ValueError):
                self.exercise(True)
        for change in [dict(id=True), dict(id=2), dict(name='../x'), dict(state='new'),
                       dict(size=10), dict(digest='sha256:'+'f'*64)]:
            with self.subTest(change=change), patch.dict(assets[0], change), self.assertRaises(ValueError):
                self.exercise()

    def test_attempt_identity_and_result_are_independent_of_manifest(self):
        for change in [dict(repository=dict(full_name='fork/sdk')), dict(head_repository=dict(full_name='fork/sdk')),
                       dict(id=124), dict(id='123'), dict(run_attempt='2'), dict(run_attempt=1),
                       dict(event='push'), dict(path='release.yml'),
                       dict(head_branch='other'), dict(head_sha=SOURCE), dict(conclusion='failure'),
                       dict(status='queued')]:
            with self.subTest(change=change), patch.dict(self.run, change), self.assertRaises(ValueError):
                self.exercise()
        self.proof = self.proof.replace('attempts/2', 'attempts/1')
        with self.assertRaisesRegex(ValueError, 'provenance'):
            self.exercise()

    def test_live_tag_and_release_are_checked_again_after_verification(self):
        with patch.object(release, 'resolve_tag', side_effect=[SOURCE, CONTROL]), self.assertRaisesRegex(
                ValueError, 'remote tag'):
            self.exercise()
        with patch.object(release, 'resolve_tag', return_value=CONTROL), self.assertRaisesRegex(
                ValueError, 'publication commit'):
            self.exercise(True)
        with patch.object(docker_tag, 'inventory', wraps=docker_tag.inventory) as inventory:
            self.exercise()
            self.assertEqual([c.args for c in inventory.call_args_list], [(TAG, ''), (TAG, '42')])

    def test_untrusted_manifest_cannot_select_api_path_or_product(self):
        for change in [dict(run_id='../x'), dict(run_attempt='٢'), dict(run_id=123), dict(run_attempt='0'),
                       dict(schema_version=True), dict(source_commit=CONTROL), dict(workflow_ref='refs/tags/main'),
                       dict(image=dict(name='evil.io/other', digest=DIGEST))]:
            (self.dir / 'release-manifest.json').write_text(json.dumps(dict(self.manifest, **change)))
            self.refresh()
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.exercise()


MISSING = (404, {}, b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}')
IMAGE = (200, {'Content-Type': MEDIA, 'Docker-Content-Digest': DIGEST}, RAW)
CREATED = (201, {'Docker-Content-Digest': DIGEST}, b'')
TOKEN = (200, {}, b'{"token":"reader"}')
WRITER = (200, {}, b'{"token":"writer"}')


class RegistryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
                cls.calls.append((self.command, self.path, self.headers, body))
                status, headers, data = cls.responses.pop(0)
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.end_headers()
                self.wfile.write(data)

            do_PUT = do_GET

            def log_message(self, *args):
                pass

        server = HTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        cls.addClassCleanup(server.server_close)
        cls.addClassCleanup(thread.join)
        cls.addClassCleanup(server.shutdown)
        cls.address = server.server_address

    def exercise(self, *responses):
        def connect(host, timeout):
            self.assertEqual(host, 'ghcr.io')
            return http.client.HTTPConnection(*self.address, timeout=timeout)

        type(self).calls = []
        type(self).responses = list(responses)
        with patch('http.client.HTTPSConnection', side_effect=connect):
            docker_tag.promote(TAG, DIGEST, 'octo', 'fake')
        self.assertFalse(self.responses)

    def test_exact_bytes_scoped_tokens_recheck_conditional_write_and_public_readback(self):
        self.exercise(TOKEN, IMAGE, MISSING, WRITER, MISSING, CREATED, IMAGE)
        prefix = '/v2/galxe/gravity_node/manifests/'
        self.assertEqual([p for _, p, _, _ in self.calls if p.startswith(prefix)],
                         [prefix+DIGEST] + [prefix+TAG]*4)
        self.assertIn('scope=repository:galxe/gravity_node:pull,push', self.calls[3][1])
        basic = base64.b64encode(b'octo:fake').decode()
        self.assertEqual([h.get('Authorization') for _, _, h, _ in self.calls],
                         [None, 'Bearer reader', 'Bearer reader', 'Basic '+basic,
                          'Bearer writer', 'Bearer writer', 'Bearer reader'])
        method, _, headers, body = self.calls[5]
        self.assertEqual((method, headers['Content-Type'], headers['If-None-Match'], body), ('PUT', MEDIA, '*', RAW))

    def test_existing_or_concurrent_match_never_writes(self):
        self.exercise(TOKEN, IMAGE, IMAGE)
        self.exercise(TOKEN, IMAGE, MISSING, WRITER, IMAGE, IMAGE)
        self.assertEqual(self.calls[-1][2]['Authorization'], 'Bearer reader')
        self.assertNotIn('PUT', [c[0] for c in self.calls])

    def test_writer_only_match_does_not_confirm_a_public_tag(self):
        with self.assertRaisesRegex(ValueError, 'lookup returned 404'):
            self.exercise(TOKEN, IMAGE, MISSING, WRITER, IMAGE, MISSING)
        self.assertEqual(self.calls[-1][2]['Authorization'], 'Bearer reader')
        self.assertNotIn('PUT', [c[0] for c in self.calls])

    def test_no_overwrite_or_fallback_on_errors(self):
        conflict = (200, IMAGE[1], RAW+b' ')
        redirect = (307, {'Location': 'https://other.example/'}, b'')
        wrong_header = (200, {'Content-Type': MEDIA, 'Docker-Content-Digest': DIGEST.upper()}, RAW)
        for bad in [conflict, wrong_header, redirect, (403, {}, b''), (404, {}, b'{}'), (401, {}, MISSING[2]),
                    (404, {}, b'{"errors":[{"code":"NAME_UNKNOWN"}]}'),
                    (404, {}, b'{"errors":[{"code":"MANIFEST_UNKNOWN"},{"code":"DENIED"}]}')]:
            for previous in [(TOKEN, IMAGE), (TOKEN, IMAGE, MISSING, WRITER)]:
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    self.exercise(*previous, bad)
                self.assertNotIn('PUT', [c[0] for c in self.calls])
        wrong_media = (200, {'Content-Type': 'application/vnd.oci.image.manifest.v1+json',
                             'Docker-Content-Digest': DIGEST}, RAW)
        for sequence in [(TOKEN, conflict), (TOKEN, wrong_media), (TOKEN, MISSING),
                         (TOKEN, IMAGE, MISSING, (403, {}, b'denied')),
                         (TOKEN, IMAGE, MISSING, WRITER, MISSING, (201, {}, b'')),
                         (TOKEN, IMAGE, MISSING, redirect), (TOKEN, IMAGE, MISSING, WRITER, MISSING, redirect),
                         (TOKEN, IMAGE, MISSING, WRITER, MISSING, CREATED, MISSING),
                         (TOKEN, IMAGE, MISSING, WRITER, MISSING, CREATED, conflict)]:
            with self.subTest(sequence=sequence), self.assertRaises(ValueError):
                self.exercise(*sequence)
