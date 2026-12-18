#!/bin/bash
# One runner slot: forever, register a one-job (just-in-time) GitHub runner and run
# it inside a fresh VM copied from the base image, which holds the OS, the tools and the runner
# but no build cache. When the runner takes a job, the job's build cache (its own volume, one per
# workflow job: a "key") is copied and attached to the VM. After a successful job on trusted code
# that copy becomes the key's new cache; otherwise it is deleted with the VM.
#
# Run as root by gh-runner@<slot>.service; the slot name is the runner name.
#
# Who is trusted with what:
#   - the VM tells the host only which run to look at (a hint). What the job is, and how it
#     ended, comes from GitHub's API, where the runner name can't be forged: this host registered it.
#   - every job may read a cache; only a successful job of a trusted event (the merge queue, or a
#     push, schedule or manual run on one of CACHE_BRANCHES) of a repository in CACHE_REPOS writes one.
#     A pull request's job never does.
#
# Hosts share caches through the NAS (cache.env, CACHE_SHARE_*): after a cache is updated its
# contents go there as one archive, packed inside the VM; a host whose own copy of a key is
# missing or much older unpacks the NAS's into a new volume, again inside the VM. The host only
# moves the archive: it never mounts a volume or reads an archive itself.
set -uo pipefail
SLOT="${1:?slot name}"
. /etc/gh-runners/config.env            # GH_SCOPE, GOLDEN, LABELS, RUNNER_GROUP_ID, JOB_MAX, VM_CPU, VM_MEMORY
. /etc/gh-runners/cache.env             # CACHE_POOL, CACHE_SEED, CACHE_SIZE, CACHE_REPOS, CACHE_BRANCHES, CACHE_SHARE_*
[ -f "/etc/gh-runners/$SLOT.env" ] && . "/etc/gh-runners/$SLOT.env"   # per slot: EXTRA_LABELS, GPU_PCI, GOLDEN
VM="job-$SLOT"
JOBVOL="job-$SLOT-cache"                # this job's copy of a cache volume
POOL="$CACHE_POOL"
API=https://api.github.com
STATE_DIR=/run/gh-runners
STATE="$STATE_DIR/$SLOT.job"            # what cache_attach learnt about the job, for promote
RUNNING="$STATE_DIR/$SLOT.running"      # there while the runner runs
CACHE_WAIT=900                          # how long the job's hook waits for its cache (s)
mkdir -p "$STATE_DIR"

api() {  # api METHOD PATH [JSON]
  curl -fsS --max-time 30 -X "$1" -H "Authorization: Bearer $(cat /etc/gh-runners/token)" \
    -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" \
    ${3:+-d "$3"} "$API/$2"
}
log() { echo "[$SLOT] $*"; }
vol_exists() { incus storage volume show "$POOL" "$1" >/dev/null 2>&1; }
destroy() {
  incus delete -f "$VM" >/dev/null 2>&1 || true
  incus storage volume delete "$POOL" "$JOBVOL" >/dev/null 2>&1 || true
  rm -f "$STATE" "$RUNNING"
}
trap 'destroy; exit 0' TERM INT

# --- Sharing caches between hosts ------------------------------------------------------------
SHARE_DIR="${CACHE_SHARE_DIR:-/var/cache/gh-runners}"   # per key: the archive the NAS has, and its head
sharing() { [ -n "${CACHE_SHARE_READ:-}" ]; }
epoch() { date -u -d "$1" +%s 2>/dev/null || echo 0; }
field() { sed -n "s/^$1=//p" | head -1; }
# The NAS's head for a key (created=, sha=, run=, host=, file=), nothing when it has none.
share_head() {
  local d out
  d=$(mktemp -d) || return 1
  rsync -a --timeout=60 --password-file="$CACHE_SHARE_READ_SECRET" "$CACHE_SHARE_READ/$1/head" "$d/head" >/dev/null 2>&1 \
    && out=$(head -c 1000 "$d/head")
  rm -rf "$d"
  [[ "$(field created <<<"${out:-}")" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ \
     && "$(field file <<<"$out")" =~ ^[0-9A-Za-z._-]+\.tar\.zst$ ]] && printf '%s\n' "$out"
}
# Downloads a key's archive (unless it is here already) and drops the ones it replaces.
share_fetch() {  # key file
  local dir="$SHARE_DIR/$1"
  mkdir -p "$dir"
  (
    flock 8
    [ -s "$dir/$2" ] || {
      rsync -a --partial --timeout=120 --password-file="$CACHE_SHARE_READ_SECRET" "$CACHE_SHARE_READ/$1/$2" "$dir/$2.part" \
        && mv "$dir/$2.part" "$dir/$2"
    } || exit 1
    find "$dir" -maxdepth 1 -type f ! -name "$2" ! -name '.*' -delete
  ) 8>"/run/lock/gh-share-$1.lock"
}
# Sends a key's new archive to the NAS (in the background, after a promote): the archive, then
# the head that names it, then the archives it replaces go. The newest run wins there too.
share_publish() {  # key archive created sha run
  local key=$1 arch=$2 dir="$SHARE_DIR/$1" theirs
  # (No permissions or folder times: the NAS's share refuses to set them on a folder it has just made.)
  local w=(rsync -rt --omit-dir-times --timeout=120 --password-file="$CACHE_SHARE_WRITE_SECRET")
  (
    flock 8
    theirs=$(share_head "$key" | field created)
    if [ -n "$theirs" ] && [[ "$theirs" > "$3" ]]; then
      log "cache: $key not shared (the NAS has a newer run's, $theirs)"; rm -f "$arch.new"; exit 0
    fi
    find "$dir" -maxdepth 1 -type f ! -name '*.new' ! -name '.*' -delete
    find "$dir" -maxdepth 1 -type f -name '*.new' ! -name "${arch##*/}.new" -mmin +120 -delete
    mv "$arch.new" "$arch"
    printf 'created=%s\nsha=%s\nrun=%s\nhost=%s\nfile=%s\n' "$3" "$4" "$5" "$SLOT" "${arch##*/}" > "$dir/.head.new"
    if "${w[@]}" "$arch" "$CACHE_SHARE_WRITE/$key/" && mv "$dir/.head.new" "$dir/head" \
       && "${w[@]}" --delete-after --exclude='.*' "$dir/" "$CACHE_SHARE_WRITE/$key/"; then
      touch "$dir/.published"
      log "cache: $key shared with the other hosts ($(du -h "$arch" | cut -f1), ${4:0:9})"
    else
      log "cache: $key could not be shared (the NAS did not take it)"
    fi
  ) 8>"/run/lock/gh-share-$key.lock"
}

slug() { printf %s "$1" | tr 'A-Z' 'a-z' | sed -E 's/[^a-z0-9]+/-/g; s/^-+//; s/-+$//' | cut -c1-60 | sed -E 's/-+$//'; }
vm_no_cache() { log "cache: $1"; incus exec "$VM" -- /opt/ci-cache/mount.sh --none "no cache: $1" 2>/dev/null || true; }

# Called once the runner reports a job: find out from GitHub which job it is, copy that job's
# cache volume and attach it. The hook inside the VM holds the job's first step until then.
cache_attach() {
  local req="" repo run attempt job="" runinfo wf jobname jobid key src note i
  local pull="" theirs="" ours until
  # "Running job" comes before GitHub's "Set up job" step, which downloads the job's actions and can
  # take minutes; the hook asks only after it, and then waits CACHE_WAIT. Wait as long as it would.
  until=$(( $(date +%s) + CACHE_WAIT ))
  while [ -e "$RUNNING" ] && [ "$(date +%s)" -lt "$until" ]; do
    req=$(incus exec "$VM" -- head -c 500 /home/runner/.ci-cache-request 2>/dev/null) && [ -n "$req" ] && break
    req=""; sleep 1
  done
  if [ -z "$req" ]; then
    if [ -e "$RUNNING" ]; then log "cache: the job's hook sent no request in ${CACHE_WAIT}s"
    else log "cache: the job ended before its hook asked for a cache"; fi
    return
  fi
  repo=$(sed -n 's/^repo=//p' <<<"$req" | head -1)
  run=$(sed -n 's/^run=//p' <<<"$req" | head -1)
  attempt=$(sed -n 's/^attempt=//p' <<<"$req" | head -1)
  [[ "$repo" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ && "$run" =~ ^[0-9]+$ && "$attempt" =~ ^[0-9]+$ ]] \
    || { vm_no_cache "unreadable request"; return; }
  case " $CACHE_REPOS " in *" $repo "*) ;; *) vm_no_cache "$repo has no caches on this runner"; return ;; esac

  for i in 1 2 3 4 5 6; do
    job=$(api GET "repos/$repo/actions/runs/$run/attempts/$attempt/jobs?per_page=100" \
          | jq -c --arg n "$SLOT" '[.jobs[] | select(.runner_name == $n and .status == "in_progress")][0] // empty') \
      && [ -n "$job" ] && break
    sleep 2
  done
  [ -n "$job" ] || { vm_no_cache "GitHub shows no job of run $run on this runner"; return; }
  runinfo=$(api GET "repos/$repo/actions/runs/$run") || { vm_no_cache "GitHub API unreachable"; return; }
  wf=$(jq -r '.path // ""' <<<"$runinfo"); wf=${wf%%@*}; wf=${wf##*/}; wf=${wf%.*}
  jobname=$(jq -r .name <<<"$job"); jobid=$(jq -r .id <<<"$job")
  key=$(slug "${repo#*/}-$wf-$jobname")
  [ -n "$key" ] || { vm_no_cache "no key for this job"; return; }

  # Another host's cache, where this one has none of its own or a much older one.
  if sharing && theirs=$(share_head "$key"); then
    ours=$(incus storage volume get "$POOL" "cache-$key" user.run_created 2>/dev/null)
    if [ -z "$ours" ] || [ $(( $(epoch "$(field created <<<"$theirs")") - $(epoch "$ours") )) -gt "${CACHE_SHARE_OLDER:-3600}" ]; then
      if share_fetch "$key" "$(field file <<<"$theirs")"; then
        pull="$SHARE_DIR/$key/$(field file <<<"$theirs")"
      else
        log "cache: $key: the NAS's copy did not download; using this host's"
      fi
    fi
  fi

  # Copy under the key's lock, so a promote of the same key can't swap the volume mid-copy.
  # A key seen for the first time starts as a copy of the seed volume (or empty without one).
  note=$(
    exec 9>"/run/lock/gh-cache-$key.lock"; flock 9
    if [ -n "$pull" ]; then src=""
    elif vol_exists "cache-$key"; then src="cache-$key"
    elif [ -n "${CACHE_SEED:-}" ] && vol_exists "$CACHE_SEED"; then src="$CACHE_SEED"
    else src=""; fi
    if [ -n "$src" ]; then
      incus storage volume copy "$POOL/$src" "$POOL/$JOBVOL" --volume-only >/dev/null || exit 1
      echo "from $src ($(incus storage volume get "$POOL" "$src" user.sha 2>/dev/null | cut -c1-9))"
    else
      incus storage volume create "$POOL" "$JOBVOL" --type=block size="$CACHE_SIZE" </dev/null >/dev/null || exit 1
      if [ -n "$pull" ]; then
        echo "from $(field host <<<"$theirs") through the NAS ($(field sha <<<"$theirs" | cut -c1-9))"
      else
        echo "new, empty"
      fi
    fi
  ) || { vm_no_cache "could not copy the cache volume"; return; }
  incus config device add "$VM" cache disk pool="$POOL" source="$JOBVOL" >/dev/null \
    || { vm_no_cache "could not attach the cache volume"; return; }
  if [ -n "$pull" ]; then
    # Unpacked in the VM, then kept as this host's own copy of the key before the job changes it.
    if incus exec "$VM" -- /opt/ci-cache/mount.sh --unpack --hold "${repo#*/}" "$SLOT" x < "$pull"; then
      incus exec "$VM" -- sh -c 'sync; fsfreeze -f /mnt/ci-cache' \
        && {
          (
            flock 9
            head="cache-$key"
            if vol_exists "$head"; then
              incus storage volume delete "$POOL" "$head-prev" >/dev/null 2>&1 || true
              incus storage volume rename "$POOL" "$head" "$head-prev" >/dev/null || exit 1
            fi
            incus storage volume copy "$POOL/$JOBVOL" "$POOL/$head" --volume-only >/dev/null || exit 1
            incus storage volume set "$POOL" "$head" user.run_created="$(field created <<<"$theirs")" \
              user.sha="$(field sha <<<"$theirs")" user.run="$(field run <<<"$theirs")" \
              user.runner="$(field host <<<"$theirs")" user.event=shared user.promoted="$(date -u +%FT%TZ)" >/dev/null
          ) 9>"/run/lock/gh-cache-$key.lock" || log "cache: $key: could not keep the NAS's copy on this host"
          incus exec "$VM" -- fsfreeze -u /mnt/ci-cache
        }
      incus exec "$VM" -- /opt/ci-cache/mount.sh --ready "cache $key, $note"
      printf 'repo=%s\nrun=%s\njobid=%s\nkey=%s\n' "$repo" "$run" "$jobid" "$key" > "$STATE"
      log "cache: $key attached, $note ($jobname)"
    else
      log "cache: $key: the NAS's copy did not unpack in the VM"
      incus exec "$VM" -- /opt/ci-cache/mount.sh --none "no cache: the shared copy did not unpack" 2>/dev/null || true
    fi
  elif incus exec "$VM" -- /opt/ci-cache/mount.sh "${repo#*/}" "$SLOT" "cache $key, $note"; then
    printf 'repo=%s\nrun=%s\njobid=%s\nkey=%s\n' "$repo" "$run" "$jobid" "$key" > "$STATE"
    log "cache: $key attached, $note ($jobname)"
  else
    log "cache: $key did not mount in the VM"
    incus exec "$VM" -- /opt/ci-cache/mount.sh --none "no cache: mount failed" 2>/dev/null || true
  fi
}

# After the runner has exited: if GitHub says the job succeeded on trusted code, shut the VM down
# cleanly and make its cache volume the key's new one. Returns 0 when it promoted.
promote() {
  local repo run jobid key job="" runinfo event branch created sha i head headcreated arch="" last
  [ -f "$STATE" ] || return 1
  repo=$(sed -n 's/^repo=//p' "$STATE"); run=$(sed -n 's/^run=//p' "$STATE")
  jobid=$(sed -n 's/^jobid=//p' "$STATE"); key=$(sed -n 's/^key=//p' "$STATE")
  # The job's result can lag the runner's exit by a few seconds.
  for i in $(seq 15); do
    job=$(api GET "repos/$repo/actions/jobs/$jobid") && [ "$(jq -r .status <<<"$job")" = completed ] && break
    job=""; sleep 3
  done
  [ -n "$job" ] || { log "cache: $key kept as it was (GitHub never showed the job as finished)"; return 1; }
  [ "$(jq -r .runner_name <<<"$job")" = "$SLOT" ] && [ "$(jq -r .run_id <<<"$job")" = "$run" ] \
    || { log "cache: $key kept as it was (the job is not this runner's)"; return 1; }
  [ "$(jq -r .conclusion <<<"$job")" = success ] \
    || { log "cache: $key kept as it was (job ended $(jq -r .conclusion <<<"$job"))"; return 1; }
  runinfo=$(api GET "repos/$repo/actions/runs/$run") || return 1
  event=$(jq -r .event <<<"$runinfo"); branch=$(jq -r .head_branch <<<"$runinfo")
  created=$(jq -r .created_at <<<"$runinfo"); sha=$(jq -r .head_sha <<<"$runinfo")
  [ "$(jq -r '.head_repository.full_name' <<<"$runinfo")" = "$repo" ] || { log "cache: $key kept as it was (run from a fork)"; return 1; }
  local b trusted=
  for b in $CACHE_BRANCHES; do
    case "$event:$branch" in
      merge_group:gh-readonly-queue/"$b"/*) trusted=1 ;;
      push:"$b" | schedule:"$b" | workflow_dispatch:"$b") trusted=1 ;;
    esac
  done
  [ -n "$trusted" ] || { log "cache: $key kept as it was ($event on $branch does not write caches)"; return 1; }

  # For the other hosts: the volume's contents as an archive, packed by the VM while it is still
  # up (at most every CACHE_SHARE_EVERY seconds a key).
  if sharing && [ -n "${CACHE_SHARE_WRITE:-}" ]; then
    last=$(stat -c %Y "$SHARE_DIR/$key/.published" 2>/dev/null || echo 0)
    if [ $(( $(date +%s) - last )) -ge "${CACHE_SHARE_EVERY:-0}" ]; then
      mkdir -p "$SHARE_DIR/$key"
      arch="$SHARE_DIR/$key/$(tr -d ':-' <<<"$created")-${sha:0:9}.tar.zst"
      # shellcheck disable=SC2086
      timeout 1800 incus exec "$VM" -- /opt/ci-cache/mount.sh --pack ${CACHE_SHARE_EXCLUDE:-} > "$arch.new" \
        || { log "cache: $key: could not pack it for the other hosts"; rm -f "$arch.new"; arch=""; }
    fi
  fi

  # A clean shutdown, so the volume's filesystem is consistent. The VM is ephemeral: stopping
  # deletes it, and the volume stays.
  incus stop "$VM" --timeout 120 >/dev/null 2>&1 || { log "cache: $key kept as it was (the VM did not shut down cleanly)"; rm -f "$arch.new"; return 1; }
  for i in $(seq 20); do incus info "$VM" >/dev/null 2>&1 || break; sleep 1; done

  (
    flock 9
    head="cache-$key"
    if vol_exists "$head"; then
      # The newest run wins, whichever finishes last: a slow old job doesn't replace a newer cache.
      headcreated=$(incus storage volume get "$POOL" "$head" user.run_created 2>/dev/null)
      if [ -n "$headcreated" ] && [[ "$headcreated" > "$created" ]]; then
        log "cache: $key kept as it was (it is from a newer run, $headcreated)"; exit 1
      fi
      incus storage volume delete "$POOL" "$head-prev" >/dev/null 2>&1 || true
      incus storage volume rename "$POOL" "$head" "$head-prev" >/dev/null || exit 1
    fi
    incus storage volume rename "$POOL" "$JOBVOL" "$head" >/dev/null || exit 1
    incus storage volume set "$POOL" "$head" user.run_created="$created" user.sha="$sha" \
      user.run="$run" user.event="$event" user.runner="$SLOT" user.promoted="$(date -u +%FT%TZ)" >/dev/null
    log "cache: $key updated from $event run $run (${sha:0:9})"
  ) 9>"/run/lock/gh-cache-$key.lock" || { rm -f "$arch.new"; return 1; }
  [ -z "$arch" ] || share_publish "$key" "$arch" "$created" "$sha" "$run" &
}

while :; do
  destroy
  # `touch /etc/gh-runners/drain` (every slot) or `drain-<slot>` pauses after the current job.
  if [ -e /etc/gh-runners/drain ] || [ -e "/etc/gh-runners/drain-$SLOT" ]; then
    [ -n "${draining:-}" ] || log "draining: no new runner until the drain file is removed"
    draining=1; sleep 15 & wait $!; continue
  fi
  draining=
  # A runner of this name left registered (a VM that died before its job) blocks the name.
  old=$(api GET "$GH_SCOPE/actions/runners?per_page=100" | jq -r --arg n "$SLOT" '.runners[]|select(.name==$n)|.id') \
    || { log "GitHub API unreachable or token rejected; retrying in 60s"; sleep 60 & wait $!; continue; }
  for id in $old; do api DELETE "$GH_SCOPE/actions/runners/$id" >/dev/null || true; done

  labels=$(jq -cn --arg l "$LABELS${EXTRA_LABELS:+,$EXTRA_LABELS}" '$l|split(",")')
  jit=$(api POST "$GH_SCOPE/actions/runners/generate-jitconfig" \
        "$(jq -cn --arg n "$SLOT" --argjson g "$RUNNER_GROUP_ID" --argjson l "$labels" \
           '{name:$n,runner_group_id:$g,labels:$l,work_folder:"_work"}')" | jq -r .encoded_jit_config) \
    && [ -n "$jit" ] && [ "$jit" != null ] \
    || { log "could not register a runner; retrying in 60s"; sleep 60 & wait $!; continue; }

  incus copy "$GOLDEN" "$VM" --ephemeral || { log "VM copy failed; retrying in 60s"; sleep 60 & wait $!; continue; }
  incus config set "$VM" limits.cpu="$VM_CPU" limits.memory="$VM_MEMORY"
  [ -n "${GPU_PCI:-}" ] && incus config device add "$VM" gpu gpu gputype=physical pci="$GPU_PCI" >/dev/null
  incus start "$VM" || { log "VM start failed; retrying in 60s"; sleep 60 & wait $!; continue; }
  for _ in $(seq 90); do incus exec "$VM" -- true 2>/dev/null && break; sleep 2; done
  uid=$(incus exec "$VM" -- id -u runner) && gid=$(incus exec "$VM" -- id -g runner) \
    || { log "VM agent did not come up; retrying in 60s"; sleep 60 & wait $!; continue; }

  # The VM's side of this (hooks, mount.sh) comes from this host, not from the image.
  for f in /opt/gh-runners/vm/*.sh; do
    [ -f "$f" ] && incus file push -q --uid 0 --gid 0 --mode 755 "$f" "$VM/opt/ci-cache/${f##*/}"
  done
  printf %s "$jit" | incus file push -q --uid "$uid" --gid "$gid" --mode 600 - "$VM/home/runner/.jit"
  log "listening for a job"
  # The runner's output goes to the journal; its "Running job" line starts cache_attach.
  : > "$RUNNING"
  (
    timeout "$JOB_MAX" incus exec "$VM" --cwd /home/runner/actions-runner --user "$uid" --group "$gid" \
      --env HOME=/home/runner --env USER=runner --env LANG=C.UTF-8 \
      --env PATH=/home/runner/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
      --env ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/ci-cache/hook.sh --env CI_CACHE_WAIT="$CACHE_WAIT" \
      --env ACTIONS_RUNNER_HOOK_JOB_COMPLETED=/opt/ci-cache/job-completed.sh \
      -- sh -c 'j=$(cat ~/.jit); rm -f ~/.jit; exec ./run.sh --jitconfig "$j"' 2>&1 \
    | { started=
        while IFS= read -r line; do
          printf '%s\n' "$line"
          # (Its own stdin: incus commands read theirs, and this loop's is the runner's output.)
          if [ -z "$started" ] && [[ "$line" == *"Running job:"* ]]; then started=1; cache_attach </dev/null & fi
        done
        rm -f "$RUNNING"   # cache_attach stops waiting for a request
        wait; }
  ) &
  wait $!; log "runner exited"
  # If the VM's kernel killed something for memory, note it here too: the VM is about to go.
  incus exec "$VM" -- sh -c 'journalctl -k --no-pager 2>/dev/null | grep -E "Out of memory: Killed process" | tail -4' 2>/dev/null \
    | while IFS= read -r line; do log "VM kernel: ${line:0:300}"; done
  promote || true
  destroy
  sleep 2
done
