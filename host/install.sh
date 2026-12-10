#!/bin/bash
# Installs the supervisor, the VM-side scripts and the systemd unit on a runner host, and puts
# example configuration in /etc/gh-runners where there is none yet. Run as root from a checkout
# of this repository. Existing configuration is never overwritten.
#   DESTDIR=/some/root ./host/install.sh    installs under another root (for a dry run)
set -euo pipefail
cd "$(dirname "$0")/.."
D="${DESTDIR:-}"
install -d -m 755 "$D/opt/gh-runners" "$D/opt/gh-runners/vm" "$D/etc/systemd/system"
install -d -m 700 "$D/etc/gh-runners" "$D/var/cache/gh-runners"
install -m 755 host/supervisor.sh host/provision-base.sh "$D/opt/gh-runners/"
install -m 755 vm/hook.sh vm/mount.sh vm/job-completed.sh "$D/opt/gh-runners/vm/"
install -m 644 host/gh-runner@.service "$D/etc/systemd/system/gh-runner@.service"
for f in config cache; do
  [ -e "$D/etc/gh-runners/$f.env" ] || install -m 600 "host/$f.env.example" "$D/etc/gh-runners/$f.env"
done
[ -n "$D" ] || systemctl daemon-reload
echo "installed. Next: edit /etc/gh-runners/config.env and cache.env, put the GitHub token in"
echo "/etc/gh-runners/token (mode 600), then: systemctl enable --now gh-runner@<slot>"
