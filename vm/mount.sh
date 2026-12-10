#!/bin/bash
# Run as root inside the job VM by the host (through the Incus agent), once the host has attached
# the job's cache volume as the disk device `cache`. Mounts it and puts its folders where the job
# expects them, then tells the waiting hook (hook.sh) to let the job start.
#
#   mount.sh [--unpack] [--hold] <repo name> <runner name> <message for the job log>
#   mount.sh --none <message>          no cache for this job; just release the hook
#   mount.sh --ready <message>         release the hook after --hold
#   mount.sh --pack [<folder>...]      the volume as a zstd tar archive on stdout, without those folders
#
# --unpack fills a new volume from such an archive on stdin (another host's cache, by way of the
# NAS) before anything else is put in it. --hold leaves the hook waiting, so the host can copy the
# volume as it is before the job changes it.
#
# The volume holds everything that makes the next build incremental, kept together so the
# sources' timestamps and the build folder always belong to each other:
#   ci-target/        -> ~/ci-target            (cargo target dirs; the runner's is ci-target/<runner name>)
#   workspace/<repo>/ -> ~/actions-runner/_work/<repo>/<repo>   (the checkout)
#   cargo/            -> ~/.cargo               (registry, git checkouts, installed tools)
#   rustup/           -> ~/.rustup              (toolchains)
set -euo pipefail
READY=/run/ci-cache/ready
mkdir -p /run/ci-cache
M=/mnt/ci-cache
case "${1:-}" in
  --none | --ready) echo "${2:-no cache}" > "$READY"; exit 0 ;;
  --pack)
    shift; ex=()
    for d in "$@"; do [[ "$d" =~ ^[A-Za-z0-9._+-]+$ ]] && ex+=("--exclude=./$d"); done
    mountpoint -q "$M" || { echo "mount.sh: no cache volume is mounted" >&2; exit 1; }
    sync
    tar -C "$M" -cf - --numeric-owner --one-file-system "${ex[@]}" . | zstd -T0 -3 -q
    exit ;;
esac
UNPACK= HOLD=
while :; do
  case "${1:-}" in --unpack) UNPACK=1; shift ;; --hold) HOLD=1; shift ;; *) break ;; esac
done

NAME="$1" RUNNER="$2" MSG="${3:-cache mounted}"
[[ "$NAME" =~ ^[A-Za-z0-9._-]+$ && "$RUNNER" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "no cache: bad arguments" > "$READY"; exit 1; }
DEV=/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_incus_cache
H=/home/runner
fail() { echo "no cache: $*" > "$READY"; echo "mount.sh: $*" >&2; exit 1; }

for _ in $(seq 100); do [ -b "$DEV" ] && break; sleep 0.2; done
[ -b "$DEV" ] || fail "the cache disk did not appear"
# A new, empty volume.
blkid "$DEV" >/dev/null 2>&1 || mkfs.ext4 -q -L ci-cache -m 0 "$DEV"
mkdir -p "$M"
# discard: blocks of deleted files go back to the host's thin pool, so a volume stays as large as
# its contents rather than everything ever written to it.
mount -o noatime,discard "$DEV" "$M" || fail "the cache disk does not mount"

if [ -n "$UNPACK" ]; then
  zstd -dc -q | tar -C "$M" -xpf - --numeric-owner || fail "the shared cache did not unpack"
fi

# What a new volume lacks starts as the base image's own copy.
[ -d "$M/cargo" ]  || cp -a "$H/.cargo"  "$M/cargo"
[ -d "$M/rustup" ] || cp -a "$H/.rustup" "$M/rustup"
for d in "$M/ci-target" "$M/workspace" "$M/workspace/$NAME"; do
  [ -d "$d" ] || install -d -o runner -g runner "$d"
done

# Workflows build in ~/ci-target/$RUNNER_NAME; the folder moves to whichever runner has the volume.
old=$(cat "$M/ci-target/.runner-name" 2>/dev/null || true)
if [[ "$old" =~ ^[A-Za-z0-9._-]+$ ]] && [ "$old" != "$RUNNER" ] && [ -d "$M/ci-target/$old" ] && [ ! -e "$M/ci-target/$RUNNER" ]; then
  mv "$M/ci-target/$old" "$M/ci-target/$RUNNER"
fi
echo "$RUNNER" > "$M/ci-target/.runner-name"

WS="$H/actions-runner/_work/$NAME/$NAME"
[ -d "$WS" ] || runuser -u runner -- mkdir -p "$WS"
mount --bind "$M/ci-target"       "$H/ci-target"
mount --bind "$M/cargo"           "$H/.cargo"
mount --bind "$M/rustup"          "$H/.rustup"
mount --bind "$M/workspace/$NAME" "$WS"

[ -n "$HOLD" ] || echo "$MSG" > "$READY"
