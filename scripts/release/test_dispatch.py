"""Offline checks for building a reviewed tag from a separately reviewed workflow."""
import io
import json
import os
import re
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
               INPUT_TAG=TAG, SOURCE=SOURCE if ref == REF else CONTROL,
               GITHUB_RUN_ID='123', GITHUB_RUN_ATTEMPT='2')
    return dict(env, **overrides)


class DispatchTests(unittest.TestCase):
    def test_protected_branch_and_product_are_independent(self):
        request = dispatch.resolve(context())
        self.assertEqual((request.tag, request.commit), (TAG, SOURCE))
        self.assertEqual(request.workflow_sha, CONTROL)
        for ref in ('refs/heads/branch-v1.10', 'refs/heads/Main', REF + '/topic'):
            with self.subTest(ref=ref), self.assertRaises(ValueError):
                dispatch.resolve(context(ref))

    def test_untrusted_context_cannot_select_a_build(self):
        for change in [dict(GITHUB_REPOSITORY='other/repo'), dict(REF_PROTECTED='false'),
                       dict(GITHUB_EVENT_NAME='push'), dict(GITHUB_EVENT_NAME='pull_request'),
                       dict(GITHUB_WORKFLOW_SHA=SOURCE), dict(GITHUB_WORKFLOW_REF='other@'+REF),
                       dict(RUNNER_KIND='self-hosted'), dict(INPUT_TAG='latest'),
                       dict(INPUT_TAG=TAG + '\nsource=evil'), dict(GITHUB_RUN_ID='')]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                dispatch.resolve(context(**change))

    def test_direct_tag_cannot_select_another_tag(self):
        ref = 'refs/tags/v2.1.0'
        for event, tag in [('push', ''), ('workflow_dispatch', 'v2.1.0')]:
            req = dispatch.resolve(context(ref, GITHUB_EVENT_NAME=event, INPUT_TAG=tag))
            self.assertEqual((req.tag, req.commit), ('v2.1.0', CONTROL))
        with self.assertRaises(ValueError):
            dispatch.resolve(context(ref))

    def test_prepare_resolves_existing_tag_and_pins_downstream_operations(self):
        for tag, annotated in [('v2.0.0', False), (TAG, True)]:
            remote = GitHubFixture(tag)
            remote.ref = SOURCE
            remote.annotated = annotated
            with self.subTest(tag=tag), tempfile.TemporaryDirectory() as folder, \
                    patch.object(release, 'gh', side_effect=remote), \
                    patch.dict(os.environ, context(INPUT_TAG=tag, RUNNER_TEMP=folder,
                                                   GITHUB_OUTPUT=folder + '/output'), clear=True):
                del os.environ['SOURCE']
                with patch('sys.argv', ['dispatch.py', 'prepare']):
                    dispatch.main()
                outputs = Path(os.environ['GITHUB_OUTPUT']).read_text()
                self.assertEqual(outputs, f'tag={tag}\ncommit={SOURCE}\n')
                os.environ['SOURCE'] = SOURCE
                os.environ['BUILD_RECORD'] = json.dumps(dict(commit=SOURCE, tag=tag, runner='github-hosted',
                                                             attempt='2', run_id='123'))
                with patch('sys.argv', ['dispatch.py', 'check']):
                    dispatch.main()
                remote.ref = CONTROL
                for operation in ('check', 'manifest'):
                    with patch('sys.argv', ['dispatch.py', operation]), self.assertRaisesRegex(ValueError, 'remote tag'):
                        dispatch.main()
                self.assertFalse(remote.exists)

    def test_prepare_rejects_wrong_tag_before_lookup_and_invalid_api_objects(self):
        with patch.object(release, 'api', side_effect=AssertionError('unsafe lookup')):
            for tag in ('../main', 'v1.2.3?x', TAG + '\ncommit=evil'):
                with self.subTest(tag=tag), self.assertRaises(ValueError):
                    dispatch.resolve(context(INPUT_TAG=tag), prepare=True)
        for kind, value in [('tag', '../main'), ('commit', 'abc'), ('tree', SOURCE)]:
            with self.subTest(kind=kind), patch.object(release, 'api', side_effect=[
                    {'object': dict(type=kind, sha=value)}]), self.assertRaises(ValueError):
                dispatch.resolve(context(), prepare=True)

    def test_direct_prepare_requires_live_tag_to_match_event(self):
        for event in ('push', 'workflow_dispatch'):
            env = context('refs/tags/' + TAG, GITHUB_EVENT_NAME=event)
            with patch.object(release, 'api', return_value={'object': dict(type='commit', sha=SOURCE)}), \
                    self.assertRaises(ValueError):
                dispatch.resolve(env, prepare=True)

    def test_downstream_operations_require_full_prepared_commit_and_direct_tag_agreement(self):
        for pin in ('', SOURCE[:8], 'X' * 40, SOURCE + '\n'):
            with self.subTest(pin=pin), self.assertRaises(ValueError):
                dispatch.resolve(context(SOURCE=pin))
        with self.assertRaises(ValueError):
            dispatch.resolve(context('refs/tags/' + TAG, SOURCE=SOURCE))

    def test_live_tag_and_existing_draft_gate_before_registry(self):
        req = dispatch.resolve(context())
        with patch.object(release, 'check_tag') as check, patch.object(release, 'assert_new') as new:
            dispatch.check_source(req)
            check.assert_called_once_with(TAG, SOURCE)
            new.assert_called_once_with(TAG)
            new.side_effect = ValueError('draft exists')
            with self.assertRaises(ValueError):
                dispatch.check_source(req)

    def test_direct_and_backfill_warn_on_hidden_bypass_and_reject_visible_exceptions(self):
        for ref, commit in (('refs/tags/' + TAG, CONTROL), (REF, SOURCE)):
            with self.subTest(ref=ref):
                req = dispatch.resolve(context(ref, SOURCE=commit))
                policy = valid_policy()
                policy[3].append(dict(type='branch', name='main'))
                rule = policy[1][0]
                rule['conditions']['ref_name']['include'] = ['~ALL']
                release.check_policy(*policy, request=req)
                del rule['bypass_actors']
                with patch('sys.stderr', new_callable=io.StringIO) as log:
                    release.check_policy(*policy, request=req)
                self.assertRegex(log.getvalue(), 'warning.*bypass_actors.*cannot verify')
                for actors in (None, {}, [{'actor_type': 'OrganizationAdmin'}]):
                    rule['bypass_actors'] = actors
                    with self.assertRaises(ValueError):
                        release.check_policy(*policy, request=req)

    def test_shared_environment_requires_main_only_for_branch_dispatch(self):
        direct = dispatch.resolve(context('refs/tags/' + TAG))
        req = dispatch.resolve(context())
        policy = valid_policy()
        release.check_policy(*policy, request=direct)
        with self.assertRaises(ValueError):
            release.check_policy(*policy, request=req)
        policy[3].insert(0, dict(type='branch', name='main'))
        for request in (None, direct, req):
            release.check_policy(*policy, request=request)

    def test_reject_missing_wrong_extra_or_unsafe_deployment_refs(self):
        direct = dispatch.resolve(context('refs/tags/' + TAG, SOURCE=CONTROL))
        tag = dict(type='tag', name='v*')
        branch = dict(type='branch', name='main')
        invalid = [[], [branch], [tag, tag], [tag, branch, branch], [tag, branch, dict(branch, name='other')],
                   [tag, dict(type='tag', name='main')], [dict(type='branch', name='v*'), branch],
                   [tag, {}], [tag, dict(name='main')], [tag, dict(type='branch')], [tag, None]]
        for name in ('', None, 1, 'stable/v1.10', 'Main', 'other', '*', 'ma?n', 'm[ai]n', '{main,dev}', 'refs/heads/main',
                     r'main\*', 'main\n', 'a..b', 'a//b', 'foo.lock', '.hidden', 'main/', 'HEAD'):
            invalid.append([tag, dict(branch, name=name)])
        for request in (None, direct, dispatch.resolve(context())):
            for policies in invalid:
                with self.subTest(request=request, policies=policies), self.assertRaises(ValueError):
                    release.check_policy(*valid_policy()[:3], policies, request=request)


class ProofTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name) / 'release-assets'
        self.dir.mkdir()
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

    def test_workflow_ref_selects_schema_even_when_builder_and_product_shas_match(self):
        for ref, schema in [('refs/tags/' + TAG, 1), (REF, 2)]:
            req = dispatch.resolve(context(ref, SOURCE=CONTROL))
            manifest = release.make_manifest(self.dir, TAG, CONTROL, IMAGE_DIGEST, '123', '2',
                                             request=req, build=dict(self.build, commit=CONTROL))
            self.assertEqual(manifest['schema_version'], schema)
            self.assertEqual('workflow_commit' in manifest, schema == 2)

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

    def test_moved_tag_stops_main_dispatch_before_draft_creation(self):
        remote = GitHubFixture(TAG)
        remote.ref = CONTROL

        def gh(*args):
            if args[:2] == ('attestation', 'verify'):
                return self.proof
            return remote(*args)

        env = context(RUNNER_TEMP=str(self.dir.parent), GH_TOKEN='publisher', RELEASE_POLICY_TOKEN='reader')
        with patch.dict(os.environ, env), patch('sys.argv', ['dispatch.py', 'stage']), \
                patch.object(release, 'audit_policy'), patch.object(release, 'gh', side_effect=gh), \
                self.assertRaisesRegex(ValueError, 'remote tag'):
            dispatch.main()
        self.assertFalse(remote.exists)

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
                           ('workflow_ref', 'refs/tags/' + TAG), ('workflow_ref', 'refs/heads/other'),
                           ('schema_version', 1),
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
        self.assertIn('SOURCE: ${{ steps.source.outputs.commit }}', workflow.split('  build:\n')[0])
        self.assertIn('SOURCE: ${{ needs.policy.outputs.source }}', build)
        self.assertIn('SOURCE: ${{ needs.policy.outputs.source }}', stage.split('    steps:')[0])
        self.assertIn('build-record: ${{ steps.checkout.outputs.record }}', build)
        self.assertIn("git describe --tags --exact-match", build)
        self.assertIn("BUILD_RECORD: ${{ needs.build.outputs.build-record }}", stage)
        self.assertLess(stage.index('dispatch.py check'), stage.index('docker push'))

    def test_oci_attestation_uses_the_isolated_docker_login(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        stage = workflow.split('  stage:\n', 1)[1]
        steps = stage.split('\n      - ')
        proof, = [step for step in steps if 'id: image-proof\n' in step]
        self.assertIn('          push-to-registry: true', proof.splitlines())
        home = '${{ runner.temp }}/release-docker-auth'
        self.assertIn('          HOME: ' + home, proof.splitlines())
        self.assertEqual(re.findall(r'^ +HOME: (.+)$', stage, re.M), [home])
        for marker in ('docker login ghcr.io', 'id: image-proof', 'dispatch.py stage', 'docker logout ghcr.io'):
            step, = [step for step in steps if marker in step]
            with self.subTest(step=marker):
                self.assertIn('          DOCKER_CONFIG: ' + home + '/.docker', step.splitlines())

        cleanup, = [step for step in steps if 'docker logout ghcr.io' in step]
        self.assertIn('        if: always()', cleanup.splitlines())
        with tempfile.TemporaryDirectory() as folder:
            auth = Path(folder) / 'release-docker-auth'
            config = auth / '.docker'
            config.mkdir(parents=True)
            (config / 'config.json').write_text('{}')
            script = cleanup.split('run: |\n', 1)[1]
            result = subprocess.run(['bash', '-e', '-c', 'docker() { return 42; }\n' + script],
                                    env=dict(RUNNER_TEMP=folder, DOCKER_CONFIG=str(config)))
            self.assertEqual(result.returncode, 42)
            self.assertFalse(auth.exists())

    def test_staging_requires_exactly_one_build_artifact(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        before = workflow.split('  stage:\n', 1)[1].split('      - uses: actions/download-artifact@', 1)[0]
        self.assertIn('ARTIFACT_ID: ${{ needs.build.outputs.artifact-id }}', before)
        script = before.split('run: |\n')[-1]
        for value in ('', '0', '1,2', '123\n', '123'):
            result = subprocess.run(['bash', '-c', script], env=dict(ARTIFACT_ID=value))
            self.assertEqual(result.returncode == 0, value == '123')

    def test_dispatch_has_only_one_required_tag_input(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        inputs = workflow.split('  workflow_dispatch:\n    inputs:\n')[1].split('\nconcurrency:')[0]
        self.assertEqual(re.findall(r'^      ([^\s:]+):', inputs, re.M), ['tag'])
        self.assertIn('required: true', inputs)
        self.assertIn('type: string', inputs)

    def test_protected_main_or_tag_guard_runs_before_checkout(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        guard = workflow.split('uses: actions/checkout', 1)[0].split('run: |\n', 1)[1].rsplit('      - ', 1)[0]
        for ref, event, protected, allowed in [
                (REF, 'workflow_dispatch', 'true', True), (REF, 'push', 'true', False),
                (REF, 'workflow_dispatch', 'false', False), ('refs/heads/Main', 'workflow_dispatch', 'true', False),
                ('refs/heads/stable', 'workflow_dispatch', 'true', False),
                ('refs/tags/' + TAG, 'push', 'true', True), ('refs/tags/' + TAG, 'workflow_dispatch', 'true', True),
                ('refs/tags/' + TAG, 'push', 'false', False)]:
            env = context(ref, REF_PROTECTED=protected, GITHUB_EVENT_NAME=event)
            with self.subTest(ref=ref, event=event, protected=protected):
                self.assertEqual(subprocess.run(['bash', '-c', guard], env=env).returncode == 0, allowed)

    def test_legacy_tag_push_and_branch_dispatch_share_one_queue(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        self.assertIn('group: release-refs/tags/${{ inputs.tag || github.ref_name }}', workflow)

    def test_release_control_checkout_is_separate_from_build(self):
        workflow = (Path(__file__).resolve().parents[2] / '.github/workflows/release.yml').read_text()
        before_build, rest = workflow.split('  build:\n', 1)
        build, stage = rest.split('  stage:\n', 1)
        self.assertIn('dispatch.py audit', before_build)
        self.assertIn('ref: refs/tags/${{ needs.policy.outputs.tag }}', build)
        self.assertIn('working-directory: product', build)
        self.assertIn('git rev-parse HEAD', build)
        self.assertIn('cargo build --locked', build)
        self.assertIn('../control/scripts/release/release.py check-abi', build)
        self.assertNotIn('secrets.', build)
        self.assertNotIn('write', build)
        self.assertIn('    environment: release\n', stage)
        self.assertNotIn('outputs.environment', workflow)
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
