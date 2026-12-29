"""Exercise the owner CLI and CI verifier offline with disposable OpenSSH keys."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import policy_receipt

REPO = 'Galxe/gravity-sdk'
WORKFLOW = '.github/workflows/release.yml'
CONTEXT = dict(tag='v3.4.5-rc.2', commit='c' * 40,
               workflow_sha='b' * 40, run_id='234', run_attempt='2')
NAMESPACE = 'gravity-sdk-release-policy-v1'


class ReceiptTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.key = Path(temp.name) / 'owner'
        cls.other = Path(temp.name) / 'other'
        for key in (cls.key, cls.other):
            subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key],
                           check=True, env={'PATH': os.environ['PATH']})
        cls.public = cls.key.with_suffix('.pub').read_text().strip()

    def setUp(self):
        self.rule = {
            'id': 123, 'source': 'Galxe', 'source_type': 'Organization',
            'updated_at': '2026-12-28T01:23:45Z', 'target': 'tag', 'enforcement': 'active',
            'conditions': {'ref_name': {'include': ['~ALL'], 'exclude': []}},
            'rules': [{'type': 'update'}, {'type': 'deletion'}], 'bypass_actors': [],
        }
        self.run_info = dict(id=234, run_attempt=2, event='workflow_dispatch', head_branch='main',
                             path=WORKFLOW, head_sha=CONTEXT['workflow_sha'])
        self.ref = {'type': 'commit', 'sha': CONTEXT['commit']}
        env = patch.dict(os.environ, {'PATH': os.environ['PATH'], 'RELEASE_POLICY_SIGNER': self.public},
                         clear=True)
        env.start()
        self.addCleanup(env.stop)

    def generate(self, direct=False, expected=CONTEXT['commit']):
        responses = {'actions/runs/234': self.run_info, 'rulesets/123': self.rule,
                     'git/ref/tags/' + CONTEXT['tag']: {'object': self.ref},
                     'git/tags/' + 'e' * 40: {'object': {'type': 'commit', 'sha': CONTEXT['commit']}}}

        def gh(command, **kwargs):
            self.assertEqual(command[:-1], ['gh', 'api', '--hostname', 'github.com'])
            return json.dumps(responses[command[-1].removeprefix('repos/' + REPO + '/')])

        output = io.StringIO()
        with patch.object(subprocess, 'check_output', side_effect=gh), redirect_stdout(output):
            policy_receipt.main(['--run-id', '234', '--run-attempt', '2', '--rule-id', '123',
                                 '--tag' if direct else '--backfill', CONTEXT['tag'],
                                 '--source-commit', expected])
        return output.getvalue()

    def sign(self, data, namespace=NAMESPACE):
        signature = subprocess.run(['ssh-keygen', '-Y', 'sign', '-n', namespace, '-f', self.key],
                                   input=data, text=True, capture_output=True, check=True).stdout
        os.environ['RELEASE_POLICY_RECEIPT'] = signature

    def test_owner_statement_verifies_with_hidden_or_visible_empty_bypass(self):
        for include in ('~ALL', 'refs/tags/v*'):
            with self.subTest(include=include):
                self.rule['conditions']['ref_name']['include'] = [include]
                data = self.generate()
                record = json.loads(data)
                self.assertEqual(record['repository'], REPO)
                self.assertEqual(record['ruleset']['bypass_actors'], [])
                self.sign(data)
                self.assertIsNone(policy_receipt.verify(self.rule, **CONTEXT))
                hidden = dict(reversed(list(self.rule.items())))
                del hidden['bypass_actors']
                self.assertIsNone(policy_receipt.verify(hidden, **CONTEXT))
                self.assertNotIn('bypass_actors', hidden)

    def test_preserves_fractional_timestamp_and_accepts_trimmed_secret(self):
        self.rule['updated_at'] = '2026-12-28T01:23:45.012Z'
        self.sign(self.generate())
        os.environ['RELEASE_POLICY_RECEIPT'] = os.environ['RELEASE_POLICY_RECEIPT'].strip()
        del self.rule['bypass_actors']
        policy_receipt.verify(self.rule, **CONTEXT)
        self.rule['updated_at'] = '2026-12-28T01:23:45.013Z'
        with self.assertRaises(ValueError):
            policy_receipt.verify(self.rule, **CONTEXT)

    def test_branch_name_is_independent_and_offset_timestamp_is_preserved(self):
        self.run_info.update(head_branch='reviewed-control')
        self.rule['updated_at'] = '2026-11-03T13:51:20.513+08:00'
        self.sign(self.generate())
        del self.rule['bypass_actors']
        policy_receipt.verify(self.rule, **CONTEXT)

    def test_dispatch_branch_can_share_the_source_tag_name(self):
        self.run_info.update(head_branch=CONTEXT['tag'])
        self.sign(self.generate())
        policy_receipt.verify(self.rule, **CONTEXT)
        with self.assertRaises(ValueError):
            self.generate(direct=True)

    def test_owner_requires_an_independently_checked_commit(self):
        for bad in ('', 'a' * 40, CONTEXT['commit'][:8]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.generate(expected=bad)

    def test_direct_tag_run_must_use_the_tag_commit(self):
        self.run_info.update(head_branch=CONTEXT['tag'], event='push')
        with self.assertRaises(ValueError):
            self.generate(direct=True)
        self.run_info.update(head_sha=CONTEXT['commit'])
        self.sign(self.generate(direct=True))
        policy_receipt.verify(self.rule, **dict(CONTEXT, workflow_sha=CONTEXT['commit']))

    def test_annotated_tag_is_peeled(self):
        self.ref = {'type': 'tag', 'sha': 'e' * 40}
        self.sign(self.generate())
        policy_receipt.verify(self.rule, **CONTEXT)

    def test_owner_needs_visible_empty_bypass_and_complete_policy(self):
        for field in self.rule.copy():
            with self.subTest(missing=field), patch.dict(self.rule), self.assertRaises(ValueError):
                del self.rule[field]
                self.generate()
        for change in (dict(id=124), dict(source='Elsewhere'), dict(source_type='Unknown'),
                       dict(updated_at='yesterday'), dict(bypass_actors=None), dict(bypass_actors=[{}]),
                       dict(target='branch'), dict(enforcement='evaluate'),
                       dict(conditions={'ref_name': {'include': ['refs/tags/v2*'], 'exclude': []}}),
                       dict(conditions={'ref_name': {'include': ['~ALL'], 'exclude': ['refs/tags/v1*']}}),
                       dict(conditions={'ref_name': {'include': '~ALL', 'exclude': []}}),
                       dict(rules=[{'type': 'update'}]), dict(rules=[{'type': 'deletion'}])):
            with self.subTest(change=change), patch.dict(self.rule, change), self.assertRaises(ValueError):
                self.generate()

    def test_owner_checks_actual_run_and_tag(self):
        for change in (dict(id=235), dict(run_attempt=1), dict(event='push'), dict(head_branch=''),
                       dict(path='.github/workflows/test.yml'), dict(head_sha='short')):
            with self.subTest(change=change), patch.dict(self.run_info, change), self.assertRaises(ValueError):
                self.generate()
        self.ref['sha'] = 'a' * 40
        with self.assertRaises(ValueError):
            self.generate()

    def test_live_ruleset_changes_invalidate_the_signature(self):
        self.sign(self.generate())
        del self.rule['bypass_actors']
        for change in (dict(id=124), dict(source_type='Repository', source=REPO),
                       dict(updated_at='2026-12-28T01:23:46Z'), dict(bypass_actors=[{}]),
                       dict(bypass_actors=None), dict(conditions={'ref_name': {
                           'include': ['refs/tags/v*'], 'exclude': []}}),
                       dict(rules=self.rule['rules'] + [{'type': 'creation'}])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                policy_receipt.verify({**self.rule, **change}, **CONTEXT)
        for malformed in (None, {}, dict(self.rule, rules=[None]), dict(self.rule, conditions=[])):
            with self.subTest(malformed=malformed), self.assertRaises(ValueError):
                policy_receipt.verify(malformed, **CONTEXT)

    def test_every_release_identity_field_is_bound(self):
        self.sign(self.generate())
        del self.rule['bypass_actors']
        for field, value in dict(tag='v9.9.9', commit='f' * 40, workflow_sha='d' * 40,
                                 run_id='235', run_attempt='3').items():
            for replacement in (value, '', None):
                with self.subTest(field=field, value=replacement), self.assertRaises(ValueError):
                    policy_receipt.verify(self.rule, **{**CONTEXT, field: replacement})

    def test_invalid_proof_or_signer_fails_closed(self):
        data = self.generate()
        del self.rule['bypass_actors']
        for message, namespace in ((data.replace(REPO, 'Other/repo'), NAMESPACE),
                                   (data, 'git'), (data.replace('[]', '[1]'), NAMESPACE)):
            self.sign(message, namespace)
            with self.assertRaises(ValueError):
                policy_receipt.verify(self.rule, **CONTEXT)
        self.sign(data)
        other = self.other.with_suffix('.pub').read_text().strip()
        for key, invalid in [
            ('RELEASE_POLICY_RECEIPT', ['', 'bad', os.environ['RELEASE_POLICY_RECEIPT'] + 'junk']),
            ('RELEASE_POLICY_SIGNER', ['', other, 'ssh-rsa invalid', self.public + '\n' + other]),
        ]:
            with patch.dict(os.environ), self.assertRaises(ValueError):
                del os.environ[key]
                policy_receipt.verify(self.rule, **CONTEXT)
            for value in invalid:
                with self.subTest(key=key, length=len(value)), patch.dict(os.environ, {key: value}), \
                        self.assertRaises(ValueError):
                    policy_receipt.verify(self.rule, **CONTEXT)
        with patch.dict(os.environ, PATH=''), self.assertRaises(ValueError):
            policy_receipt.verify(self.rule, **CONTEXT)
