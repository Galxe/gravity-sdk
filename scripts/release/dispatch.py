"""Resolve the product independently of the trusted release workflow checkout."""
import argparse
import json
from dataclasses import dataclass
import os
from pathlib import Path

import release
from release import require


@dataclass(frozen=True)
class Request:
    tag: str
    commit: str
    workflow_ref: str
    workflow_sha: str
    run_id: str
    run_attempt: str

    @property
    def environment(self):
        return 'release-backfill' if self.workflow_ref.startswith('refs/heads/') else 'release'


def resolve(env):
    ref, sha = env['GITHUB_REF'], env['GITHUB_SHA']
    event, tag = env['GITHUB_EVENT_NAME'], env.get('INPUT_TAG', '')
    require(env['GITHUB_REPOSITORY'] == release.REPOSITORY and
            env['GITHUB_WORKFLOW_REF'] == release.WORKFLOW + '@' + ref and
            env['GITHUB_WORKFLOW_SHA'] == sha and release.SHA.fullmatch(sha),
            'unexpected release workflow identity')
    require(env['REF_PROTECTED'] == 'true' and env['RUNNER_KIND'] == 'github-hosted',
            'protected ref and GitHub-hosted runner required')
    expected = env.get('INPUT_SOURCE_COMMIT', '')
    if ref.startswith('refs/heads/'):
        require(event == 'workflow_dispatch' and sha == env.get('APPROVED_WORKFLOW_SHA'),
                'dispatch from an independently pinned workflow commit required')
        require(release.SHA.fullmatch(expected), 'branch dispatch requires a full source_commit pin')
        commit = expected
    else:
        if event == 'push':
            tag = ref.removeprefix('refs/tags/')
        require(event in ('push', 'workflow_dispatch') and ref == 'refs/tags/' + tag,
                'release tag and trigger disagree')
        require(not expected or expected == sha, 'source_commit disagrees with the tag run')
        commit = sha
    release.validate_identity(tag, commit)
    require(all(env[k].isdigit() for k in ('GITHUB_RUN_ID', 'GITHUB_RUN_ATTEMPT')),
            'missing workflow run identity')
    return Request(tag, commit, ref, sha, env['GITHUB_RUN_ID'], env['GITHUB_RUN_ATTEMPT'])


def check_source(request):
    release.check_tag(request.tag, request.commit)
    release.assert_new(request.tag)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('operation', choices=('prepare', 'preflight', 'audit', 'check', 'manifest', 'stage'))
    args = parser.parse_args()
    req = resolve(os.environ)
    directory = Path(os.environ['RUNNER_TEMP']) / 'release-assets'
    if args.operation == 'prepare':
        check_source(req)
        with open(os.environ['GITHUB_OUTPUT'], 'a') as outputs:
            print(f'tag={req.tag}\ncommit={req.commit}\nenvironment={req.environment}', file=outputs)
        print(f'Build {req.tag} at {req.commit} with {req.workflow_ref} at {req.workflow_sha}')
    elif args.operation in ('preflight', 'audit'):
        release.audit_policy(request=req, preflight=args.operation == 'preflight')
    elif args.operation in ('check', 'manifest'):
        build = json.loads(os.environ['BUILD_RECORD'])
        release.check_build(build, req.tag, req.commit, req.run_id, req.run_attempt)
        check_source(req)
        if args.operation == 'manifest':
            release.make_manifest(directory, req.tag, req.commit, os.environ['IMAGE_DIGEST'],
                                  req.run_id, req.run_attempt, request=req, build=build)
    else:
        release.stage(directory, req.tag, req.commit, request=req)


if __name__ == '__main__':
    main()
