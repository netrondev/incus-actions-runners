#!/bin/bash
# The console's hands on a runner host. Run as root (through sudo) by the console over SSH:
#
#   status                 everything the console shows about this host, as JSON
#   logs <slot>|gpu        the last lines of a slot's, or of the GPU switch's, journal
#   pause <slot>           no new jobs: at once when the slot is idle, else after its current job
#   resume <slot>
#   restart <slot>         start its supervisor again (a new one) between jobs; paused or not, it stays as it was
#   gpu-run                give the GPU to a container; its description (JSON) is on stdin
#   gpu-release            give the GPU back to the runner slot
#   cap <MB/s>             how fast each VM may use the internet
#   net <jobs|gpu|sandbox> what those VMs may reach; the rules (JSON, see console-net.py) are on stdin
#   sandbox-create         make the sandbox, a VM for code you don't trust; {"cpu","memory"} on stdin
#   sandbox-start | sandbox-stop | sandbox-wipe | sandbox-delete
#   sandbox-shell          a terminal in it (needs `ssh -t`)
#   sandbox-put            unpack a tar from stdin in its home folder
#
# `status` and `logs` change nothing and also work piped over SSH (`bash -s -- status`); the
# others need this file installed as /opt/gh-runners/console-helper.sh (console/host/install.sh).
#
# The GPU has one owner at a time: the slot whose /etc/gh-runners/<slot>.env has GPU_PCI, or
# `gpu-vm`, a lasting VM made from the same base image (it has the NVIDIA driver) that runs one
# Docker container, the workload. Models live on their own volume, mounted at /data in the VM.
set -uo pipefail
VERSION=1
SELF=/opt/gh-runners/console-helper.sh
ETC="${CONSOLE_ETC:-/etc/gh-runners}"
LIB="${CONSOLE_LIB:-/var/lib/gh-console}"   # workload.json (what should run), paused-slot (what we paused for it)
RUN="${CONSOLE_RUN:-/run/gh-console}"       # gpu.phase: how far the switch is
GPU_VM=gpu-vm
GPU_NET=gpubr0
GPU_NET_ADDR=10.78.0.1/24
GPU_VM_ADDR=10.78.0.10
GPU_DATA=gpu-data
GPU_DATA_SIZE=300GiB
UNIT=gh-console-gpu
STORE_UNIT=gh-console-store
JOB_NET=incusbr0
BOX=sandbox
BOX_NET=sandbr0
BOX_NET_ADDR=10.79.0.1/24
BOX_ADDR=10.79.0.10
BOX_IMAGE=images:ubuntu/resolute/cloud
BOX_DISK=60GiB
BOX_UNIT=gh-console-box
PROXY_UNIT=gh-console-proxy
NETPY="${CONSOLE_NETPY:-/opt/gh-runners/console-net.py}"
PROXY_CFG="${CONSOLE_PROXY:-/etc/gh-console}/proxy.cfg"
DEFAULT_CAP=5   # MB/s to and from the internet, for each VM; "$LIB/net-cap" has another, 0 is none
export LC_ALL=C

die() { echo "$*" >&2; exit 1; }
slots() { systemctl list-unit-files 'gh-runner@*.service' --state=enabled --no-legend --plain 2>/dev/null \
            | sed -nE 's/^gh-runner@([A-Za-z0-9._-]+)\.service.*/\1/p'
          systemctl list-units 'gh-runner@*.service' --all --no-legend --plain 2>/dev/null \
            | sed -nE 's/^gh-runner@([A-Za-z0-9._-]+)\.service.*/\1/p'; }
all_slots() { slots | sort -u; }
need_slot() {
  [[ "${1:-}" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad slot name"
  all_slots | grep -qxF -- "$1" || die "no runner slot named $1 on this host"
}
# A setting as the slot's supervisor sees it: config.env, then the slot's own file.
setting() {  # slot NAME
  ( set +u; . "$ETC/config.env"; [ -f "$ETC/$1.env" ] && . "$ETC/$1.env"; printf %s "${!2:-}" ) 2>/dev/null
}
gpu_slot() { local s; for s in $(all_slots); do [ -n "$(setting "$s" GPU_PCI)" ] && { echo "$s"; return; }; done; return 1; }
# A list from Incus, for `status`. Incus doesn't answer while a VM with a GPU starts (half a minute),
# so this waits a little and then gives what it knew last.
incus_list() {  # NAME SECONDS PATH FILTER
  local now
  if now=$(timeout "$2" incus query "$3" 2>/dev/null | jq -ce "$4") && [ -n "$now" ]; then
    mkdir -p "$RUN"; printf '%s' "$now" > "$RUN/$1.$$" && mv "$RUN/$1.$$" "$RUN/$1.json"
    printf '%s' "$now"
  else cat "$RUN/$1.json" 2>/dev/null || echo '[]'; fi
}
# Every instance with its state and size. A VM without limits gets 1 CPU and 1 GiB.
instances() {
  incus_list instances 4 '/1.0/instances?recursion=1' '
    def bytes: (capture("^(?<n>[0-9]+)(?<k>[kKMGTPE]?)(?<i>i?)B?$")
      | (.n|tonumber) * pow(if .i == "i" then 1024 else 1000 end; {"":0,k:1,K:1,M:2,G:3,T:4,P:5,E:6}[.k]))? // null;
    def cpus: (if test("^[0-9]+$") then tonumber else [splits(",")|split("-")|map(tonumber)|last - first + 1]|add end)? // null;
    map(((if .type == "virtual-machine" then {"limits.cpu":"1", "limits.memory":"1GiB"} else {} end) + .expanded_config) as $c
      | {name, type, status:(.status|if . == "Ready" then "Running" else . end), since:.last_used_at,
         cpu:($c["limits.cpu"]|cpus), memory:($c["limits.memory"]|bytes), config:(.config|{"volatile.eth0.hwaddr"})})'
}
known_state() { jq -r --arg n "$1" '.[]|select(.name == $n).status|ascii_upcase' <<<"$INSTANCES"; }
vm_state() { if [ -n "${BOX_FAST:-}" ]; then known_state "$1"; return; fi; incus list "^$1\$" -c s -f csv 2>/dev/null | head -1; }   # RUNNING, STOPPED or nothing
# Older supervisors only know `drain`, the pause for the whole host.
per_slot_drain() {
  local pid exe
  pid=$(systemctl show -p MainPID --value "gh-runner@$1" 2>/dev/null)
  exe=$(tr '\0' '\n' < "/proc/${pid:-0}/cmdline" 2>/dev/null | grep -m1 -E '^/.*\.sh$')
  [ -n "$exe" ] && grep -q 'drain-\$SLOT' "$exe"
}
draining() { [ -e "$ETC/drain" ] || [ -e "$ETC/drain-$1" ]; }

# What a slot is doing, from the last telling line in its journal: "<state> <since> <detail>".
slot_activity() {
  journalctl -u "gh-runner@$1" -n 600 -o short-unix --no-pager 2>/dev/null | awk '
    /: draining: |\] draining/            { s="drained";  t=$1; d="" }
    /\] listening for a job/              { s="idle";     t=$1; d="" }
    /Running job: /                       { s="busy";     t=$1; d=$0; sub(/.*Running job: /, "", d) }
    /\] runner exited/                    { s="finishing"; t=$1; d="" }
    /retrying in 60s|could not register/  { s="error";    t=$1; d=$0; sub(/^[^]]*\][^]]*\] /, "", d) }
    END { if (s == "") { s="starting"; t=0 } printf "%s %d %s\n", s, t, d }'
}

# --- The internet cap ---------------------------------------------------------------------------
# Every VM may use this much of the internet line, each way. Set on the host's side of the VMs'
# bridges, so nothing in a VM can lift it. Traffic with private addresses is not slowed: the LAN
# using a published port, DNS, and the host itself. Build caches don't pass here at all: the host
# exchanges them with the NAS.
cap() { local c; c=$(cat "$LIB/net-cap" 2>/dev/null); [[ "$c" =~ ^[0-9]{1,4}$ ]] && echo "$c" || echo "$DEFAULT_CAP"; }
PRIVATE="10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 169.254.0.0/16 100.64.0.0/10 224.0.0.0/3"

# One class for each address of the /24 (minor 0x100 + its last number), so VMs don't share a cap.
shape() {  # DEVICE VM-SIDE(src|dst) INTERNET-SIDE
  local net i
  {
    echo "qdisc add dev $1 root handle 1: htb"
    echo "class add dev $1 parent 1: classid 1:1 htb rate 100gbit quantum 60000"
    for net in $PRIVATE; do echo "filter add dev $1 parent 1: protocol ip prio 1 u32 match ip $3 $net flowid 1:1"; done
    for i in $(seq 2 254); do
      printf 'class add dev %s parent 1: classid 1:%x htb rate %sbps burst 64k cburst 64k quantum 3000\n' "$1" $((256 + i)) "$(($(cap) * 1000000))"
      printf 'qdisc add dev %s parent 1:%x fq_codel flows 64 limit 1000\n' "$1" $((256 + i))
    done
    echo "filter add dev $1 parent 1: protocol ip prio 2 handle 1 flow map key $2 and 0xff baseclass 1:100"
  } | tc -batch -
}
cap_apply() {  # BRIDGE: downloads are shaped as they leave the bridge for a VM, uploads on their way in, through an ifb
  local dev=$1 ifb="cap-$1"
  ip link show "$dev" >/dev/null 2>&1 || return 0
  tc qdisc del dev "$dev" root 2>/dev/null; tc qdisc del dev "$dev" ingress 2>/dev/null; ip link del "$ifb" 2>/dev/null
  [ "$(cap)" = 0 ] && return 0
  ip link add "$ifb" type ifb && ip link set "$ifb" up \
    && shape "$dev" dst src && shape "$ifb" src dst \
    && tc qdisc add dev "$dev" handle ffff: ingress \
    && tc filter add dev "$dev" parent ffff: protocol ip prio 1 u32 match u32 0 0 action mirred egress redirect dev "$ifb"
}
# For a bridge that may just have appeared: its own unit does it, so it is never done twice at once.
cap_ensure() { tc qdisc show dev "$1" 2>/dev/null | grep -q htb || systemctl start "gh-console-cap@$1.service"; }
cap_all() { local n bad=0; for n in "$JOB_NET" "$GPU_NET" "$BOX_NET"; do cap_apply "$n" || bad=1; done; return $bad; }

# What is in force, as the kernel has it, and what each running VM has used. Addresses come from the
# bridges' DHCP leases: asking Incus for a VM's state waits while that VM starts, half a minute with a GPU.
LEASES="${CONSOLE_LEASES:-/var/lib/incus/networks}"
cap_status() {
  local n on=true rate usage='[]' one
  rate=$(($(cap) * 1000000))
  for n in "$JOB_NET" "$GPU_NET" "$BOX_NET"; do
    ip link show "$n" >/dev/null 2>&1 || continue
    one=$(jq -cn --arg n "$n" --argjson down "$(tc -s -j class show dev "$n" 2>/dev/null || echo '[]')" --argjson up "$(tc -s -j class show dev "cap-$n" 2>/dev/null || echo '[]')" '
      def hosts: map(select(.class == "htb" and (.handle|test("^1:1[0-9a-f]{2}$"))));
      {net:$n, rates:([$down, $up]|map(hosts|map(.rate)|unique)), down:($down|hosts|map({key:.handle, value:.stats.bytes})|from_entries), up:($up|hosts|map({key:.handle, value:.stats.bytes})|from_entries)}')
    if [ "$rate" = 0 ]; then jq -e '.rates == [[],[]]' <<<"$one" >/dev/null || on=false
    else jq -e --argjson r "$rate" '.rates == [[$r],[$r]]' <<<"$one" >/dev/null && tc filter show dev "$n" parent ffff: 2>/dev/null | grep -q "cap-$n" || on=false; fi
    usage=$(jq -c --argjson o "$one" '. + [$o]' <<<"$usage")
  done
  jq -cn --argjson c "$(cap)" --argjson on "$on" --argjson u "$usage" --argjson t "$(cut -d' ' -f1 /proc/uptime)" \
    --argjson i "$INSTANCES" --arg leases "$(cat "$LEASES"/{"$JOB_NET","$GPU_NET","$BOX_NET"}/dnsmasq.leases 2>/dev/null)" '
    def hex: . as $n | "0123456789abcdef" as $h | ($n / 16 | floor) as $a | $h[$a:$a+1] + $h[$n % 16:$n % 16 + 1];
    {cap:$c, in_force:$on, clock:$t, vms:[$i[] | select(.status == "Running") | .name as $name
      | .config["volatile.eth0.hwaddr"] as $mac | [$leases|split("\n")[]|split(" ")|select(.[1] == $mac)|.[2]][0] | select(. != null)
      | . as $ip | ("1:1" + ($ip|split(".")[3]|tonumber|hex)) as $class
      | ($u[] | select(.net == (if $ip|startswith("10.78.") then "'"$GPU_NET"'" elif $ip|startswith("10.79.") then "'"$BOX_NET"'" else "'"$JOB_NET"'" end))) as $n
      | {name:$name, ip:$ip, down:($n.down[$class] // null), up:($n.up[$class] // null)}]}'
}

# --- What VMs may reach ---------------------------------------------------------------------------
# Each bridge has its own rules, kept in "$LIB/net-<group>.json" and enforced by Incus as the
# bridge's ACL, on the host's side, so nothing in a VM can lift them and they outlive a restart.
# Sites allowed by name go through a proxy (HAProxy, $PROXY_UNIT). console-net.py does the thinking.
bridge() { case "$1" in jobs) echo "$JOB_NET" ;; gpu) echo "$GPU_NET" ;; sandbox) echo "$BOX_NET" ;; *) return 1 ;; esac; }
netpy() { python3 -I "$NETPY" "$@"; }
rules() {
  if [ -s "$LIB/net-$1.json" ]; then cat "$LIB/net-$1.json"
  elif [ "$1" = sandbox ]; then echo '{"mode": "only", "allow": []}'
  else echo '{"mode": "internet", "allow": []}'; fi
}

# Whether a bridge is set up as its rules want: true, false, or null when Incus doesn't answer.
access_in_force() {  # GROUP
  local net plan now acl='{}' name
  net=$(bridge "$1"); plan=$(rules "$1" | netpy plan "$1" 2>/dev/null) || { echo false; return; }
  now=$(timeout 4 incus query "/1.0/networks/$net" 2>/dev/null) || { echo null; return; }
  name=$(jq -r '.config["security.acls"] // ""' <<<"$now")
  if [ "$(jq .shared <<<"$plan")" = false ]; then
    [[ "$name" =~ ^console-$1-[ab]$ ]] || { echo false; return; }
    acl=$(timeout 4 incus query "/1.0/network-acls/$name" 2>/dev/null) || { echo null; return; }
  fi
  jq -n --argjson p "$plan" --argjson n "$now" --argjson a "$acl" '
    def tidy: map(with_entries(select(.value != "" and .value != null))) | sort;
    $n.config as $c | $c["security.acls.default.egress.action"] == $p.default and (($c["raw.dnsmasq"] // "")|rtrimstr("\n")) == $p.dns
      and (if $p.shared then $c["security.acls"] == "runner-egress" else ($a.egress|tidy) == ($p.egress|tidy) end)'
}

proxy_apply() {  # reload|restart: a restart also ends what is connected through it
  local g args=() new
  for g in jobs gpu sandbox; do ip link show "$(bridge "$g")" >/dev/null 2>&1 && args+=("$g=$(rules "$g")"); done
  new=$(netpy proxy "${args[@]}") || return 1
  if [ -z "$new" ]; then systemctl disable -q --now "$PROXY_UNIT" 2>/dev/null; rm -f "$PROXY_CFG"; return 0; fi
  [ "$new" = "$(cat "$PROXY_CFG" 2>/dev/null)" ] && [ "$1" = reload ] && [ "$(systemctl is-active "$PROXY_UNIT")" = active ] && return 0
  mkdir -p "${PROXY_CFG%/*}"; chmod 755 "${PROXY_CFG%/*}"
  printf '%s\n' "$new" > "$PROXY_CFG.new" && chmod 644 "$PROXY_CFG.new" && mv "$PROXY_CFG.new" "$PROXY_CFG"
  systemctl enable -q "$PROXY_UNIT" 2>/dev/null
  if [ "$1" = reload ] && [ "$(systemctl is-active "$PROXY_UNIT")" = active ]; then systemctl reload "$PROXY_UNIT"
  else systemctl reset-failed "$PROXY_UNIT" 2>/dev/null; systemctl restart "$PROXY_UNIT"; fi
}

# The new ACL is written under the name that is not in use, then everything changes in one step:
# there is no moment with half of the old rules and half of the new.
access_apply() {  # GROUP reload|restart
  local net plan next cur n ok=0
  net=$(bridge "$1")
  incus network show "$net" </dev/null >/dev/null 2>&1 || return 0    # its rules apply once it exists
  plan=$(rules "$1" | netpy plan "$1") || return 1
  proxy_apply "$2" || ok=2
  if [ "$(access_in_force "$1")" != true ]; then
    cur=$(incus network get "$net" security.acls </dev/null)
    if [ "$(jq .shared <<<"$plan")" = true ]; then next=runner-egress
    else
      next="console-$1-a"; [ "$cur" = "$next" ] && next="console-$1-b"
      incus network acl show "$next" </dev/null >/dev/null 2>&1 || incus network acl create "$next" </dev/null >/dev/null || return 1
      jq --arg n "$next" '{name:$n, description:"Written by the runner console", config:{}, ingress:[], egress}' <<<"$plan" | incus network acl edit "$next" || return 1
    fi
    incus network set "$net" security.acls="$next" security.acls.default.egress.action="$(jq -r .default <<<"$plan")" raw.dnsmasq="$(jq -r .dns <<<"$plan")" </dev/null || return 1
    for n in "console-$1-a" "console-$1-b"; do [ "$n" = "$next" ] || incus network acl delete "$n" </dev/null >/dev/null 2>&1; done
  fi
  # What is connected already is let through without looking at the rules: have it looked at again.
  if [ "$2" = restart ]; then n=$(incus network get "$net" ipv4.address </dev/null); conntrack -D -s "${n%.*}.0/24" >/dev/null 2>&1; fi
  [ "$(access_in_force "$1")" = true ] || return 1
  return $ok
}

net_set() {  # GROUP, rules on stdin
  local new how=restart
  bridge "$1" >/dev/null || die "the groups are jobs, gpu and sandbox"
  new=$(head -c 65536 | netpy check "$1") || exit 1
  netpy adds-only "$(rules "$1")" "$new" && how=reload
  mkdir -p "$LIB"; chmod 700 "$LIB"
  printf '%s\n' "$new" > "$LIB/net-$1.json.new" && mv "$LIB/net-$1.json.new" "$LIB/net-$1.json"
  access_apply "$1" "$how"
  case $? in 0) echo "network access changed" ;; 2) die "in force, but sites by name can't be reached: the proxy does not run ($PROXY_UNIT)" ;; *) die "the rules could not be put in force" ;; esac
}

access_status() {
  local g net out='[]' refused r
  [ -f "$NETPY" ] || { echo null; return; }
  for g in jobs gpu sandbox; do
    net=$(bridge "$g")
    ip link show "$net" >/dev/null 2>&1 || [ "$g" = sandbox ] || continue
    r=$(rules "$g"); refused='[]'
    [ "$(jq -r .mode <<<"$r")" = only ] && refused=$(netpy refused "$g" 2>/dev/null || echo '[]')
    out=$(jq -c --arg g "$g" --argjson r "$r" --argjson ref "${refused:-[]}" --argjson on "$(if [ "$g" = sandbox ] && box_busy; then echo null; elif ip link show "$net" >/dev/null 2>&1; then access_in_force "$g"; else echo true; fi)" \
      '. + [{group:$g, mode:$r.mode, allow:$r.allow, in_force:$on, refused:$ref}]' <<<"$out")
  done
  echo "$out"
}

# --- The sandbox --------------------------------------------------------------------------------
# A VM for code you don't trust, from a plain Ubuntu image: the runners' base image has your build
# caches in it, and perhaps your source. A snapshot taken before first use makes wiping quick.
box_phase() { mkdir -p "$RUN"; printf '%s' "$*" > "$RUN/box.phase.new"; mv "$RUN/box.phase.new" "$RUN/box.phase"; echo "$*"; }
box_ready() { [ -e "$LIB/sandbox-ready" ] && [ -n "$(vm_state "$BOX")" ]; }
box_busy() { [[ "$(systemctl is-active "$BOX_UNIT" 2>/dev/null)" = activ* ]]; }
need_box() { box_busy && die "the sandbox is still being made"; box_ready || die "there is no sandbox on this machine"; }
# GB the sandbox could have: all memory, less 2 for the host and what the other VMs may grow to. A
# runner that is between jobs counts: its next VM would not fit, or would push another one out.
box_left() {
  local s gib total
  total=$(awk '/^MemTotal/ { print int($2 / 1048576) - 2 }' "${CONSOLE_MEMINFO:-/proc/meminfo}")
  for s in $(all_slots); do
    gib=$(setting "$s" VM_MEMORY); gib=${gib%GiB}; [[ "$gib" =~ ^[0-9]+$ ]] || gib=0
    if ! draining "$s" || [ -n "$(vm_state "job-$s")" ] || { [ "$s" = "$(gpu_slot)" ] && [ "$(vm_state "$GPU_VM")" = RUNNING ]; }; then total=$((total - gib)); fi
  done
  echo $((total > 0 ? total : 0))
}
box_room() {  # GB
  local left; left=$(box_left)
  [ "$left" -ge "$1" ] || die "not enough memory: the sandbox wants $1 GB, and this machine's runners leave $left GB. Pause a runner here first"
}
box_start() {
  box_room "$(jq .memory "$LIB/sandbox.json")"
  access_apply sandbox reload; [ $? != 1 ] || die "not started: its network rules could not be put in force"
  cap_ensure "$BOX_NET"
  incus start "$BOX" </dev/null >/dev/null || die "the sandbox did not start"
}
box_create() {
  local spec
  box_busy && die "the sandbox is already being made"
  box_ready && die "there is a sandbox already"
  spec=$(head -c 4096 | jq -ce --argjson n "$(nproc)" 'select((.cpu|type == "number" and . >= 1 and . <= $n and . == floor) and (.memory|type == "number" and . >= 2 and . <= 512 and . == floor)) | {cpu, memory}') \
    || die "give it 1 to $(nproc) CPUs and at least 2 GB of memory"
  box_room "$(jq .memory <<<"$spec")"
  mkdir -p "$LIB"; chmod 700 "$LIB"; printf '%s\n' "$spec" > "$LIB/sandbox.json"
  box_phase "starting"
  systemctl reset-failed "$BOX_UNIT" 2>/dev/null
  systemd-run --quiet --unit="$BOX_UNIT" --collect "$SELF" sandbox-apply || die "could not start"
  echo "making the sandbox"
}
box_fail() { incus delete -f "$BOX" </dev/null >/dev/null 2>&1; access_apply sandbox restart; box_phase "failed: $*"; exit 1; }
in_box() { incus exec "$BOX" -- "$@" </dev/null; }

# Run by its own transient unit.
box_apply() {
  local i
  rm -f "$LIB/sandbox-ready"
  [ -z "$(vm_state "$BOX")" ] || incus delete -f "$BOX" </dev/null || box_fail "could not remove the old one"
  if ! incus network show "$BOX_NET" </dev/null >/dev/null 2>&1; then
    box_phase "creating the network"
    incus network acl show console-sandbox-a </dev/null >/dev/null 2>&1 || incus network acl create console-sandbox-a </dev/null
    incus network create "$BOX_NET" ipv4.address="$BOX_NET_ADDR" ipv4.nat=true ipv6.address=none security.acls=console-sandbox-a \
      security.acls.default.egress.action=reject security.acls.default.ingress.action=reject </dev/null || box_fail "could not create the network $BOX_NET"
  fi
  cap_ensure "$BOX_NET"
  box_phase "downloading Ubuntu"
  incus init -q "$BOX_IMAGE" "$BOX" --vm -n "$BOX_NET" -d root,size="$BOX_DISK" -c security.secureboot=false -c boot.autostart=false \
    -c limits.cpu="$(jq .cpu "$LIB/sandbox.json")" -c limits.memory="$(jq .memory "$LIB/sandbox.json")GiB" </dev/null || box_fail "could not make the VM"
  incus config device set "$BOX" eth0 ipv4.address="$BOX_ADDR" security.mac_filtering=true security.ipv4_filtering=true security.port_isolation=true </dev/null \
    || box_fail "could not set up its network card"
  box_phase "installing tools"
  # Nothing untrusted is in it yet. It gets the internet for this, whatever its rules say.
  incus network set "$BOX_NET" security.acls=runner-egress security.acls.default.egress.action=allow raw.dnsmasq= </dev/null || box_fail "could not open its network for the setup"
  incus start "$BOX" </dev/null || box_fail "the VM did not start"
  for i in $(seq 90); do in_box true 2>/dev/null && break; sleep 2; done
  incus exec "$BOX" -- bash -s <<'VM' || box_fail "could not install the tools (journalctl -u gh-console-box)"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
cloud-init status --wait >/dev/null || true
for _ in $(seq 60); do getent hosts archive.ubuntu.com >/dev/null && break; sleep 2; done
systemctl disable -q --now apt-daily.timer apt-daily-upgrade.timer unattended-upgrades || true
id ubuntu >/dev/null 2>&1 || useradd -m -s /bin/bash ubuntu
echo 'ubuntu ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/90-sandbox
apt-get update -q
apt-get install -y -q --no-install-recommends build-essential ca-certificates curl docker.io git jq netcat-openbsd nodejs npm python3-pip python3-venv ripgrep tmux unzip wget
usermod -aG docker ubuntu
apt-get clean
VM
  access_apply sandbox restart; [ $? != 1 ] || box_fail "its network rules could not be put in force"
  box_phase "saving a clean copy"
  incus stop "$BOX" --timeout 60 </dev/null || incus stop -f "$BOX" </dev/null || box_fail "the VM did not stop"
  incus snapshot create "$BOX" clean </dev/null || box_fail "could not save a clean copy"
  touch "$LIB/sandbox-ready"
  ( box_start ) || { box_phase "failed: it is made, but did not start"; exit 1; }
  box_phase "ready"
}
box_wipe() {
  local was; was=$(vm_state "$BOX")
  [ "$was" != RUNNING ] || incus stop -f "$BOX" </dev/null || die "the sandbox did not stop"
  incus snapshot restore "$BOX" clean </dev/null || die "the clean copy could not be put back"
  [ "$was" != RUNNING ] || box_start
  echo "wiped: the sandbox is as new"
}
box_status() {
  local state=none phase="" busy=false
  box_busy && busy=true
  [ -s "$RUN/box.phase" ] && phase=$(head -c 300 "$RUN/box.phase")
  if [ -e "$LIB/sandbox-ready" ]; then state=$(known_state "$BOX"); state=${state,,}; fi
  [ $busy = false ] || state=creating
  [ $busy = true ] || [[ "$phase" = failed* ]] || { [ "$state" = none ] && [ -n "$phase" ] && phase="failed: it was interrupted"; }
  jq -cn --arg s "${state:-none}" --arg p "$phase" --argjson room "$(BOX_FAST=1 box_left)" --argjson t "$(stat -c %Y "$RUN/box.phase" 2>/dev/null || echo 0)" --argjson o "$(cat "$LIB/sandbox.json" 2>/dev/null || echo '{}')" \
    '{state:$s, phase:$p, phase_since:$t, cpu:$o.cpu, memory:$o.memory, room:$room}'
}

# The file being downloaded in the GPU VM, as JSON: how much is there, of how much. Ollama makes its
# file full size at once and fills it in, so what counts is the space it takes.
download() {
  local found file blocks size total
  if [ -s "$RUN/restore" ]; then
    read -r total file < "$RUN/restore"
    jq -cn --arg f "$file" --argjson d "$(stat -c %s "$STAGE/in/$file" 2>/dev/null || echo 0)" --argjson t "$total" --argjson c "$(cut -d' ' -f1 /proc/uptime)" \
      '{file:$f, done:$d, total:$t, clock:$c, from_nas:true}'
    return
  fi
  found=$(timeout 5 incus exec "$GPU_VM" -- find /data -xdev -maxdepth 8 -type f -mmin -2 \
    \( -name 'sha256-*-partial' -o -name '*.part' \) -printf '%T@ %b %s %f\n' </dev/null 2>/dev/null | sort -rn | head -1)
  read -r _ blocks size file <<<"$found"
  [[ "${blocks:-}" =~ ^[0-9]+$ && "${size:-}" =~ ^[0-9]+$ ]] || { echo null; return; }
  if [[ "$file" = *.part ]]; then total=$(cat "$RUN/gpu.total" 2>/dev/null)
  else total=$size; size=$((blocks * 512)); [ "$size" -le "$total" ] || size=$total; fi
  [[ "${total:-}" =~ ^[0-9]+$ ]] || total=0
  jq -cn --arg f "$file" --argjson d "$size" --argjson t "$total" --argjson c "$(cut -d' ' -f1 /proc/uptime)" '{file:$f, done:$d, total:$t, clock:$c}'
}

# --- Models on the NAS ---------------------------------------------------------------------------
# Big model files are also kept where the hosts keep their build caches (cache.env, CACHE_SHARE_*),
# in models/blobs/sha256-<sum>, so another machine copies them over the LAN. The host does the
# copying: the VM can't reach the NAS. The sum is the publisher's, asked for each time, and every
# file is checked against it on the way there and on the way back.
STAGE="${CONSOLE_STAGE:-/var/cache/gh-console}"
NAS_MIN=$((50 * 1000 * 1000))   # smaller files are quicker to download than to ask for
nas_setting() { ( set +u; . "$ETC/cache.env"; printf %s "${!1:-}" ) 2>/dev/null; }
nas_can() { [ -n "$(nas_setting "CACHE_SHARE_$1")" ]; }
nas_root() { local u; u=$(nas_setting "CACHE_SHARE_$1"); printf %s "${u%/caches}"; }
nas_rsync() { local mode=$1; shift; rsync --contimeout=10 --timeout=120 --password-file="$(nas_setting "CACHE_SHARE_${mode}_SECRET")" "$@"; }
nas_bytes() { nas_rsync READ --no-h "$(nas_root READ)/$1" 2>/dev/null | awk 'NR == 1 { gsub("[,B]", "", $2); print $2 }'; }
nas_size() { nas_bytes "models/blobs/sha256-$1"; }
room_for() { mkdir -p "$STAGE"; chmod 700 "$STAGE"; [ "$(df -B1 --output=avail "$STAGE" | tail -1)" -gt $(($1 + ${CONSOLE_SPARE:-20000000000})) ]; }

# "<sum> <size>" of a model's files, from its registry.
ollama_files() {
  local name=$1 tag=latest host=registry.ollama.ai
  [[ "${name##*/}" = *:* ]] && { tag=${name##*:}; name=${name%:*}; }
  case "$name" in */*/*) host=${name%%/*}; name=${name#*/} ;; */*) ;; *) name="library/$name" ;; esac
  curl -fsSL --max-time 30 -H 'Accept: application/vnd.docker.distribution.manifest.v2+json' "https://$host/v2/$name/manifests/$tag" 2>/dev/null \
    | jq -r '.layers[]? | [(.digest|ltrimstr("sha256:")), .size] | @tsv' 2>/dev/null | good_files
}
# The same of a file on Hugging Face, which says so in a header. Nothing for other sites.
url_file() {
  curl -sI --max-time 30 "$1" 2>/dev/null | tr -d '\r"' | awk 'tolower($1) == "x-linked-etag:" { e = $2 } tolower($1) == "x-linked-size:" { s = $2 } END { print e "\t" s }' | good_files
}
good_files() { awk -v min="$NAS_MIN" '$1 ~ /^[0-9a-f]+$/ && length($1) == 64 && $2 ~ /^[0-9]+$/ && $2 >= min { print $1, $2 }'; }
ollama_blobs() { jq -r '.volumes | to_entries[] | select(.value == "/root/.ollama") | "/data/\(.key)/models/blobs"' "$1" | head -1; }

nas_restore() {  # SUM SIZE PATH-IN-VM: 0 if the VM has the file afterwards
  local sum=$1 size=$2 path=$3 f="$STAGE/in/sha256-$1" ok=1
  in_vm test -s "$path" && return 0
  nas_can READ && [ "$(nas_size "$sum")" = "$size" ] && room_for "$size" || return 1
  phase "copying the model from the NAS"
  mkdir -p "$STAGE/in"; echo "$size sha256-$sum" > "$RUN/restore"
  if nas_rsync READ --inplace "$(nas_root READ)/models/blobs/sha256-$sum" "$f" && [ "$(sha256sum < "$f" | cut -d' ' -f1)" = "$sum" ]; then
    incus exec "$GPU_VM" -- sh -c 'mkdir -p "$(dirname "$1")" && cat > "$1.nas" && mv "$1.nas" "$1"' sh "$path" < "$f" && ok=0
  fi
  rm -f "$RUN/restore" "$f"
  [ $ok = 0 ] || echo "the copy on the NAS could not be used; downloading instead"
  return $ok
}

# --- Container images on the NAS -----------------------------------------------------------------
# The workload's Docker image is kept there too, as images/<registry>/<repository>/sha256-<digest>.tar.zst,
# under the digest its registry gives for the tag now. `docker load` checks every layer against the
# image's config, and the image it makes is kept only if its ID is the publisher's: that digest, the
# linux/amd64 manifest's in it, or that manifest's config (which one depends on Docker's image store).

# "<registry> <repository> <tag or digest>" of an image name, read as Docker reads it.
image_parts() {
  local ref=$1 reg=docker.io tag=latest
  [[ "$ref" = */* && "${ref%%/*}" =~ [.:]|^localhost$ ]] && { reg=${ref%%/*}; ref=${ref#*/}; }
  if [[ "$ref" = *@* ]]; then tag=${ref#*@}; ref=${ref%%@*}; fi
  if [[ "${ref##*/}" = *:* ]]; then [[ "$tag" = sha256:* ]] || tag=${ref##*:}; ref=${ref%:*}; fi
  [ "$reg" = docker.io ] && [[ "$ref" != */* ]] && ref="library/$ref"
  [[ "$reg" =~ ^[A-Za-z0-9.-]+(:[0-9]+)?$ && "$ref" =~ ^[a-z0-9][a-z0-9._/-]*$ && "$ref" != *..* && "$tag" =~ ^[A-Za-z0-9_][A-Za-z0-9._:-]*$ ]] || return 1
  echo "$reg $ref $tag"
}
# A manifest, into FILE, as anyone may read it (Docker Hub and ghcr.io want a token even for that).
reg_get() {  # REGISTRY REPOSITORY TAG-OR-DIGEST FILE
  local host=$1 url www realm service tok auth=()
  local accept='application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'
  [ "$host" = docker.io ] && host=registry-1.docker.io
  url="https://$host/v2/$2/manifests/$3"
  www=$(curl -sI --max-time 30 -H "Accept: $accept" "$url" 2>/dev/null | tr -d '\r' | sed -nE 's/^www-authenticate: *Bearer +//Ip' | head -1)
  if [ -n "$www" ]; then
    realm=$(sed -nE 's/.*realm="([^"]+)".*/\1/p' <<<"$www"); service=$(sed -nE 's/.*service="([^"]+)".*/\1/p' <<<"$www")
    [[ "$realm" =~ ^https:// ]] || return 1
    tok=$(curl -fsS --max-time 30 -G "$realm" --data-urlencode "service=$service" --data-urlencode "scope=repository:$2:pull" 2>/dev/null \
      | jq -r '.token // .access_token // empty' 2>/dev/null)
    [ -n "$tok" ] && auth=(-H "Authorization: Bearer $tok")
  fi
  curl -fsS --max-time 30 -H "Accept: $accept" "${auth[@]}" -o "$4" "$url" 2>/dev/null
}
# "<digest> <amd64 manifest digest> <config digest>" of an image as its publisher has it now.
image_ids() {  # IMAGE
  local reg repo ref f d p cfg ok=1
  read -r reg repo ref < <(image_parts "$1") && [ -n "$ref" ] || return 1
  mkdir -p "$RUN"; f=$(mktemp "$RUN/manifest.XXXXXX") || return 1
  if reg_get "$reg" "$repo" "$ref" "$f"; then
    d=$(sha256sum < "$f" | cut -d' ' -f1); p=$d
    if [[ "$ref" = sha256:* && "$ref" != "sha256:$d" ]]; then :
    elif jq -e '.manifests' "$f" >/dev/null 2>&1; then
      p=$(jq -r 'first(.manifests[] | select(.platform.os == "linux" and .platform.architecture == "amd64") | .digest) // empty' "$f" 2>/dev/null)
      [[ "$p" =~ ^sha256:[0-9a-f]{64}$ ]] && reg_get "$reg" "$repo" "$p" "$f" && [ "$(sha256sum < "$f" | cut -d' ' -f1)" = "${p#sha256:}" ] && p=${p#sha256:} && ok=0
    else ok=0; fi
    [ $ok = 0 ] && cfg=$(jq -r '.config.digest // empty' "$f" 2>/dev/null) && [[ "$cfg" =~ ^sha256:[0-9a-f]{64}$ ]] || ok=1
  fi
  rm -f "$f"
  [ $ok = 0 ] && echo "$d $p ${cfg#sha256:}"
}
image_path() { local reg repo ref; read -r reg repo ref < <(image_parts "$1") && echo "images/$reg/$repo/sha256-$2.tar.zst"; }
# 0 if the VM has the image, and it is the publisher's.
image_is() {  # IMAGE DIGEST MANIFEST CONFIG
  local id; id=$(in_vm docker image inspect -f '{{.Id}}' "$1" 2>/dev/null) || return 1
  [[ "$id" = "sha256:$2" || "$id" = "sha256:$3" || "$id" = "sha256:$4" ]]
}
image_restore() {  # IMAGE DIGEST MANIFEST CONFIG: 0 if the VM has the publisher's image afterwards
  local image=$1 path size f ok=1
  path=$(image_path "$image" "$2") || return 1
  nas_can READ && size=$(nas_bytes "$path") && [[ "$size" =~ ^[0-9]+$ ]] && room_for "$size" || return 1
  phase "copying $image from the NAS"
  f="$STAGE/in/${path##*/}"; mkdir -p "$STAGE/in"; echo "$size ${path##*/}" > "$RUN/restore"
  if nas_rsync READ --inplace "$(nas_root READ)/$path" "$f"; then
    zstd -dcq < "$f" | incus exec "$GPU_VM" -- docker load -q >/dev/null 2>&1 && image_is "$@" && ok=0
  fi
  rm -f "$RUN/restore" "$f"
  [ $ok = 0 ] || { in_vm docker rmi -f "$image" >/dev/null 2>&1; echo "the copy on the NAS could not be used; downloading instead"; }
  return $ok
}

store_state() { mkdir -p "$RUN"; printf '%s' "$*" > "$RUN/store.state"; echo "$*"; }
start_store() {
  nas_can WRITE || return 0
  systemctl reset-failed "$STORE_UNIT" 2>/dev/null
  systemd-run --quiet --unit="$STORE_UNIT" --collect "$SELF" store-apply
}
stop_store() { systemctl stop "$STORE_UNIT" 2>/dev/null; rm -rf "$RUN/store.state" "$RUN/store.out" "$STAGE/out"; }

# Run by its own transient unit once the workload is up: what the NAS lacks goes there.
store_apply() {
  local w="$LIB/workload.json" m url path sum size blobs out="$STAGE/out" n=0 image ids plat
  blobs=$(ollama_blobs "$w")
  store_state "checking"
  # The image first: another machine would wait longest for it. Only the publisher's is saved.
  image=$(jq -r .image "$w")
  if ids=$(image_ids "$image") && image_is "$image" $ids && path=$(image_path "$image" "${ids%% *}"); then
    if [[ "$(nas_bytes "$path")" =~ ^[0-9]+$ ]]; then n=$((n + 1))
    else
      size=$(in_vm docker image inspect -f '{{.Size}}' "$image" 2>/dev/null)
      room_for "${size:-0}" || { store_state "failed: not enough room on this machine to copy $image"; return 1; }
      rm -rf "$out"; mkdir -p "$out/${path%/*}"
      store_state "preparing"
      # With containerd's image store, `docker save` wants every platform of the image unless told one.
      plat=(); in_vm docker info -f '{{json .DriverStatus}}' 2>/dev/null | grep -q io.containerd.snapshotter && plat=(--platform linux/amd64)
      in_vm docker save "${plat[@]}" "$image" | zstd -q -T0 -3 > "$out/$path" \
        && zstd -tq "$out/$path" || { rm -rf "$out"; store_state "failed: could not export $image from the GPU VM"; return 1; }
      stat -c %s "$out/$path" > "$RUN/store.total"; : > "$RUN/store.out"
      store_state "saving"
      nas_rsync WRITE -rt --omit-dir-times --no-h --outbuf=N --info=progress2 "$out/" "$(nas_root WRITE)/" > "$RUN/store.out" 2> "$RUN/store.err" \
        || { rm -rf "$out"; store_state "failed: $(tail -n 1 "$RUN/store.err" | tr -d '\000-\037' | tail -c 200)"; return 1; }
      rm -rf "$out"; n=$((n + 1))
    fi
  fi
  while read -r sum size path; do
    [ "$(nas_size "$sum")" = "$size" ] && { n=$((n + 1)); continue; }
    in_vm test -s "$path" || continue
    room_for "$size" || { store_state "failed: not enough room on this machine to copy it"; return 1; }
    rm -rf "$out"; mkdir -p "$out/models/blobs"
    store_state "preparing"
    in_vm cat "$path" > "$out/models/blobs/sha256-$sum" && [ "$(sha256sum < "$out/models/blobs/sha256-$sum" | cut -d' ' -f1)" = "$sum" ] \
      || { rm -rf "$out"; store_state "failed: ${path##*/} is not what its publisher has"; return 1; }
    echo "$size" > "$RUN/store.total"; : > "$RUN/store.out"
    store_state "saving"
    nas_rsync WRITE -rt --omit-dir-times --no-h --outbuf=N --info=progress2 "$out/" "$(nas_root WRITE)/" > "$RUN/store.out" 2> "$RUN/store.err" \
      || { rm -rf "$out"; store_state "failed: $(tail -n 1 "$RUN/store.err" | tr -d '\000-\037' | tail -c 200)"; return 1; }
    rm -rf "$out"; n=$((n + 1))
  done < <(
    while read -r m; do ollama_files "$m" | while read -r sum size; do echo "$sum $size $blobs/sha256-$sum"; done; done < <(jq -r '.ollama_models[]' "$w")
    while IFS=$'\t' read -r url path; do url_file "$url" | while read -r sum size; do echo "$sum $size /data/$path"; done; done < <(jq -r '.files[]|[.url,.path]|@tsv' "$w"))
  [ $n -gt 0 ] && store_state "saved" || rm -f "$RUN/store.state"
}
store_status() {
  local state done total
  [ -s "$RUN/store.state" ] || { echo null; return; }
  state=$(head -c 300 "$RUN/store.state")
  [[ "$state" = failed* || "$state" = saved ]] || [[ "$(systemctl is-active "$STORE_UNIT" 2>/dev/null)" = activ* ]] || state="failed: it was interrupted"
  if [ "$state" = saving ]; then
    done=$(tail -c 400 "$RUN/store.out" | tr '\r' '\n' | awk '$1 ~ /^[0-9,]+B?$/ { gsub("[,B]", "", $1); n = $1 } END { print n + 0 }'); total=$(cat "$RUN/store.total")
  fi
  jq -cn --arg s "$state" --argjson d "${done:-0}" --argjson t "${total:-0}" --argjson c "$(cut -d' ' -f1 /proc/uptime)" '{state:$s, file:"store", done:$d, total:$t, clock:$c}'
}

# Every other instance on the host, made by hand or a template: only shown. What they use takes a second
# list, when one of them runs: Incus asks inside every VM for it, and one that stops, hangs or starts
# with a GPU holds that up. Their state never waits for it.
others_status() {  # SLOTS GPU SANDBOX, as in the status
  local others used='[]'
  others=$(jq -c --argjson s "$1" --argjson g "$2" --argjson b "$3" --arg gvm "$GPU_VM" --arg box "$BOX" '
    ([$s[]|"job-" + .name] + [if $g then $gvm else empty end, if ($b.state // "none") != "none" then $box else empty end]) as $shown
    | map(select(.name|IN($shown[])|not)|del(.config)) | sort_by(.status != "Running")' <<<"$INSTANCES") || return
  jq -e 'any(.status == "Running")' <<<"$others" >/dev/null && used=$(incus_list usage 2 '/1.0/instances?recursion=2' '
    map(((.expanded_devices // {} | to_entries[] | select(.value.path == "/").key) // "") as $root
      | {name} + (.state | {mem_used:.memory.usage, mem_total:.memory.total, disk_used:.disk[$root].usage, disk_total:.disk[$root].total}))')
  jq -c --argjson u "$used" 'INDEX($u[]; .name) as $use
    | map(if .status == "Stopped" then . else . + $use[.name] | .memory //= .mem_total | del(.mem_total) end)' <<<"$others"
}

status() {
  local out slot act state since detail unit drain vm gslot workload='null' phase="" psince=0 gpu='null' stats="" dl=null helper=0 box
  [ -f "$SELF" ] && helper=$(sed -n 's/^VERSION=//p' "$SELF" | head -1)
  local slotjson='[]'
  INSTANCES=$(instances)
  gslot=$(gpu_slot)
  for slot in $(all_slots); do
    read -r state since detail <<<"$(slot_activity "$slot")"
    unit=$(systemctl is-active "gh-runner@$slot" 2>/dev/null)
    vm=$(known_state "job-$slot")
    drain=false; draining "$slot" && drain=true
    slotjson=$(jq -c --arg n "$slot" --arg s "$state" --argjson t "${since:-0}" --arg d "$detail" --arg u "$unit" \
      --arg vm "$vm" --argjson dr "$drain" --arg cpu "$(setting "$slot" VM_CPU)" --arg mem "$(setting "$slot" VM_MEMORY)" \
      --arg l "$(setting "$slot" LABELS),$(setting "$slot" EXTRA_LABELS)" --argjson g "$([ "$slot" = "$gslot" ] && echo true || echo false)" \
      '. + [{name:$n, activity:$s, since:$t, detail:$d, unit:$u, vm:$vm, drain:$dr, cpu:$cpu, memory:$mem,
             labels:($l|split(",")|map(select(. != ""))), gpu:$g}]' <<<"$slotjson")
  done
  if [ -n "$gslot" ]; then
    [ -s "$LIB/workload.json" ] && workload=$(jq -c . "$LIB/workload.json" 2>/dev/null || echo null)
    if [ -s "$RUN/gpu.phase" ]; then phase=$(head -c 300 "$RUN/gpu.phase"); psince=$(stat -c %Y "$RUN/gpu.phase"); fi
    vm=$(known_state "$GPU_VM")
    [ "$vm" = RUNNING ] && stats=$(timeout 5 incus exec "$GPU_VM" -- nvidia-smi \
      --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw --format=csv,noheader,nounits </dev/null 2>/dev/null | head -1)
    unit=$(systemctl is-active "$UNIT" 2>/dev/null)
    [ "$vm" = RUNNING ] && [[ "$unit" = activ* ]] && dl=$(download)
    gpu=$(jq -cn --arg slot "$gslot" --arg vm "$vm" --argjson w "$workload" --arg p "$phase" --argjson ps "$psince" \
      --arg u "$unit" --arg st "$stats" --argjson dl "${dl:-null}" --argjson store "$(store_status || echo null)" \
      '{slot:$slot, vm:$vm, workload:$w, phase:$p, phase_since:$ps, switching:($u == "active" or $u == "activating"), download:$dl, store:$store,
        stats:(if $st == "" then null else ($st|split(",")|map(tonumber? // null)|{util:.[0],mem_used:.[1],mem_total:.[2],temp:.[3],watts:.[4]}) end)}')
  fi
  out=$(timeout 4 incus query /1.0/storage-pools/runners/resources 2>/dev/null) || out=null
  box=$(box_status || echo null)
  jq -cn --argjson v "$VERSION" --argjson h "${helper:-0}" --argjson s "$slotjson" --argjson g "$gpu" --argjson net "$(cap_status || echo null)" --argjson pool "${out:-null}" \
    --argjson access "$(access_status || echo null)" --argjson box "$box" --argjson others "$(others_status "$slotjson" "$gpu" "$box" || echo null)" \
    '{version:$v, installed:$h, slots:$s, gpu:$g, net:$net, pool:($pool.space // null), access:$access, sandbox:$box, others:$others}'
}

# GitHub, with the host's own token, exactly as the supervisor uses it.
api() {  # METHOD PATH
  curl -fsS --max-time 30 -X "$1" -H "Authorization: Bearer $(cat "$ETC/token")" \
    -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" "https://api.github.com/$2"
}

pause() {
  local slot=$1 state rest ids id
  if ! draining "$slot"; then
    if per_slot_drain "$slot"; then touch "$ETC/drain-$slot"
    elif [ "$(all_slots | wc -l)" = 1 ]; then touch "$ETC/drain"
    else die "this host's supervisor can only pause all its slots together; update it first"; fi
  fi
  read -r state rest <<<"$(slot_activity "$slot")"
  [ "$state" = idle ] || { echo "pausing after the current job"; return 0; }
  # The slot is registered and would still take one job. GitHub refuses to delete a runner that
  # has a job, so a successful delete means none can arrive; only then is the VM removed.
  # (Not a restart of the unit: that would also stop a cache upload still running behind it.)
  local scope; scope=$(setting "$slot" GH_SCOPE)
  ids=$(api GET "$scope/actions/runners?per_page=100" | jq -r --arg n "$slot" '.runners[]|select(.name==$n)|.id') \
    || { echo "pausing after the next job (GitHub did not answer)"; return 0; }
  [ -n "$ids" ] || { echo "pausing after the current job"; return 0; }
  for id in $ids; do
    api DELETE "$scope/actions/runners/$id" >/dev/null 2>&1 || { echo "pausing after the current job (it has just started one)"; return 0; }
  done
  incus delete -f "job-$slot" >/dev/null 2>&1
  echo "paused"
}

resume() {
  local slot=$1 other need
  if [ "$(gpu_slot)" = "$slot" ] && [ -s "$LIB/workload.json" ]; then
    die "the GPU is in use by $(jq -r .name "$LIB/workload.json"); give it back to the runner instead"
  fi
  if draining "$slot" && [ "$(vm_state "$BOX")" = RUNNING ]; then
    need=$(setting "$slot" VM_MEMORY); need=${need%GiB}
    [[ "$need" =~ ^[0-9]+$ ]] && [ -z "$(vm_state "job-$slot")" ] && [ $(($(box_left) - $(jq .memory "$LIB/sandbox.json"))) -lt "$need" ] \
      && die "not enough memory for $slot while the sandbox runs; stop the sandbox first"
  fi
  if [ -e "$ETC/drain" ]; then   # the whole host was paused: keep the other slots paused
    for other in $(all_slots); do [ "$other" = "$slot" ] || touch "$ETC/drain-$other"; done
    rm -f "$ETC/drain"
  fi
  rm -f "$ETC/drain-$slot"
  echo "resumed"
}

# Restarting a slot's supervisor, to load a new one, without cutting off a job and without changing
# whether the slot takes jobs. A slot that isn't paused is paused for it, and marked so that it is
# resumed afterwards; a slot you paused stays paused. Pausing or resuming it yourself meanwhile wins.
RESTART_UNIT=gh-console-restart
restart() {
  local slot=$1
  if ! draining "$slot"; then
    pause "$slot" >/dev/null || return 1
    mkdir -p "$LIB"; touch "$LIB/restart-resume-$slot"
  fi
  systemctl stop "$RESTART_UNIT@$slot" 2>/dev/null; systemctl reset-failed "$RESTART_UNIT@$slot" 2>/dev/null
  systemd-run --quiet --unit="$RESTART_UNIT@$slot" --collect "$SELF" restart-apply "$slot" || die "could not start the restart"
  if [ -e "$LIB/restart-resume-$slot" ]; then echo "restarting after the current job, then taking jobs again"
  else echo "restarting after the current job; it stays paused"; fi
}
restart_apply() {
  local slot=$1
  while :; do
    draining "$slot" || { rm -f "$LIB/restart-resume-$slot"; echo "$slot was resumed meanwhile; not restarted"; return 0; }
    [ -z "$(vm_state "job-$slot")" ] && [ "$(slot_activity "$slot" | cut -d' ' -f1)" = drained ] && break
    sleep 15
  done
  systemctl restart "gh-runner@$slot" || die "could not restart gh-runner@$slot"
  if [ -e "$LIB/restart-resume-$slot" ]; then rm -f "$LIB/restart-resume-$slot"; resume "$slot" >/dev/null && echo "restarted; taking jobs again"
  else echo "restarted; still paused"; fi
}

phase() { mkdir -p "$RUN"; printf '%s' "$*" > "$RUN/gpu.phase.new"; mv "$RUN/gpu.phase.new" "$RUN/gpu.phase"; echo "$*"; }
fail() { phase "failed: $*"; exit 1; }
start_switch() {
  systemctl stop "$UNIT" 2>/dev/null
  systemctl reset-failed "$UNIT" 2>/dev/null
  systemd-run --quiet --unit="$UNIT" --collect "$SELF" "$1" || die "could not start the GPU switch"
}

gpu_run() {
  local spec
  gpu_slot >/dev/null || die "no slot on this host has a GPU (GPU_PCI)"
  spec=$(head -c 65536 | jq -ce '
    def str: type == "string";
    def model: str and test("^[A-Za-z0-9][A-Za-z0-9._/:-]*$");
    .ollama_create //= [] |
    select((.name|str and test("^[A-Za-z0-9._:+ -]{1,60}$")) and (.image|str and test("^[A-Za-z0-9][A-Za-z0-9._/:@-]{0,250}$"))
      and (.port|type == "number" and . > 1023 and . < 65536 and . == floor)
      and (.container_port|type == "number" and . > 0 and . < 65536 and . == floor)
      and (.volumes|type == "object" and all(to_entries[]; (.key|test("^[A-Za-z0-9][A-Za-z0-9_-]*(/[A-Za-z0-9][A-Za-z0-9_-]*)*$")) and (.value|str and test("^/[^:]*$"))))
      and (.env|type == "object" and all(to_entries[]; (.key|test("^[A-Za-z_][A-Za-z0-9_]*$")) and (.value|str and (test("\n")|not))))
      and (.files|type == "array" and all(.[]; (.url|str and test("^https://[^\\s]+$")) and (.path|str and test("^[A-Za-z0-9][A-Za-z0-9._-]*(/[A-Za-z0-9][A-Za-z0-9._-]*)*$"))))
      and (.ollama_models|type == "array" and all(.[]; model))
      and (.ollama_create|type == "array" and all(.[]; (.model|model) and (.from|model) and (.renderer|model) and (.parser|model) and (.parameters|type == "object"))))
    | {name, image, port, container_port, volumes, env, files, ollama_models, ollama_create}') || die "the workload description is not valid"
  systemctl stop "$UNIT" 2>/dev/null; stop_store
  mkdir -p "$LIB"; chmod 700 "$LIB"
  printf '%s\n' "$spec" > "$LIB/workload.json"
  phase "starting"
  start_switch gpu-apply
}

in_vm() { incus exec "$GPU_VM" -- "$@" </dev/null; }

# Run by the transient unit. Every step checks before it acts, so it can be run again at any time.
gpu_apply() {
  local w="$LIB/workload.json" slot pci golden lan name image port cport i url path args=() m out sum size ids
  rm -f "$RUN/restore"
  [ -s "$w" ] || die "no workload"
  slot=$(gpu_slot) || fail "no slot with a GPU"
  pci=$(setting "$slot" GPU_PCI); golden=$(setting "$slot" GOLDEN)
  name=$(jq -r .name "$w"); image=$(jq -r .image "$w"); port=$(jq -r .port "$w"); cport=$(jq -r .container_port "$w")

  if ! draining "$slot"; then echo "$slot" > "$LIB/paused-slot"; fi
  i=0
  while :; do
    [ $((i++ % 6)) = 0 ] && pause "$slot"     # again now and then: a slot that was starting up is idle later
    [ -z "$(vm_state "job-$slot")" ] && [ "$(slot_activity "$slot" | cut -d' ' -f1)" = drained ] && break
    phase "waiting for $slot to finish its job"
    sleep 5
  done

  if ! incus network show "$GPU_NET" >/dev/null 2>&1; then
    phase "creating the network"
    # Like the job VMs' network, the workload can't open connections to the LAN; unlike it, the
    # LAN can reach the workload (on the one published port).
    incus network create "$GPU_NET" ipv4.address="$GPU_NET_ADDR" ipv4.nat=true ipv6.address=none \
      security.acls=runner-egress security.acls.default.egress.action=allow \
      security.acls.default.ingress.action=allow </dev/null || fail "could not create the network $GPU_NET"
    access_apply gpu reload; [ $? != 1 ] || fail "could not put the GPU VM's network rules in force"
    cap_ensure "$GPU_NET"
  fi
  incus storage volume show runners "$GPU_DATA" >/dev/null 2>&1 \
    || incus storage volume create runners "$GPU_DATA" --type=block size="$GPU_DATA_SIZE" </dev/null || fail "could not create the models volume"
  if [ -z "$(vm_state "$GPU_VM")" ]; then
    phase "creating the GPU VM"
    incus copy "$golden" "$GPU_VM" </dev/null || fail "could not copy $golden"
    incus config device override "$GPU_VM" eth0 network="$GPU_NET" ipv4.address="$GPU_VM_ADDR" \
      && incus config device add "$GPU_VM" data disk pool=runners source="$GPU_DATA" \
      && incus config device add "$GPU_VM" gpu gpu gputype=physical pci="$pci" \
      || { incus delete -f "$GPU_VM"; fail "could not configure the GPU VM"; }
  fi
  if [ "$(vm_state "$GPU_VM")" != RUNNING ]; then
    phase "starting the GPU VM"
    # It replaces the slot's job VM, so it gets the same share of the machine.
    incus config set "$GPU_VM" limits.cpu="$(setting "$slot" VM_CPU)" limits.memory="$(setting "$slot" VM_MEMORY)" boot.autostart=true
    incus start "$GPU_VM" </dev/null || fail "the GPU VM did not start"
  fi
  for i in $(seq 90); do in_vm true 2>/dev/null && break; sleep 2; done
  in_vm true 2>/dev/null || fail "the GPU VM did not come up"

  if ! in_vm test -e /opt/gpu-vm.ready; then
    phase "installing Docker in the GPU VM (first time only)"
    incus exec "$GPU_VM" -- bash -s <<'VM' || fail "could not set up Docker in the GPU VM"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
for _ in $(seq 60); do getent hosts nvidia.github.io >/dev/null && break; sleep 2; done
DEV=/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_incus_data
blkid "$DEV" >/dev/null 2>&1 || mkfs.ext4 -q -L gpu-data -m 0 "$DEV"
mkdir -p /data
grep -q ' /data ' /etc/fstab || echo 'LABEL=gpu-data /data ext4 noatime,discard 0 2' >> /etc/fstab
systemctl daemon-reload
mountpoint -q /data || mount /data
curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | gpg --batch --yes --dearmor -o /usr/share/keyrings/nvidia-container-toolkit.gpg
echo "deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit.gpg] https://nvidia.github.io/libnvidia-container/stable/deb/amd64 /" \
  > /etc/apt/sources.list.d/nvidia-container-toolkit.list
apt-get update -q
apt-get install -y -q docker.io nvidia-container-toolkit
nvidia-ctk runtime configure --runtime=docker
systemctl enable docker
systemctl restart docker
touch /opt/gpu-vm.ready
VM
  fi
  in_vm nvidia-smi -L || fail "the GPU VM does not see the GPU"
  in_vm mountpoint -q /data || fail "the models volume is not mounted in the GPU VM"
  # With systemd in charge of the containers' cgroups, any `systemctl daemon-reload` in the VM (its
  # automatic updates do one) takes the GPU away from a running container, and Ollama goes on on the CPU.
  in_vm grep -q cgroupfs /etc/docker/daemon.json \
    || in_vm bash -c 'jq ".\"exec-opts\" = [\"native.cgroupdriver=cgroupfs\"]" /etc/docker/daemon.json > /etc/docker/daemon.json.new && mv /etc/docker/daemon.json.new /etc/docker/daemon.json && systemctl restart docker' \
    || fail "could not configure Docker in the GPU VM"
  for i in $(seq 30); do in_vm docker info >/dev/null 2>&1 && break; sleep 2; done

  # The publisher's image as it is now: kept if the VM has it, else from the NAS, else downloaded.
  # Without an answer from the registry, `docker pull` decides, as before.
  if ! { ids=$(image_ids "$image") && { image_is "$image" $ids || image_restore "$image" $ids; }; }; then
    phase "downloading $image"
    in_vm docker pull -q "$image" || fail "could not pull $image"
  fi
  in_vm docker rm -f workload >/dev/null 2>&1
  while IFS=$'\t' read -r url path; do
    [ -n "$url" ] || continue
    in_vm test -s "/data/$path" && continue
    read -r sum size < <(url_file "$url") && nas_restore "$sum" "$size" "/data/$path" && continue
    phase "downloading ${path##*/}"
    in_vm mkdir -p "/data/$(dirname "$path")"
    in_vm curl -fsSIL --max-time 20 "$url" 2>/dev/null | tr -d '\r' | sed -nE 's/^content-length: ([0-9]+)$/\1/Ip' | tail -1 > "$RUN/gpu.total"
    in_vm curl -fsSL --retry 5 --retry-delay 5 -C - -o "/data/$path.part" "$url" && in_vm mv "/data/$path.part" "/data/$path" \
      || fail "could not download ${path##*/}"
  done < <(jq -r '.files[]|[.url,.path]|@tsv' "$w")

  phase "starting $name"
  while IFS= read -r m; do args+=(-v "$m"); done < <(jq -r '.volumes|to_entries[]|"/data/\(.key):\(.value)"' "$w")
  while IFS= read -r m; do args+=(-e "$m"); done < <(jq -r '.env|to_entries[]|"\(.key)=\(.value)"' "$w")
  in_vm docker run -d --name workload --restart unless-stopped --gpus all -p "$port:$cport" "${args[@]}" "$image" \
    || fail "the container did not start"
  lan=$(ip -4 route get 1.1.1.1 | sed -nE 's/.* src ([0-9.]+).*/\1/p')
  incus config device remove "$GPU_VM" web >/dev/null 2>&1
  incus config device add "$GPU_VM" web proxy nat=true listen="tcp:$lan:$port" connect="tcp:$GPU_VM_ADDR:$port" \
    || fail "could not publish port $port"
  for i in $(seq 150); do
    in_vm curl -s -o /dev/null --max-time 3 "http://127.0.0.1:$port/" && break
    [ "$(in_vm docker inspect -f '{{.RestartCount}}' workload 2>/dev/null || echo 9)" -lt 3 ] || fail "$name keeps crashing (docker logs workload, in $GPU_VM)"
    [ "$i" = 150 ] && fail "$name does not answer on port $port"
    sleep 2
  done
  while IFS= read -r m; do
    [ -n "$m" ] || continue
    while read -r sum size; do nas_restore "$sum" "$size" "$(ollama_blobs "$w")/sha256-$sum"; done < <(ollama_files "$m")
    phase "downloading the model $m"
    out=$(in_vm docker exec workload ollama pull "$m" 2>&1) || fail "could not pull the model $m: $(tail -n 1 <<<"$out" | tr -d '\000-\037' | tail -c 200)"
  done < <(jq -r '.ollama_models[]' "$w")
  while IFS= read -r m; do
    [ -n "$m" ] || continue
    phase "setting up the model $(jq -r .model <<<"$m")"
    out=$(in_vm curl -sS --fail-with-body --max-time 600 -H 'Content-Type: application/json' -d "$m" "http://127.0.0.1:$port/api/create" 2>&1) \
      || fail "could not set up the model: $(tr -d '\000-\037' <<<"$out" | tail -c 200)"
  done < <(jq -c '.ollama_create // [] | .[] | {model, from, renderer, parser, parameters, stream: false}' "$w")
  phase "ready"
  start_store
}

gpu_release() {
  local slot
  systemctl stop "$UNIT" 2>/dev/null; stop_store
  rm -f "$LIB/workload.json"
  phase "giving the GPU back"
  if [ "$(vm_state "$GPU_VM")" = RUNNING ]; then
    incus stop "$GPU_VM" --timeout 60 </dev/null >/dev/null 2>&1 || incus stop -f "$GPU_VM" </dev/null || fail "the GPU VM did not stop"
  fi
  [ -z "$(vm_state "$GPU_VM")" ] || incus config set "$GPU_VM" boot.autostart=false
  rm -f "$RUN/gpu.phase"
  # Only a slot this paused: one you had paused yourself stays paused.
  if [ -s "$LIB/paused-slot" ]; then
    slot=$(cat "$LIB/paused-slot"); rm -f "$LIB/paused-slot"
    resume "$slot"
  else
    echo "GPU free; the runner slot was already paused and stays so"
  fi
}

case "${1:-}" in
  status) status ;;
  logs)
    if [ "${2:-}" = gpu ]; then journalctl -u "$UNIT" -n 200 -o short-iso --no-pager
    elif [ "${2:-}" = sandbox ]; then journalctl -u "$BOX_UNIT" -n 200 -o short-iso --no-pager
    else need_slot "${2:-}"; journalctl -u "gh-runner@$2" -n 200 -o short-iso --no-pager; fi ;;
  pause) need_slot "${2:-}"; rm -f "$LIB/restart-resume-$2"; pause "$2" ;;   # yours: a restart must not undo it
  resume) need_slot "${2:-}"; rm -f "$LIB/restart-resume-$2"; resume "$2" ;;
  restart) need_slot "${2:-}"; restart "$2" ;;
  restart-apply) need_slot "${2:-}"; restart_apply "$2" ;;
  gpu-run) gpu_run ;;
  gpu-apply) gpu_apply ;;
  store) [ -s "$LIB/workload.json" ] || die "nothing runs on the GPU"; nas_can WRITE || die "this machine may not write to the NAS"; stop_store; start_store && echo "saving to the NAS" ;;
  store-apply) store_apply ;;
  gpu-release) gpu_release ;;
  cap)
    [[ "${2:-}" =~ ^[0-9]{1,4}$ ]] || die "the cap is a number of MB/s, 0 for none"
    mkdir -p "$LIB"; echo "$((10#$2))" > "$LIB/net-cap"
    cap_all || die "could not set the cap"
    echo "internet cap for each VM: $([ "$(cap)" = 0 ] && echo none || echo "$(cap) MB/s")" ;;
  net) net_set "${2:-}" ;;
  net-apply) bad=0; for g in jobs gpu sandbox; do access_apply "$g" reload || bad=1; done; exit $bad ;;
  sandbox-create) box_create ;;
  sandbox-apply) box_apply ;;
  sandbox-start) need_box; [ "$(vm_state "$BOX")" = RUNNING ] || box_start; echo "the sandbox runs" ;;
  sandbox-stop) need_box; incus stop "$BOX" --timeout 20 </dev/null >/dev/null 2>&1 || incus stop -f "$BOX" </dev/null || die "the sandbox did not stop"; echo "the sandbox is stopped" ;;
  sandbox-wipe) need_box; box_wipe ;;
  sandbox-delete)
    box_busy && die "the sandbox is still being made"
    [ -z "$(vm_state "$BOX")" ] || incus delete -f "$BOX" </dev/null || die "the sandbox could not be removed"
    rm -f "$LIB/sandbox-ready" "$RUN/box.phase"; echo "the sandbox is gone; its network rules are kept" ;;
  sandbox-shell) need_box; exec incus exec "$BOX" -t -- su -l ubuntu ;;
  sandbox-put) need_box; exec incus exec "$BOX" -T -- su -l ubuntu -c 'tar -xzf - && echo "copied to the home folder"' ;;
  cap-apply) if [ -n "${2:-}" ]; then cap_apply "$2"; else cap_all; fi ;;
  *) die "usage: console-helper.sh status | cap <MB/s> | cap-apply [bridge] | net <jobs|gpu|sandbox> | net-apply | sandbox-<create|start|stop|wipe|delete|shell|put> | logs <slot>|gpu | pause <slot> | resume <slot> | restart <slot> | gpu-run | gpu-release" ;;
esac
