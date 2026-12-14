#!/bin/bash
# Installs the console's helper on a runner host: ./host/install.sh <user>@<host>
# Puts the script in /opt/gh-runners (root-owned) and lets <user> run it, and only it, as root
# without a password, and caps what each VM takes of the internet line (5 MB/s unless set otherwise
# in the console). Installs HAProxy and conntrack, for the rules on what VMs may reach, which stay
# as they are until you change them. Touches no runner slot. You may be asked for your sudo password.
set -euo pipefail
TO="${1:?usage: install.sh <user>@<host>}"
USER_NAME="${TO%@*}"
[[ "$TO" == *@* && "$USER_NAME" =~ ^[a-z_][a-z0-9_-]*$ ]] || { echo "write it as user@host" >&2; exit 1; }
cd "$(dirname "$0")"
TMP=$(ssh "$TO" mktemp -d)
scp -q console-helper.sh console-net.py gh-console-cap@.service gh-console-proxy.service "$TO:$TMP/"
ssh -t "$TO" "set -e
  # For sites by name, and to cut connections when rules get stricter. HAProxy's own service stays off.
  # needrestart would restart Incus after this, which cuts off running jobs: not now.
  if ! { command -v haproxy && command -v conntrack; } >/dev/null; then
    [ -e /lib/systemd/system/haproxy.service ] || sudo systemctl mask -q haproxy.service
    sudo apt-get update -q >/dev/null
    sudo NEEDRESTART_SUSPEND=1 DEBIAN_FRONTEND=noninteractive apt-get install -y -q haproxy conntrack >/dev/null
  fi
  echo '$USER_NAME ALL=(root) NOPASSWD: /opt/gh-runners/console-helper.sh' > $TMP/sudoers
  sudo visudo -cqf $TMP/sudoers
  sudo install -o root -g root -m 0755 $TMP/console-helper.sh /opt/gh-runners/console-helper.sh
  sudo install -o root -g root -m 0755 $TMP/console-net.py /opt/gh-runners/console-net.py
  sudo install -o root -g root -m 0644 $TMP/gh-console-proxy.service /etc/systemd/system/gh-console-proxy.service
  sudo install -o root -g root -m 0440 $TMP/sudoers /etc/sudoers.d/60-runner-console
  sudo install -o root -g root -m 0644 $TMP/gh-console-cap@.service /etc/systemd/system/gh-console-cap@.service
  rm -r $TMP
  sudo systemctl daemon-reload
  sudo systemctl enable -q gh-console-cap@incusbr0.service gh-console-cap@gpubr0.service gh-console-cap@sandbr0.service
  sudo /opt/gh-runners/console-helper.sh status | grep -q in_force..true || sudo /opt/gh-runners/console-helper.sh cap-apply
  sudo -n /opt/gh-runners/console-helper.sh status >/dev/null && echo 'installed'"
