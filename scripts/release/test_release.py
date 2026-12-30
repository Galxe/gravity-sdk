"""Behavior tests use real staged bytes and a stateful, offline GitHub boundary."""
from copy import deepcopy
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import release

COMMIT = 'a' * 40
TAG = 'v1.11.0'
IMAGE_DIGEST = 'sha256:' + 'b' * 64


def valid_policy():
    return ({'enabled': True}, [{
        'target': 'tag', 'enforcement': 'active', 'bypass_actors': [],
        'conditions': {'ref_name': {'include': ['refs/tags/v*'], 'exclude': []}},
        'rules': [{'type': 'update'}, {'type': 'deletion'}],
    }], {
        'name': 'release', 'can_admins_bypass': False,
        'protection_rules': [{'type': 'required_reviewers', 'prevent_self_review': True,
                              'reviewers': [{'type': 'Team', 'reviewer': {'id': 1}}]}],
        'deployment_branch_policy': {'protected_branches': False, 'custom_branch_policies': True},
    }, [{'name': 'v*', 'type': 'tag'}])


class PolicyTests(unittest.TestCase):
    def test_built_binary_glibc_requirements_are_bounded(self):
        for version, accepted in [('2.17', True), ('2.35', True), ('2.36', False), ('3.0', False)]:
            with self.subTest(version=version), patch.object(
                    release.subprocess, 'check_output', return_value='Name: GLIBC_' + version):
                if accepted:
                    release.check_abi(Path('/unused'))
                else:
                    with self.assertRaisesRegex(ValueError, 'GLIBC exceeds'):
                        release.check_abi(Path('/unused'))

    def test_unknown_binary_abi_fails_closed(self):
        with patch.object(release.subprocess, 'check_output', return_value='no version information'):
            with self.assertRaisesRegex(ValueError, 'cannot establish'):
                release.check_abi(Path('/unused'))

    def test_accepts_complete_policy(self):
        with patch('sys.stderr', new_callable=io.StringIO) as log:
            release.check_policy(*valid_policy())
        self.assertEqual(log.getvalue(), '')

    def test_standalone_audit_warns_when_github_omits_bypass_actors(self):
        immutable, rulesets, environment, policies = valid_policy()
        del rulesets[0]['bypass_actors']
        responses = {
            release.REPO_API + '/rulesets/1': rulesets[0],
            release.REPO_API + '/immutable-releases': immutable,
            release.REPO_API + '/environments/release': environment,
            release.REPO_API + '/environments/release/deployment-branch-policies':
                {'total_count': 1, 'branch_policies': policies},
        }
        with patch.object(release, 'pages', return_value=[{'id': 1}]), \
                patch.object(release, 'api', side_effect=responses.__getitem__), \
                patch('sys.stderr', new_callable=io.StringIO) as log:
            release.audit_policy()
        self.assertRegex(log.getvalue(), 'warning.*bypass_actors.*cannot verify')

    def test_one_ruleset_must_restrict_both_operations(self):
        policy = valid_policy()
        rulesets = policy[1]
        rule = rulesets.pop()
        del rule['bypass_actors']
        rulesets.extend(dict(rule, rules=[item]) for item in rule['rules'])
        with self.assertRaises(ValueError):
            release.check_policy(*policy)

    def test_invalid_bypass_list_disqualifies_only_its_own_ruleset(self):
        for actors in (None, False, 0, '', '[]', {}, [{'actor_type': 'OrganizationAdmin'}]):
            with self.subTest(actors=actors):
                policy = valid_policy()
                rule = policy[1].pop()
                policy[1].append(dict(rule, bypass_actors=actors))
                with self.assertRaises(ValueError):
                    release.check_policy(*policy)
                policy[1].append(rule)
                release.check_policy(*policy)

    def test_each_missing_boundary_fails(self):
        mutations = [
            lambda p: p[0].update(enabled=False),
            lambda p: p[0].clear(),
            lambda p: p[1].clear(),
            lambda p: p[1][0].update(enforcement='evaluate'),
            lambda p: p[1][0].update(target='branch'),
            lambda p: p[1][0].update(bypass_actors=[{'actor_type': 'RepositoryRole', 'actor_id': 5}]),
            lambda p: p[1][0]['conditions']['ref_name'].update(exclude=['refs/tags/v1*']),
            lambda p: p[1][0]['conditions']['ref_name'].update(include=['refs/tags/v2*']),
            lambda p: p[1][0]['rules'].pop(),
            lambda p: p[2].update(can_admins_bypass=True),
            lambda p: p[2].pop('can_admins_bypass'),
            lambda p: p[2].update(name='default'),
            lambda p: p[2]['protection_rules'].clear(),
            lambda p: p[2]['protection_rules'][0].update(prevent_self_review=False),
            lambda p: p[2]['protection_rules'][0].update(reviewers=[]),
            lambda p: p[2].update(deployment_branch_policy=None),
            lambda p: p[2]['deployment_branch_policy'].update(custom_branch_policies=1),
            lambda p: p[2]['deployment_branch_policy'].update(extra=True),
            lambda p: p[3].append({'name': '*', 'type': 'branch'}),
            lambda p: p[3].clear(),
            lambda p: p[3][0].update(name='*'),
        ]
        for index, mutate in enumerate(mutations):
            with self.subTest(boundary=index):
                policy = deepcopy(valid_policy())
                mutate(policy)
                with self.assertRaises(ValueError):
                    release.check_policy(*policy)

    def test_audit_refuses_partial_policy_response(self):
        for response in [{'total_count': 31, 'branch_policies': []},
                         {'total_count': True, 'branch_policies': valid_policy()[3]},
                         {'total_count': 0}, {'total_count': 0, 'branch_policies': None}]:
            with self.subTest(response=response), patch.object(release, 'pages', return_value=[]), \
                    patch.object(release, 'api', return_value=response), self.assertRaisesRegex(ValueError, 'incomplete'):
                release.audit_policy()

    def test_audit_propagates_api_permission_failure(self):
        with patch.object(release, 'pages', side_effect=subprocess.CalledProcessError(1, 'gh')):
            with self.assertRaises(subprocess.CalledProcessError):
                release.audit_policy()

    def test_full_tags_and_commits_only(self):
        for tag in ('v1.2.3', 'v1.2.3-rc.1', 'v1.2.3-hotfix1'):
            release.validate_identity(tag, COMMIT)
        for tag in ('v1.2.3/other', 'v1.2.3 trailing', 'v1.2', 'main', 'v1.2.3\n'):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release.validate_identity(tag, COMMIT)
        for commit in ('a' * 39, 'A' * 40, 'main', ''):
            with self.assertRaises(ValueError):
                release.validate_identity(TAG, commit)


class GitHubFixture:
    """Emulate only authenticated HTTP and gh verification, with no publication route."""
    def __init__(self, tag=TAG):
        self.tag = tag
        self.calls = []
        self.exists = False
        self.uploads = {}
        self.reads = []
        self.published = False
        self.corrupt_download = False
        self.extra_download = False
        self.upload_fails = False
        self.publish_after_first = False
        self.annotated = False
        self.tag_objects = {}
        self.signature_fails = False
        self.ref = COMMIT

    def draft(self):
        return dict(id=42, tag_name=self.tag, target_commitish=COMMIT, draft=not self.published,
                    published_at='2026-12-22T00:00:00Z' if self.published else None,
                    prerelease='-' in self.tag)

    def __call__(self, *args):
        self.calls.append(args)
        if args[:3] == ('api', '--paginate', '--slurp'):
            assert args[3] == 'repos/Galxe/gravity-sdk/releases?per_page=100'
            return json.dumps([[], [self.draft()] if self.exists else []])
        if args[:2] == ('attestation', 'verify'):
            for flag, value in [('--repo', release.REPOSITORY), ('--signer-workflow', release.WORKFLOW),
                                ('--signer-digest', COMMIT), ('--source-ref', 'refs/tags/' + self.tag),
                                ('--source-digest', COMMIT)]:
                assert args[args.index(flag) + 1] == value
            assert '--deny-self-hosted-runners' in args
            if self.signature_fails:
                raise subprocess.CalledProcessError(1, 'gh attestation verify')
            return '{}'
        assert args[0] == 'api'
        if args[1] == 'repos/Galxe/gravity-sdk/git/ref/tags/' + self.tag:
            if self.annotated:
                # A new target requires a new tag object. Old objects keep their original target.
                oid = hashlib.sha256(self.ref.encode()).hexdigest()[:40]
                self.tag_objects[oid] = self.ref
                return json.dumps({'object': {'type': 'tag', 'sha': oid}})
            return json.dumps({'object': {'type': 'commit', 'sha': self.ref}})
        if args[1].startswith('repos/Galxe/gravity-sdk/git/tags/'):
            return json.dumps({'object': {'type': 'commit', 'sha': self.tag_objects[args[1].split('/')[-1]]}})
        if args[1] == 'repos/Galxe/gravity-sdk/releases':
            assert not self.exists and 'POST' in args and 'draft=true' in args
            assert 'target_commitish=' + COMMIT in args and 'tag_name=' + self.tag in args
            assert 'prerelease=' + str('-' in self.tag).lower() in args
            assert not any('make_latest' in arg for arg in args)
            assert 'ghcr.io/galxe/gravity_node@' + IMAGE_DIGEST in ' '.join(args)
            self.exists = True
            return json.dumps(self.draft())
        if args[1] == 'repos/Galxe/gravity-sdk/releases/42':
            draft = self.draft()
            draft['assets'] = [dict(name=name, id=i, state='uploaded')
                               for i, name in enumerate(self.uploads, 1)]
            if self.extra_download and self.uploads:
                draft['assets'].append(dict(name='unexpected', id=99, state='uploaded'))
            return json.dumps(draft)
        if args[1].startswith('https://uploads.github.com/repos/Galxe/gravity-sdk/releases/42/assets?name='):
            assert self.exists and not self.published and 'POST' in args
            path = Path(args[args.index('--input') + 1])
            assert path.name not in self.uploads and args[1].endswith('=' + path.name)
            if self.upload_fails:
                raise subprocess.CalledProcessError(1, 'upload')
            self.uploads[path.name] = path.read_bytes()
            if self.publish_after_first:
                self.published = True
            return json.dumps({'id': len(self.uploads), 'name': path.name, 'state': 'uploaded'})
        raise AssertionError(args)

    def download(self, asset_id, path):
        name = list(self.uploads)[asset_id - 1]
        self.reads.append(name)
        path.write_bytes(b'tampered' if self.corrupt_download else self.uploads[name])


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        (self.directory / 'gravity_node').write_bytes(b'node production bytes\x00\xff' * 100)
        (self.directory / 'gravity_cli').write_bytes(b'cli production bytes\x00\xfe' * 100)
        release.make_manifest(self.directory, TAG, COMMIT, IMAGE_DIGEST, 123, 1)
        for bundle in ('binary-provenance.jsonl', 'manifest-provenance.jsonl', 'image-provenance.jsonl'):
            (self.directory / bundle).write_text('{"test_bundle":true}\n')
        self.remote = GitHubFixture()
        downloads = patch.object(release, 'download', side_effect=lambda *args: self.remote.download(*args))
        downloads.start()
        self.addCleanup(downloads.stop)
        self.env = patch.dict(os.environ, {'GH_TOKEN': 'test-publisher', 'RELEASE_POLICY_TOKEN': 'test-policy'})
        self.env.start()
        self.addCleanup(self.env.stop)

    def stage(self):
        with patch.object(release, 'gh', side_effect=self.remote), patch.object(release, 'audit_policy') as audit:
            release.stage(self.directory, TAG, COMMIT)
            audit.assert_called_once()
        self.assertEqual(os.environ['GH_TOKEN'], 'test-publisher')

    def test_manifest_hashes_actual_bytes_and_binds_release(self):
        manifest = json.loads((self.directory / 'release-manifest.json').read_text())
        self.assertEqual(manifest['source_commit'], COMMIT)
        self.assertEqual(manifest['tag'], TAG)
        self.assertEqual(manifest['workflow'], release.WORKFLOW)
        self.assertEqual(manifest['image']['digest'], IMAGE_DIGEST)
        for binary in release.BINARIES:
            expected = hashlib.sha256((self.directory / binary).read_bytes()).hexdigest()
            self.assertEqual(manifest['artifacts'][binary]['sha256'], expected)

    def test_verifies_all_subjects_and_reads_back_every_asset_then_stops_in_draft(self):
        self.stage()
        subjects = [call[2] for call in self.remote.calls if call[:2] == ('attestation', 'verify')]
        self.assertCountEqual(subjects, [str(self.directory / name) for name in (
            'gravity_node', 'gravity_cli', 'release-manifest.json')] + [
                'oci://ghcr.io/galxe/gravity_node@' + IMAGE_DIGEST])
        self.assertCountEqual(self.remote.reads, [p.name for p in self.directory.iterdir()])
        self.assertTrue(self.remote.exists)
        self.assertFalse(self.remote.published)

    def test_prerelease_suffix_is_preserved_in_draft(self):
        candidate = 'v1.11.0-rc.1'
        release.make_manifest(self.directory, candidate, COMMIT, IMAGE_DIGEST, 123, 1)
        self.remote = GitHubFixture(candidate)
        with patch.object(release, 'gh', side_effect=self.remote), patch.object(release, 'audit_policy'):
            release.stage(self.directory, candidate, COMMIT)
        self.assertFalse(self.remote.published)

    def test_changes_to_the_protected_tag_stop_staging(self):
        self.remote.ref = 'c' * 40
        with self.assertRaisesRegex(ValueError, 'tag'):
            self.stage()
        self.assertFalse(self.remote.exists)

    def test_early_publication_during_readback_is_detected(self):
        download = self.remote.download

        def publish_early(*args):
            download(*args)
            self.remote.published = True
        self.remote.download = publish_early
        with self.assertRaisesRegex(ValueError, 'draft'):
            self.stage()

    def test_existing_draft_or_release_cannot_be_modified(self):
        self.remote.exists = True
        for published in (False, True):
            self.remote.published = published
            with self.subTest(published=published), self.assertRaisesRegex(ValueError, 'already exists'):
                self.stage()
            self.assertFalse(self.remote.uploads)

    def test_annotated_tag_resolves_to_approved_commit(self):
        self.remote.annotated = True
        self.stage()
        self.assertTrue(self.remote.exists)

    def test_premature_publication_stops_further_uploads(self):
        self.remote.publish_after_first = True
        with self.assertRaisesRegex(ValueError, 'draft'):
            self.stage()
        self.assertEqual(len(self.remote.uploads), 1)

    def test_rerun_cannot_rewrite_successful_release(self):
        self.stage()
        with self.assertRaisesRegex(ValueError, 'already exists'):
            self.stage()
        self.assertEqual(len(self.remote.uploads), 8)

    def test_tampered_upload_stays_draft(self):
        self.remote.corrupt_download = True
        with self.assertRaisesRegex(ValueError, 'uploaded bytes differ'):
            self.stage()
        self.assertTrue(self.remote.exists)
        self.assertFalse(self.remote.published)

    def test_unexpected_remote_asset_stays_draft(self):
        self.remote.extra_download = True
        with self.assertRaisesRegex(ValueError, 'inventory mismatch'):
            self.stage()
        self.assertFalse(self.remote.published)

    def test_failed_upload_cannot_publish_and_rerun_refuses_draft(self):
        self.remote.upload_fails = True
        with self.assertRaises(subprocess.CalledProcessError):
            self.stage()
        self.assertFalse(self.remote.published)
        with self.assertRaisesRegex(ValueError, 'already exists'):
            self.stage()

    def test_invalid_signature_never_creates_release(self):
        self.remote.signature_fails = True
        with self.assertRaises(subprocess.CalledProcessError):
            self.stage()
        self.assertFalse(self.remote.exists)

    def test_changed_local_bytes_or_missing_proof_never_create_release(self):
        (self.directory / 'gravity_node').write_bytes(b'changed')
        with self.assertRaisesRegex(ValueError, 'digest mismatch'):
            self.stage()
        self.assertFalse(self.remote.exists)
        (self.directory / 'image-provenance.jsonl').unlink()
        with self.assertRaisesRegex(ValueError, 'inventory'):
            self.stage()

    def test_wrong_source_tag_or_workflow_never_create_release(self):
        path = self.directory / 'release-manifest.json'
        original = json.loads(path.read_text())
        for field, value in [('source_commit', 'c' * 40), ('tag', 'v0.0.1'),
                             ('repository', 'attacker/repo'), ('workflow', 'attacker/repo/build.yml')]:
            manifest = dict(original, **{field: value})
            path.write_text(json.dumps(manifest))
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'source identity'):
                self.stage()
        self.assertFalse(self.remote.exists)

    def test_linked_asset_rejected(self):
        (self.directory / 'gravity_cli').unlink()
        (self.directory / 'gravity_cli').symlink_to(self.directory / 'gravity_node')
        with self.assertRaisesRegex(ValueError, 'linked asset'):
            self.stage()

    def test_missing_live_policy_never_creates_release_and_restores_token(self):
        with patch.object(release, 'gh', side_effect=self.remote), patch.object(
                release, 'audit_policy', side_effect=ValueError('policy missing')):
            with self.assertRaisesRegex(ValueError, 'policy missing'):
                release.stage(self.directory, TAG, COMMIT)
        self.assertEqual(os.environ['GH_TOKEN'], 'test-publisher')
        self.assertFalse(self.remote.calls)

    def test_policy_reader_is_separate_from_publication_identity(self):
        def audit(*, request=None):
            self.assertEqual(os.environ['GH_TOKEN'], 'test-policy')
        def remote(*args):
            self.assertEqual(os.environ['GH_TOKEN'], 'test-publisher')
            return self.remote(*args)
        with patch.object(release, 'gh', side_effect=remote), patch.object(release, 'audit_policy', side_effect=audit):
            release.stage(self.directory, TAG, COMMIT)

    def test_manifest_cli_runs_without_network(self):
        for bundle in ('binary-provenance.jsonl', 'manifest-provenance.jsonl', 'image-provenance.jsonl'):
            (self.directory / bundle).unlink()
        subprocess.run(['python3', str(Path(release.__file__)), 'manifest', '--directory', str(self.directory),
                        '--tag', TAG, '--commit', COMMIT, '--image-digest', IMAGE_DIGEST,
                        '--run-id', '999', '--run-attempt', '2'], check=True)
        manifest = json.loads((self.directory / 'release-manifest.json').read_text())
        self.assertEqual((manifest['run_id'], manifest['run_attempt']), ('999', '2'))


if __name__ == '__main__':
    unittest.main()
