#!/bin/bash
# The runner's job-started hook (ACTIONS_RUNNER_HOOK_JOB_STARTED), run as `runner` inside the job
# VM before the job's first step. It tells the host which run this job belongs to and waits for
# the host to attach and mount the job's cache volume (see /opt/gh-runners/supervisor.sh on
# the host). What it writes is only a hint: the host asks GitHub what this runner is running.
# Never fails the job: without a cache the job still runs, only cold.
# The runner starts hooks with `bash -e -o pipefail`; nothing here may stop the script early.
set +e +o pipefail
REQ=/home/runner/.ci-cache-request
READY=/run/ci-cache/ready
WAIT="${CI_CACHE_WAIT:-120}"

umask 077
printf 'repo=%s\nrun=%s\nattempt=%s\n' "${GITHUB_REPOSITORY:-}" "${GITHUB_RUN_ID:-}" "${GITHUB_RUN_ATTEMPT:-1}" > "$REQ.tmp" \
  && mv "$REQ.tmp" "$REQ"

for _ in $(seq $((WAIT * 2))); do
  if [ -f "$READY" ]; then echo "ci-cache: $(cat "$READY")"; exit 0; fi
  sleep 0.5
done
echo "ci-cache: the host did not answer in ${WAIT}s; running without a build cache"
exit 0
