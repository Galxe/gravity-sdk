"""Offline checks for building a reviewed tag from a separately reviewed workflow."""
import json
import os
import subprocess
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import release
import dispatch
from test_release import valid_policy, IMAGE_DIGEST, GitHubFixture

TAG = 'v3.4.5-rc.2'
SOURCE = 'c' * 40
CONTROL = 'a' * 40
REF = 'refs/heads/main'


def context(ref=REF, **overrides):
    env = dict(GITHUB_REPOSITORY=release.REPOSITORY, GITHUB_REF=ref, GITHUB_SHA=CONTROL,
               GITHUB_WORKFLOW_REF=release.WORKFLOW + '@' + ref, GITHUB_WORKFLOW_SHA=CONTROL,
               GITHUB_EVENT_NAME='workflow_dispatch', REF_PROTECTED='true', RUNNER_KIND='github-hosted',
               INPUT_TAG=TAG, INPUT_SOURCE_COMMIT=SOURCE, APPROVED_WORKFLOW_SHA=CONTROL,
               GITHUB_RUN_ID='123', GITHUB_RUN_ATTEMPT='2')
    return dict(env, **overrides)


class DispatchTests(unittest.TestCase):
    def test_protected_branch_and_product_are_independent(self):
        for ref in (REF, 'refs/heads/branch-v1.10'):
            request = dispatch.resolve(context(ref))
            self.assertEqual((request.tag, request.commit), (TAG, SOURCE))
            self.assertEqual(request.workflow_sha, CONTROL)
            self.assertEqual(request.environment, 'release-backfill')

    def test_untrusted_context_cannot_select_a_build(self):
        for change in [dict(GITHUB_REPOSITORY='other/repo'), dict(REF_PROTECTED='false'),
                       dict(GITHUB_EVENT_NAME='push'), dict(GITHUB_EVENT_NAME='pull_request'),
                       dict(APPROVED_WORKFLOW_SHA=''), dict(APPROVED_WORKFLOW_SHA='b'*40),
                       dict(GITHUB_WORKFLOW_SHA=SOURCE), dict(GITHUB_WORKFLOW_REF='other@'+REF),
                       dict(RUNNER_KIND='self-hosted'), dict(INPUT_TAG='latest'),
                       dict(INPUT_TAG=TAG + '\nsource=evil'), dict(GITHUB_RUN_ID='')]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                dispatch.resolve(context(**change))

    def test_direct_tag_cannot_select_another_tag(self):
        ref = 'refs/tags/v2.1.0'
        for event, tag in [('push', ''), ('workflow_dispatch', 'v2.1.0')]:
            req = dispatch.resolve(context(ref, GITHUB_EVENT_NAME=event, INPUT_TAG=tag, INPUT_SOURCE_COMMIT=''))
            self.assertEqual((req.tag, req.commit, req.environment), ('v2.1.0', CONTROL, 'release'))
        with self.assertRaises(ValueError):
            dispatch.resolve(context(ref))

    def test_arbitrary_protected_version_pins_and_live_tag_mismatch(self):
        for tag, commit in [('v2.0.0', '1' * 40), ('v2.0.1-hotfix.3', '2' * 40)]:
            req = dispatch.resolve(context(INPUT_TAG=tag, INPUT_SOURCE_COMMIT=commit))
            self.assertEqual((req.tag, req.commit), (tag, commit))
            with patch.object(release, 'api', return_value={'object': {'type': 'commit', 'sha': SOURCE}}), \
                    patch.object(release, 'assert_new') as new, self.assertRaisesRegex(ValueError, 'remote tag'):
                dispatch.check_source(req)
            new.assert_not_called()

    def test_branch_requires_full_pin_and_direct_tag_rejects_conflict(self):
        for pin in ('', SOURCE[:8], 'X' * 40, SOURCE + '\n'):
            with self.subTest(pin=pin), self.assertRaises(ValueError):
                dispatch.resolve(context(INPUT_SOURCE_COMMIT=pin))
        with self.assertRaises(ValueError):
            dispatch.resolve(context('refs/tags/' + TAG, INPUT_SOURCE_COMMIT=SOURCE))

    def test_live_tag_and_existing_draft_gate_before_registry(self):
        req = dispatch.resolve(context())
        with patch.object(release, 'check_tag') as check, patch.object(release, 'assert_new') as new:
            dispatch.check_source(req)
            check.assert_called_once_with(TAG, SOURCE)
            new.assert_called_once_with(TAG)
            new.side_effect = ValueError('draft exists')
            with self.assertRaises(ValueError):
                dispatch.check_source(req)

    def test_all_tags_covered_and_hidden_bypass_requires_signed_evidence(self):
        p = valid_policy()
        rule = p[1][0]
        rule['conditions']['ref_name']['include'] = ['~ALL']
        release.check_policy(*p)
        rule.pop('bypass_actors')
        with self.assertRaises(ValueError):
            release.check_policy(*p)
        with patch('policy_receipt.verify') as verify:
            req = dispatch.resolve(context('refs/tags/' + TAG, GITHUB_SHA=SOURCE, GITHUB_WORKFLOW_SHA=SOURCE))
            release.check_policy(*p, request=req)
            verify.assert_called_once_with(rule, tag=TAG, commit=SOURCE, workflow_sha=SOURCE,
                                           run_id='123', run_attempt='2')
            verify.side_effect = ValueError('invalid receipt')
            with self.assertRaises(ValueError):
                release.check_policy(*p, request=req)
            rule['bypass_actors'] = [{'actor_type': 'OrganizationAdmin'}]
            with self.assertRaises(ValueError):
                release.check_policy(*p, request=req, preflight=True)

    def test_one_independently_verified_covering_ruleset_suffices(self):
        req = dispatch.resolve(context('refs/tags/' + TAG, GITHUB_SHA=SOURCE, GITHUB_WORKFLOW_SHA=SOURCE))
        policy = valid_policy()
        rule = policy[1][0]
        rule.pop('bypass_actors')
        policy[1][:] = [dict(rule, id=1), dict(rule, id=2)]
        for selected in (1, 2, 3):
            def verify(candidate, **kwargs):
                if candidate['id'] != selected:
                    raise ValueError('wrong ruleset')
            with self.subTest(selected=selected), patch('policy_receipt.verify', side_effect=verify):
                if selected == 3:
                    with self.assertRaises(ValueError):
                        release.check_policy(*policy, request=req)
                else:
                    release.check_policy(*policy, request=req)

    def test_branch_environment_matches_exact_ref(self):
        p = valid_policy()
        req = dispatch.resolve(context())
        p[2]['name'] = 'release-backfill'
        p[3][:] = [dict(type='branch', name='main')]
        release.check_policy(*p, request=req)
        for kind, name in [('tag', 'main'), ('branch', '*'), ('branch', 'other')]:
            p[3][:] = [dict(type=kind, name=name)]
            with self.assertRaises(ValueError):
                release.check_policy(*p, request=req)


class ProofTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        for name in release.ASSETS:
            (self.dir / name).write_bytes(b'content')
        self.req = dispatch.resolve(context())
        self.build = dict(commit=SOURCE, tag=TAG, runner='github-hosted', attempt='2', run_id='123')
        self.manifest = release.make_manifest(self.dir, TAG, SOURCE, IMAGE_DIGEST, '123', '2',
                                              request=self.req, build=self.build)
        # Captured from gh v2.74.2 verifying cli/cli's signed test/data/
        # github_provenance_demo-0.0.12-py3-none-any.whl. Keep the verified
        # statement shape and substitute only the sample invocation.
        example = Path(__file__).parent / 'fixtures/gh-2.74.2-verified-run.json'
        self.proof = example.read_text().replace(
            'actions/attest-demo/actions/runs/8788389601/attempts/1',
            'Galxe/gravity-sdk/actions/runs/123/attempts/2')

    def test_consumer_checks_live_tag_before_trusting_assets(self):
        args = ['release.py', 'verify-proofs', '--directory', str(self.dir), '--tag', TAG,
                '--commit', SOURCE, '--workflow-commit', CONTROL]
        with patch('sys.argv', args), patch.object(release, 'check_tag', side_effect=ValueError('tag moved')) as check, \
                patch.object(release, 'verify_assets') as verify, self.assertRaisesRegex(ValueError, 'tag moved'):
            release.main()
        check.assert_called_once_with(TAG, SOURCE)
        verify.assert_not_called()

    def test_actual_build_identity_must_match_before_signing(self):
        for bad in [dict(commit=CONTROL), dict(tag='v1.0.2'), dict(runner='self-hosted'),
                    dict(attempt='1'), dict(run_id='456')]:
            inputs = dict(commit=SOURCE, tag=TAG, runner='github-hosted', attempt='2', run_id='123')
            inputs.update(bad)
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                release.check_build(inputs, TAG, SOURCE, '123', '2')

    def test_signer_and_product_are_pinned_separately(self):
        with patch.object(release, 'gh', return_value=self.proof) as gh:
            release.verify_assets(self.dir, TAG, SOURCE, workflow_sha=CONTROL)
        self.assertEqual(gh.call_count, 4)
        for call in gh.call_args_list:
            args = call.args
            for flag, value in [('--signer-digest', CONTROL), ('--source-ref', REF),
                                ('--source-digest', CONTROL),
                                ('--cert-identity', 'https://github.com/'+release.WORKFLOW+'@'+REF)]:
                self.assertEqual(args[args.index(flag)+1], value)
            self.assertIn('--deny-self-hosted-runners', args)

    def test_no_implicit_trust_or_mixed_runs(self):
        with patch.object(release, 'gh', return_value=self.proof.replace('attempts/2', 'attempts/3')):
            for kwargs in [{}, dict(workflow_sha=SOURCE), dict(workflow_sha=CONTROL)]:
                with self.assertRaises(ValueError):
                    release.verify_assets(self.dir, TAG, SOURCE, **kwargs)

    def test_end_to_end_backfill_reads_back_fresh_draft_and_refuses_repeat(self):
        remote = GitHubFixture(TAG)
        remote.ref = SOURCE

        def gh(*args):
            if args[:2] == ('attestation', 'verify'):
                return self.proof
            if args[0:2] == ('api', release.REPO_API + '/releases'):
                self.assertIn('target_commitish=' + SOURCE, args)
                self.assertIn('draft=true', args)
                self.assertFalse(remote.exists)
                remote.exists = True
                return json.dumps(dict(remote.draft(), target_commitish=SOURCE))
            if args[0:2] == ('api', release.REPO_API + '/releases/42'):
                return json.dumps(dict(json.loads(remote(*args)), target_commitish=SOURCE))
            return remote(*args)

        with patch.dict(os.environ, GH_TOKEN='publisher', RELEASE_POLICY_TOKEN='reader'), \
                patch.object(release, 'audit_policy') as audit, patch.object(release, 'gh', side_effect=gh), \
                patch.object(release, 'download', side_effect=remote.download):
            release.stage(self.dir, TAG, SOURCE, request=self.req)
            audit.assert_called_once_with(request=self.req)
            self.assertEqual(set(remote.reads), set(release.ASSETS))
            self.assertFalse(remote.published)
            with self.assertRaisesRegex(ValueError, 'already exists'):
                release.stage(self.dir, TAG, SOURCE, request=self.req)

    def test_reject_manifest_substitution(self):
        for key, value in [('tag', 'v2.0.0'), ('source_commit', CONTROL), ('workflow_commit', SOURCE),
                           ('workflow_ref', 'refs/tags/' + TAG), ('schema_version', 1),
                           ('build', {}), ('build', dict(self.build, runner='self-hosted')),
                           ('build', dict(self.build, commit=CONTROL)), ('build', dict(self.build, tag='v1.0.1'))]:
            (self.dir / 'release-manifest.json').write_text(json.dumps(dict(self.manifest, **{key: value})))
            with self.subTest(key=key), patch.object(release, 'gh', return_value=self.proof), self.assertRaises(ValueError):
                release.verify_assets(self.dir, TAG, SOURCE, workflow_sha=CONTROL)


class WorkflowTests(unittest.TestCase):
    def test_record_real_lightweight_and_annotated_checkouts(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        script = workflow.split('id: checkout\n', 1)[1].split('run: |\n', 1)[1].split('      - name:', 1)[0]
        with tempfile.TemporaryDirectory() as folder:
            repo = Path(folder) / 'product'
            repo.mkdir()
            env = dict(PATH=os.environ['PATH'], HOME=folder, RUNNER_KIND='github-hosted',
                       GITHUB_RUN_ID='321', GITHUB_RUN_ATTEMPT='1',
                       GITHUB_OUTPUT=folder + '/output', GITHUB_STEP_SUMMARY=folder + '/summary')

            def git(*args):
                return subprocess.check_output(['git', '-c', 'user.name=Test', '-c',
                                               'user.email=test@example.org', *args],
                                               env=env, cwd=repo, text=True).strip()

            git('init', '-q')
            git('commit', '-q', '--allow-empty', '-m', 'reviewed')
            commit = git('rev-parse', 'HEAD')
            git('tag', 'v2.0.0')
            git('tag', '-a', 'v3.4.5-rc.2', '-m', 'annotated')
            for tag in ('v2.0.0', 'v3.4.5-rc.2'):
                env.update(SOURCE=commit, TAG=tag)
                subprocess.run(['bash', '-c', script], cwd=repo, env=env, check=True)
                line = Path(env['GITHUB_OUTPUT']).read_text().splitlines()[-1]
                release.check_build(json.loads(line.removeprefix('record=')), tag, commit, '321', '1')
            git('commit', '-q', '--allow-empty', '-m', 'unrelated')
            self.assertNotEqual(subprocess.run(['bash', '-c', script], cwd=repo,
                                               env=env, capture_output=True).returncode, 0)

    def test_build_evidence_comes_from_checkout_and_is_checked_before_push(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        build, stage = workflow.split('  build:\n', 1)[1].split('  stage:\n', 1)
        self.assertEqual(workflow.count('INPUT_SOURCE_COMMIT: ${{ inputs.source_commit }}'), 2)
        self.assertIn('build-record: ${{ steps.checkout.outputs.record }}', build)
        self.assertIn("git describe --tags --exact-match", build)
        self.assertIn("BUILD_RECORD: ${{ needs.build.outputs.build-record }}", stage)
        self.assertLess(stage.index('dispatch.py check'), stage.index('docker push'))

    def test_staging_requires_exactly_one_build_artifact(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        before = workflow.split('  stage:\n', 1)[1].split('      - uses: actions/download-artifact@', 1)[0]
        self.assertIn('ARTIFACT_ID: ${{ needs.build.outputs.artifact-id }}', before)
        script = before.split('run: |\n')[-1]
        for value in ('', '0', '1,2', '123\n', '123'):
            result = subprocess.run(['bash', '-c', script], env=dict(ARTIFACT_ID=value))
            self.assertEqual(result.returncode == 0, value == '123')

    def test_policy_checks_branch_pin_before_running_checkout_code(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        guard = workflow.split('  policy:\n', 1)[1].split('uses: actions/checkout', 1)[0]
        self.assertIn('test "$REF_PROTECTED" = true', guard)
        self.assertIn('test "$GITHUB_SHA" = "$APPROVED_WORKFLOW_SHA"', guard)

    def test_legacy_tag_push_and_branch_dispatch_share_one_queue(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        self.assertIn('group: release-refs/tags/${{ inputs.tag || github.ref_name }}', workflow)

    def test_release_control_checkout_is_separate_from_build(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        build, stage = workflow.split('  build:\n', 1)[1].split('  stage:\n', 1)
        self.assertIn('ref: refs/tags/${{ needs.policy.outputs.tag }}', build)
        self.assertIn('working-directory: product', build)
        self.assertIn('git rev-parse HEAD', build)
        self.assertIn('cargo build --locked', build)
        self.assertIn('../control/scripts/release/release.py check-abi', build)
        self.assertNotIn('secrets.', build)
        self.assertNotIn('write', build)
        self.assertIn('environment: ${{ needs.policy.outputs.environment }}', stage)
        self.assertNotIn('working-directory: product', stage)
        # Exercise the real staging guard with no build-only variables in its environment.
        guard = stage.split('test "$RUNNER_KIND" = github-hosted', 1)[1].split('mkdir -p', 1)[0]
        head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
        env = dict(PATH=os.environ['PATH'], GITHUB_SHA=head, CHECKED_ATTEMPT='2', GITHUB_RUN_ATTEMPT='2')
        subprocess.run(['bash', '-eu', '-c', guard], env=env, check=True)
        env['CHECKED_ATTEMPT'] = '1'
        self.assertNotEqual(subprocess.run(['bash', '-eu', '-c', guard], env=env).returncode, 0)
        self.assertLess(stage.index('dispatch.py audit'), stage.index('docker push'))
        self.assertLess(stage.index('dispatch.py check'), stage.index('docker push'))
        self.assertLess(stage.index('dispatch.py manifest'), stage.index('Attest production binaries'))
        self.assertIn('dispatch.py stage', stage)
