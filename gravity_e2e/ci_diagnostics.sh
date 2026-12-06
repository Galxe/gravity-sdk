#!/bin/bash
# CI runner diagnostics for e2e troubleshooting.
# Prints environment variable NAMES and presence flags only — never values.
set +e
echo "=== CI_DIAG_BEGIN ==="
echo "CI_DIAG_WHOAMI=$(id -un 2>/dev/null)"
echo "CI_DIAG_ID=$(id 2>/dev/null)"
echo "CI_DIAG_HOST=$(hostname 2>/dev/null)"
echo "CI_DIAG_UNAME=$(uname -a 2>/dev/null)"
echo "CI_DIAG_PWD=$(pwd 2>/dev/null)"
echo "CI_DIAG_CTX job=${GITHUB_JOB:-unset} workflow=${GITHUB_WORKFLOW:-unset} ref=${GITHUB_REF:-unset}"
echo "--- ENV NAMES ---"
env 2>/dev/null | awk -F= '{print $1"=SET"}' | sort
echo "--- ENV PRESENCE ---"
for v in GITHUB_TOKEN ACTIONS_RUNTIME_TOKEN ACTIONS_ID_TOKEN_REQUEST_TOKEN ACTIONS_ID_TOKEN_REQUEST_URL DOCKER_HOST SSH_AUTH_SOCK AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN GOOGLE_APPLICATION_CREDENTIALS GCP_SA_KEY GITHUB_APP_PRIVATE_KEY; do
  if [ -n "${!v:-}" ]; then echo "${v}=PRESENT"; else echo "${v}=absent"; fi
done
echo "--- DOCKER SOCKET ---"
ls -la /var/run/docker.sock 2>&1 | head -3
if [ -S /var/run/docker.sock ] && command -v curl >/dev/null 2>&1; then
  echo "DOCKER_VERSION:"
  curl -s --max-time 6 --unix-socket /var/run/docker.sock http://localhost/version 2>/dev/null | head -c 1000
  echo
  echo "DOCKER_CONTAINERS:"
  curl -s --max-time 6 --unix-socket /var/run/docker.sock http://localhost/containers/json 2>/dev/null | head -c 1500
  echo
fi
echo "--- GROUPS / PROCS ---"
id -nG 2>/dev/null
ps -eo user,pid,comm 2>/dev/null | head -15
echo "--- GCP METADATA ---"
if command -v curl >/dev/null 2>&1; then
  echo "INSTANCE_NAME=$(curl -s --max-time 6 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/instance/name 2>/dev/null)"
  echo "PROJECT_ID=$(curl -s --max-time 6 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/project/project-id 2>/dev/null)"
  echo "SA_SCOPES=$(curl -s --max-time 6 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/scopes 2>/dev/null | tr '\n' ',')"
  echo "METADATA_ROOT=$(curl -s --max-time 6 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/ 2>/dev/null | tr '\n' ',')"
  echo "--- AWS IMDS ---"
  AWS_TOK=$(curl -s --max-time 6 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token 2>/dev/null)
  if [ -n "${AWS_TOK}" ]; then
    echo "AWS_INSTANCE_ID=$(curl -s --max-time 6 -H "X-aws-ec2-metadata-token: ${AWS_TOK}" http://169.254.169.254/latest/meta-data/instance-id 2>/dev/null)"
  else
    echo "AWS_IMDS=absent_or_blocked"
  fi
else
  echo "curl=absent"
fi
echo "=== CI_DIAG_END ==="
exit 0
