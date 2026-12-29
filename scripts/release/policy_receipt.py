"""Prepare or verify an owner statement about a single release ruleset snapshot."""
import argparse
from datetime import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from release import REPOSITORY, TAG, SHA
WORKFLOW = '.github/workflows/release.yml'
NAMESPACE = 'gravity-sdk-release-policy-v1'
NUMBER = re.compile(r'[1-9][0-9]*')


def _matches(pattern, value):
    return isinstance(value, str) and pattern.fullmatch(value)


def _statement(rule, *, tag, commit, workflow_sha, run_id, run_attempt):
    if not (_matches(TAG, tag) and _matches(SHA, commit) and _matches(SHA, workflow_sha)
            and _matches(NUMBER, run_id) and _matches(NUMBER, run_attempt)):
        raise ValueError('invalid release identity')
    if not isinstance(rule, dict) or rule.get('bypass_actors') != []:
        raise ValueError('owner must see an explicitly empty bypass_actors list')
    source = (rule.get('source_type'), rule.get('source'))
    if not (type(rule.get('id')) is int and rule['id'] > 0
            and source in [('Organization', 'Galxe'), ('Repository', REPOSITORY)]):
        raise ValueError('invalid ruleset identity')
    timestamp = rule.get('updated_at')
    if not isinstance(timestamp, str) or not re.fullmatch(r'\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})', timestamp):
        raise ValueError('missing or invalid ruleset updated_at')
    datetime.fromisoformat(timestamp.replace('Z', '+00:00'))
    conditions = rule.get('conditions')
    refs = conditions.get('ref_name') if isinstance(conditions, dict) else None
    includes = refs.get('include') if isinstance(refs, dict) else None
    if not (rule.get('target') == 'tag' and rule.get('enforcement') == 'active'
            and isinstance(includes, list) and all(isinstance(i, str) for i in includes)
            and ('~ALL' in includes or 'refs/tags/v*' in includes) and refs.get('exclude') == []):
        raise ValueError('active ruleset covering all version tags required')
    rules = rule.get('rules')
    if not (isinstance(rules, list)
            and all(isinstance(r, dict) and isinstance(r.get('type'), str) for r in rules)
            and {'update', 'deletion'} <= {r['type'] for r in rules}):
        raise ValueError('update and deletion rules required')
    fields = ('id', 'source', 'source_type', 'updated_at', 'target', 'enforcement',
              'conditions', 'rules', 'bypass_actors')
    record = dict(repository=REPOSITORY, workflow=WORKFLOW, workflow_sha=workflow_sha,
                  tag=tag, commit=commit, run_id=run_id, run_attempt=run_attempt,
                  ruleset={key: rule[key] for key in fields})
    return json.dumps(record, sort_keys=True, separators=(',', ':'), allow_nan=False) + '\n'


def verify(rule: dict, *, tag: str, commit: str, workflow_sha: str, run_id: str, run_attempt: str) -> None:
    """Authenticate the expected statement using only live fields and trusted run inputs."""
    signer = os.environ.get('RELEASE_POLICY_SIGNER', '')
    key = re.fullmatch(r'(ssh-ed25519 [A-Za-z0-9+/]{68})(?: [^\r\n]+)?\n?', signer)
    receipt = os.environ.get('RELEASE_POLICY_RECEIPT', '')
    if not key or not re.fullmatch(r'-----BEGIN SSH SIGNATURE-----\n(?:[A-Za-z0-9+/=]{1,76}\n)+'
                                   r'-----END SSH SIGNATURE-----\n?', receipt):
        raise ValueError('missing or malformed policy signer or receipt')
    if not isinstance(rule, dict):
        raise ValueError('invalid live ruleset')
    # Reconstruct the claim to authenticate. A visible value always takes precedence.
    try:
        data = _statement({'bypass_actors': [], **rule}, tag=tag, commit=commit,
                          workflow_sha=workflow_sha, run_id=run_id, run_attempt=run_attempt)
        with tempfile.TemporaryDirectory() as tmp:
            allowed, signature = Path(tmp) / 'allowed', Path(tmp) / 'receipt.sig'
            allowed.write_text('owner ' + key[1] + '\n', encoding='ascii')
            signature.write_text(receipt.rstrip('\n') + '\n', encoding='ascii')
            subprocess.run(['ssh-keygen', '-Y', 'verify', '-f', allowed, '-I', 'owner',
                            '-n', NAMESPACE, '-s', signature], input=data.encode('ascii'),
                           check=True, capture_output=True)
    except (TypeError, OSError, subprocess.CalledProcessError) as error:
        raise ValueError('policy receipt verification failed') from error


def _api(path):
    return json.loads(subprocess.check_output(
        ['gh', 'api', '--hostname', 'github.com', f'repos/{REPOSITORY}/{path}'], text=True))


def main(argv=None):
    parser = argparse.ArgumentParser(description='Print the exact statement to review before signing.')
    parser.add_argument('--run-id', required=True)
    parser.add_argument('--run-attempt', required=True)
    parser.add_argument('--rule-id', required=True)
    parser.add_argument('--source-commit', help='independently reviewed product SHA (required for backfill)')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--tag', help='direct tag workflow')
    mode.add_argument('--backfill', help='source tag for a branch workflow')
    args = parser.parse_args(argv)
    tag = args.backfill if args.backfill is not None else args.tag
    if not (all(NUMBER.fullmatch(n) for n in (args.run_id, args.run_attempt, args.rule_id))
            and TAG.fullmatch(tag)):
        raise ValueError('invalid ID, attempt or tag')
    run = _api('actions/runs/' + args.run_id)
    if (str(run['id']) != args.run_id or str(run['run_attempt']) != args.run_attempt
            or run['path'] != WORKFLOW):
        raise ValueError('wrong workflow or run attempt')
    obj = _api('git/ref/tags/' + tag)['object']
    if obj['type'] == 'tag' and _matches(SHA, obj['sha']):
        obj = _api('git/tags/' + obj['sha'])['object']
    commit = obj['sha']
    if obj['type'] != 'commit':
        raise ValueError('tag must resolve to a commit')
    if args.source_commit is not None and args.source_commit != commit:
        raise ValueError('source commit does not match the tag')
    if not run.get('head_branch'):
        raise ValueError('missing workflow ref')
    if args.backfill is not None:
        if run['event'] != 'workflow_dispatch' or args.source_commit is None:
            raise ValueError('unexpected backfill event or source')
    elif (run['head_branch'] != tag or run['head_sha'] != commit
          or run['event'] not in ('push', 'workflow_dispatch')):
        raise ValueError('unexpected tag run')
    rule = _api('rulesets/' + args.rule_id)
    if not isinstance(rule, dict) or str(rule.get('id')) != args.rule_id:
        raise ValueError('unexpected ruleset ID')
    print(_statement(rule, tag=tag, commit=commit, workflow_sha=run['head_sha'],
                     run_id=args.run_id, run_attempt=args.run_attempt), end='')


if __name__ == '__main__':
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f'Cannot prepare policy receipt: {error}') from error
