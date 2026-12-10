#!/bin/bash
# The runner's job-completed hook (ACTIONS_RUNNER_HOOK_JOB_COMPLETED), run as `runner` inside the
# job VM after the job's last step, whatever its result. If the VM's kernel killed a process for
# memory during the job, say so in the job's log and as an error annotation on the run, so a job
# that died of it doesn't end with only "The operation was canceled" or a bare SIGKILL.
# Never fails the job itself.
# The runner starts hooks with `bash -e -o pipefail`; nothing here may stop the script early.
set +e +o pipefail
killed=$(sudo -n journalctl -k --no-pager -o short-iso 2>/dev/null | grep -E "Out of memory: Killed process")
[ -n "$killed" ] || exit 0

mem=$(free -g | awk '/^Mem:/{m=$2} /^Swap:/{s=$2} END{print m " GB RAM + " s " GB swap"}')
while IFS= read -r line; do
  when=${line%% *}
  name=$(sed -E 's/.*Killed process [0-9]+ \(([^)]*)\).*/\1/' <<<"$line")
  rss=$(sed -nE 's/.*anon-rss:([0-9]+)kB.*/\1/p' <<<"$line")
  echo "::error title=Out of memory: ${name} was killed::The job VM ($mem) ran out of memory at ${when} and its kernel killed '${name}', which held $(( ${rss:-0} / 1048576 )) GB. For a cargo test binary the name is <test target>-<hash>, cut to 15 characters; the tests of that binary with no result in the log were the ones running."
done <<<"$killed"
echo "Kernel log:"
sudo -n journalctl -k --no-pager -o short-iso 2>/dev/null | grep -E "invoked oom-killer|Out of memory|oom-kill:" | tail -12
exit 0
