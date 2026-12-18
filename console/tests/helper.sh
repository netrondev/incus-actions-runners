#!/bin/bash
# Runs host/console-helper.sh against a pretend host: incus, systemctl, journalctl, curl and
# systemd-run are stand-ins that keep their state in a temporary folder. Touches nothing real.
set -uo pipefail
cd "$(dirname "$0")/.."
T=$(mktemp -d); export T
trap 'kill $(cat "$T"/pid-* 2>/dev/null) 2>/dev/null; rm -rf "$T"' EXIT
mkdir -p "$T"/{bin,etc,vms,journal,devices}
export CONSOLE_ETC="$T/etc" CONSOLE_LIB="$T/lib" CONSOLE_RUN="$T/run"
export CONSOLE_LEASES="$T/leases"; mkdir -p "$T/leases/incusbr0"
echo "1797102373 10:66:6a:00:00:01 10.77.0.51 job-a ff:49" > "$T/leases/incusbr0/dnsmasq.leases"
export CONSOLE_NETPY="$PWD/host/console-net.py" CONSOLE_PROXY="$T/proxy" CONSOLE_MEMINFO="$T/meminfo"
echo "MemTotal:   33554432 kB" > "$T/meminfo"
export PATH="$T/bin:$PATH"
failed=0
ok() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
# (Refusals exit non-zero; the checks look at what was said and done.)
H() { bash host/console-helper.sh "$@" 2>&1 || true; }

cat > "$T/bin/systemctl" <<'S'
#!/bin/bash
case "$*" in
  "restart gh-runner@"*) echo "${@: -1}" >> "$T/restarted" ;;
  list-unit*) for f in "$T"/journal/*; do echo "gh-runner@${f##*/}.service loaded active running"; done ;;
  "show -p MainPID"*) cat "$T/pid-$(sed 's/.*@//' <<<"${@: -1}")" ;;
  is-active*gh-runner*) echo active ;;
  is-active*gh-console-proxy*) [ -e "$T/proxy-on" ] && echo active || { echo inactive; exit 3; } ;;
  *gh-console-proxy*) echo "$*" >> "$T/proxy.log"; case "$*" in restart*) [ ! -e "$T/proxy-broken" ] && touch "$T/proxy-on" ;; disable*) rm -f "$T/proxy-on" ;; esac ;;
  *gh-console-gpu*) if [ -e "$T/switching" ]; then echo active; else echo inactive; fi ;;
  is-active*) echo inactive; exit 3 ;;
esac
S
cat > "$T/bin/journalctl" <<'S'
#!/bin/bash
cat "$T/journal/$(sed -E 's/.*gh-runner@([^ ]+) .*/\1/' <<<"$*")"
S
cat > "$T/bin/systemd-run" <<'S'
#!/bin/bash
echo "$*" >> "$T/switches"
S
cat > "$T/bin/curl" <<'S'
#!/bin/bash
case "$*" in
  *"-X GET"*runners*) echo '{"runners":[{"id":1,"name":"a"},{"id":2,"name":"b"}]}' ;;
  *"/v2/u/M-GGUF/manifests/M-4bit.gguf"*) [ -e "$T/model" ] && echo "{\"layers\":[{\"digest\":\"sha256:$(sha256sum < "$T/model" | cut -d" " -f1)\",\"size\":$(stat -c %s "$T/model")},{\"digest\":\"sha256:../../x\",\"size\":99999999999}]}" ;;
  *"-X DELETE"*) [ ! -e "$T/github-busy" ] && echo "${@: -1}" >> "$T/deleted" ;;
  *"-sI "*"https://registry-1.docker.io/v2/"*) [ -e "$T/registry" ] && printf 'HTTP/2 401\r\nwww-authenticate: Bearer realm="https://auth.docker.io/token",service="registry.docker.io"\r\n\r\n' ;;
  *"https://auth.docker.io/token"*"scope=repository:ollama/ollama:pull"*) echo '{"token":"tk"}' ;;
  *"Bearer tk"*"https://registry-1.docker.io/v2/ollama/ollama/manifests/"*)
    [ -e "$T/registry" ] || exit 22
    o=; for ((i = 1; i < $#; i++)); do [ "${!i}" = -o ] && { j=$((i + 1)); o=${!j}; }; done
    case "${@: -1}" in */sha256:*) [ -e "$T/other-manifest" ] && { echo '{"config":{"digest":"sha256:'"$(printf 'f%.0s' {1..64})"'"}}' > "$o"; exit 0; } ;; esac
    case "${@: -1}" in */latest) cp "$T/index.json" "$o" ;; */sha256:$(sha256sum < "$T/manifest.json" | cut -d" " -f1)) cp "$T/manifest.json" "$o" ;; *) exit 22 ;; esac ;;
  *"/v2/"*"/manifests/"*) exit 22 ;;
esac
S
# Deleting a slot's VM makes its supervisor go round, where it sees the drain file.
cat > "$T/bin/incus" <<'S'
#!/bin/bash
echo "$*" >> "$T/incus.log"
[ -e "$T/incus-fail" ] && grep -qF -- "$(cat "$T/incus-fail")" <<<"$*" && exit 1
case "$1 $2" in
  "list ^"*) n=${2#^}; cat "$T/vms/${n%\$}" 2>/dev/null ;;
  "list "*) echo '[]' ;;
  "query /1.0/instances"*) { [ -e "$T/incus-slow" ] || { [ -e "$T/inside-slow" ] && [[ "$2" = *=2 ]]; }; } && sleep 30
    (cd "$T/vms"; for n in *; do [ -f "$n" ] && echo "$n $(cat "$n")"; done) | jq -Rc '[inputs] | map(split(" ")|{name:.[0], status:(.[1]|ascii_downcase), config:{"volatile.eth0.hwaddr":"10:66:6a:00:00:01"}, state:null})' -n 2>/dev/null | jq -c 'map(select(.name))|map(.status |= (.[0:1]|ascii_upcase) + .[1:])' \
      | jq -c --arg q "$2" --argjson mine "$(cat "$T/mine.json" 2>/dev/null || echo '[]')" '. + $mine | if $q|endswith("=2") then . else map(del(.state)) end' ;;
  "query /1.0/networks/"*) cat "$T/nets/${2##*/}.json" ;;
  "query /1.0/network-acls/"*) cat "$T/acls/${2##*/}" ;;
  "query "*) echo '{"space":{"total":100,"used":5}}' ;;
  "delete -f") rm -f "$T/vms/$3"; s=${3#job-}; [ -e "$T/etc/drain-$s" ] || [ -e "$T/etc/drain" ] && echo "200 h s: [$s] draining: no new runner" >> "$T/journal/$s"; true ;;
  "copy "*) echo STOPPED > "$T/vms/$3" ;;
  "start "*) echo RUNNING > "$T/vms/$2" ;;
  "stop -f") echo STOPPED > "$T/vms/$3" ;;
  "stop "*) echo STOPPED > "$T/vms/$2" ;;
  "network show") [ -e "$T/nets/$3.json" ] ;;
  "network create") n=$3; echo '{"config":{}}' > "$T/nets/$n.json"; shift 3; "$0" network set "$n" "$@" ;;
  "network get") jq -r --arg k "$4" '.config[$k] // ""' "$T/nets/$3.json" ;;
  "network set") n=$3; shift 3
    for kv in "$@"; do [[ "$kv" = *.*=* ]] || continue; jq --arg k "${kv%%=*}" --arg v "${kv#*=}" '.config[$k] = $v' "$T/nets/$n.json" > "$T/x" && mv "$T/x" "$T/nets/$n.json"; done
    a=$(jq -r '.config["security.acls"]' "$T/nets/$n.json"); [ "$a" = runner-egress ] || [ -e "$T/acls/$a" ] || { echo "no ACL $a" >&2; exit 1; } ;;
  "network acl") case "$3" in
      show) [ -e "$T/acls/$4" ] ;; create) echo '{"egress":[]}' > "$T/acls/$4" ;; delete) rm "$T/acls/$4" ;;
      edit) grep -lq "\"$4\"" "$T"/nets/*.json && { echo "edited while in use" >> "$T/wrong"; }; cat > "$T/acls/$4" ;; esac ;;
  "init -q") echo STOPPED > "$T/vms/$4" ;;
  "snapshot create") touch "$T/clean" ;;
  "snapshot restore") [ "$(cat "$T/vms/$3")" = STOPPED ] && [ -e "$T/clean" ] ;;
  "exec sandbox") shift 3; [ "$*" = "bash -s" ] && { cat > /dev/null; jq -r '.config["security.acls"]' "$T/nets/sandbr0.json" > "$T/setup-acl"; }; exit 0 ;;
  "exec gpu-vm") shift 3; case "$*" in "test -e /opt/gpu-vm.ready") [ -e "$T/ready" ] ;; "bash -s") cat > /dev/null; touch "$T/ready" ;; "test -s"*) [ -s "$T/vmfs$3" ] ;; "cat "*) cat "$T/vmfs$2" ;; "sh -c"*) mkdir -p "$(dirname "$T/vmfs$5")"; cat > "$T/vmfs$5" ;; "find "*) cat "$T/find" 2>/dev/null ;;
      "docker image inspect -f {{.Id}} "*) [ -s "$T/dimg" ] && echo "sha256:$(cat "$T/dimg")" ;;
      "docker image inspect -f {{.Size}} "*) [ -s "$T/dimg" ] && echo 1000 ;;
      "docker pull "*) echo "pulled" >> "$T/docker.log"; echo "$CFG" > "$T/dimg" ;;
      "docker info "*) [ -e "$T/containerd" ] && echo '[["driver-type","io.containerd.snapshotter.v1"]]' || echo '[["Backing Filesystem","extfs"]]' ;;
      "docker save "*) echo "save $*" >> "$T/docker.log"; [ -s "$T/dimg" ] && echo "IMAGE:$(cat "$T/dimg")" ;;
      "docker load "*) echo "loaded" >> "$T/docker.log"; sed -n 's/^IMAGE://p' > "$T/dimg"; [ -s "$T/dimg" ] ;;
      "docker rmi "*) rm -f "$T/dimg" ;; esac ;;
esac
S
# The kernel's side of the cap is tested with real traffic, not here: this only answers with the rate in $T/tc.
cat > "$T/bin/tc" <<'S'
#!/bin/bash
case "$*" in
  "-batch -") grep -oE "rate [0-9]+bps" | head -1 | tr -dc 0-9 > "$T/tc" ;;
  *"root"*) [ "$2" = del ] && rm -f "$T/tc" ;;
  *"class show"*) [ -s "$T/tc" ] && echo "[{\"class\":\"htb\",\"handle\":\"1:133\",\"rate\":$(cat "$T/tc"),\"stats\":{\"bytes\":777}}]" || echo '[]' ;;
  "filter show"*) echo "mirred (Egress Redirect to device cap-incusbr0)" ;;
esac
exit 0
S
cat > "$T/bin/ip" <<'S'
#!/bin/bash
case "$*" in "link show gpubr0") exit 1 ;; "link show sandbr0") [ -e "$T/nets/sandbr0.json" ] ;; esac
S
cat > "$T/bin/conntrack" <<'S'
#!/bin/bash
echo "$*" >> "$T/cut"
S
cat > "$T/bin/rsync" <<'S'
#!/bin/bash
[ -e "$T/nas-down" ] && { echo "rsync: connection refused" >&2; exit 10; }
a=(); for x in "$@"; do case "$x" in --*|-rt) ;; *) x=${x/#rsync:\/\/r@nas\/ci/$T\/nas}; a+=("${x/#rsync:\/\/p@nas\/ci-publish/$T\/nas}") ;; esac; done
if [ ${#a[@]} = 1 ]; then [ -e "${a[0]}" ] && echo "-rw-r--r-- $(stat -c %s "${a[0]}" | sed -E ':a;s/([0-9])([0-9]{3})($|,)/\1,\2\3/;ta') 2026/01/01 00:00:00 x"
else cp -r "${a[0]%/}$([ -d "${a[0]}" ] && echo /.)" "${a[1]}"; printf '  1000B 50%% 1MB/s\r  2000B 100%% 1MB/s\n'; fi
S
chmod +x "$T"/bin/*

# reset <new|old supervisor> <slot>...
reset() {
  local kind=$1 s; shift
  kill $(cat "$T"/pid-* 2>/dev/null) 2>/dev/null
  rm -rf "$T"/{mine.json,inside-slow,restarted,etc,vms,journal,lib,run,nets,acls,wrong,cut,clean,setup-acl,proxy,proxy-on,proxy-broken,proxy.log,ready,deleted,switches,incus.log,incus-fail,github-busy,dimg,docker.log,registry,containerd} "$T"/pid-*
  mkdir -p "$T"/{etc,vms,journal,nets,acls}
  echo '{"config":{"ipv4.address":"10.77.0.1/24","security.acls":"runner-egress","security.acls.default.egress.action":"allow"}}' > "$T/nets/incusbr0.json"
  printf 'GH_SCOPE=orgs/x\nGOLDEN=base/golden\nLABELS=self-hosted,linux\nVM_CPU=8\nVM_MEMORY=24GiB\n' > "$T/etc/config.env"
  echo secret > "$T/etc/token"
  printf 'EXTRA_LABELS=gpu\nGPU_PCI=0000:01:00.0\n' > "$T/etc/a.env"
  if [ "$kind" = new ]; then echo '# drain-$SLOT'; else echo '# drain'; fi > "$T/supervisor-$kind.sh"
  echo 'sleep 600' >> "$T/supervisor-$kind.sh"
  for s in "$@"; do
    bash "$T/supervisor-$kind.sh" "$s" >/dev/null 2>&1 & echo $! > "$T/pid-$s"
    echo RUNNING > "$T/vms/job-$s"
    echo "100 h s: [$s] listening for a job" > "$T/journal/$s"
  done
  sleep 0.2
}
busy() { echo "150 h s: 2026-01-01 00:00:00Z: Running job: build & test" >> "$T/journal/$1"; touch "$T/github-busy"; }
SPEC='{"name":"Test","description":"x","image":"ollama/ollama:latest","port":11434,"container_port":11434,"volumes":{"ollama":"/root/.ollama"},"env":{"A":"b c"},"files":[{"url":"https://example.com/m.bin","path":"m/m.bin"}],"ollama_models":["hf.co/u/M-GGUF:M-4bit.gguf"],"ollama_create":[{"model":"m","from":"hf.co/u/M-GGUF:M-4bit.gguf","renderer":"qwen4","parser":"qwen4","parameters":{"stop":["<|im_end|>"]}}],"min_vram_gb":1}'

reset new a b
ok "status is JSON with both slots" '[ "$(H status | jq -r "[.slots[]|.name+\":\"+.activity]|join(\" \")")" = "a:idle b:idle" ]'
ok "status never shows the token" '! H status | grep -q secret'
ok "an idle slot pauses at once" '[ "$(H pause a)" = paused ]'
ok "  by leaving GitHub first" 'grep -q "runners/1$" "$T/deleted"'
ok "  and its VM goes" '[ ! -e "$T/vms/job-a" ]'
ok "  while the other slot runs on" '[ -e "$T/vms/job-b" ] && [ ! -e "$T/etc/drain" ]'
ok "resume" '[ "$(H resume a)" = resumed ] && [ ! -e "$T/etc/drain-a" ]'

reset new a b; busy a
ok "a busy slot keeps its job" 'H pause a | grep -q "after the current job" && [ -e "$T/vms/job-a" ] && [ -e "$T/etc/drain-a" ]'
ok "  and the job is named" '[ "$(H status | jq -r ".slots[0].detail")" = "build & test" ]'
reset new a b; touch "$T/github-busy"
ok "a job that arrives while pausing survives" 'H pause a | grep -q "just started" && [ -e "$T/vms/job-a" ]'

reset new a b; touch "$T/etc/drain"
ok "resuming one slot of a paused host leaves the other paused" 'H resume a >/dev/null; [ ! -e "$T/etc/drain" ] && [ -e "$T/etc/drain-b" ] && [ ! -e "$T/etc/drain-a" ]'
reset old a
ok "an old supervisor with one slot uses the host's drain file" 'H pause a >/dev/null; [ -e "$T/etc/drain" ]'
reset old a b
ok "an old supervisor with two slots is refused" 'H pause a | grep -q "update it first" && [ ! -e "$T/etc/drain" ]'
reset new a b; H pause a >/dev/null
ok "restarting a slot you paused keeps it paused" 'H restart a | grep -q "stays paused" && H restart-apply a | grep -q "still paused" && grep -qx gh-runner@a "$T/restarted" && [ -e "$T/etc/drain-a" ]'
rm -f "$T/restarted"
ok "an idle slot that takes jobs is restarted and takes jobs again" 'H restart b | grep -q "taking jobs again" && [ -e "$T/etc/drain-b" ] && H restart-apply b | grep -q "taking jobs again" && grep -qx gh-runner@b "$T/restarted" && [ ! -e "$T/etc/drain-b" ] && [ ! -e "$T/lib/restart-resume-b" ]'
reset new a b; busy a
ok "a busy slot is restarted only after its job" 'H restart a | grep -q "after the current job, then" && [ -e "$T/vms/job-a" ] && [ ! -e "$T/restarted" ]'
ok "  and pausing it yourself meanwhile keeps it paused" 'H pause a >/dev/null; rm "$T/vms/job-a"; echo "300 h s: [a] draining: no new runner" >> "$T/journal/a"; H restart-apply a | grep -q "still paused" && [ -e "$T/etc/drain-a" ]'
reset new a b; H restart a >/dev/null
ok "resuming it yourself meanwhile cancels the restart" 'H resume a >/dev/null; H restart-apply a | grep -q "not restarted" && [ ! -e "$T/restarted" ]'
ok "unknown and odd slot names are refused" 'H pause nope | grep -q "no runner slot" && H pause "a;id" | grep -q "bad slot"'

reset new a b
ok "gpu-run starts the switch" 'H gpu-run <<<"$SPEC"; grep -q gpu-apply "$T/switches"'
for bad in '.image="-v /:/x"' '.port=80' '.env={"A":"x\ny"}' '.volumes={"../etc":"/x"}' '.files[0].path="../../x"' '.files[0].url="file:///etc/passwd"' '.ollama_models=["-x"]' '.ollama_create[0].from="a b"' 'del(.image)'; do
  ok "gpu-run refuses $bad" 'H gpu-run <<<"$(jq -c "$bad" <<<"$SPEC")" | grep -q "not valid"'
done
while IFS= read -r preset; do
  ok "gpu-run takes the preset $(jq -r .name <<<"$preset")" 'H gpu-run <<<"$preset" | grep -vq "not valid"; [ "$(jq -r .name "$T/lib/workload.json")" = "$(jq -r .name <<<"$preset")" ]'
done < <(python3 -c 'import json, sys, tomllib
for w in tomllib.load(open(sys.argv[1], "rb"))["workload"]: print(json.dumps({"volumes": {}, "env": {}, "files": [], "ollama_models": [], "ollama_create": []} | w))' "${CONFIG:-$(dirname "$0")/../config.example.toml}")
H gpu-run <<<"$SPEC" >/dev/null
ok "the switch finishes" 'H gpu-apply >/dev/null; [ "$(cat "$T/run/gpu.phase")" = ready ]'
ok "  with the runner off the card first" '[ ! -e "$T/vms/job-a" ] && [ -e "$T/etc/drain-a" ] && [ "$(grep -n "delete -f job-a" "$T/incus.log" | head -1 | cut -d: -f1)" -lt "$(grep -n "start gpu-vm" "$T/incus.log" | head -1 | cut -d: -f1)" ]'
ok "  and the container as described" 'grep -q -- "docker run .*-p 11434:11434 -v /data/ollama:/root/.ollama -e A=b c ollama/ollama:latest" "$T/incus.log"'
ok "  the model pulled, then given its chat format" 'grep -A99 "ollama pull hf.co/u/M-GGUF:M-4bit.gguf" "$T/incus.log" | grep -q "\"renderer\":\"qwen4\".*\"stop\":\[.*/api/create"'
ok "a workload without ollama_create still runs" 'H gpu-run <<<"$(jq -c "del(.ollama_create)" <<<"$SPEC")" >/dev/null; H gpu-apply >/dev/null; [ "$(cat "$T/run/gpu.phase")" = ready ]'
ok "the slot can't take the GPU back by itself" 'H resume a | grep -q "in use by Test"'
ok "switching again reuses the VM" 'H gpu-apply >/dev/null; [ "$(grep -c "^copy" "$T/incus.log")" = 1 ]'
ok "releasing stops the VM and resumes the slot" 'H gpu-release >/dev/null; [ "$(cat "$T/vms/gpu-vm")" = STOPPED ] && [ ! -e "$T/etc/drain-a" ] && [ ! -e "$T/lib/workload.json" ]'

reset new a b; H pause a >/dev/null; H gpu-run <<<"$SPEC"; H gpu-apply >/dev/null
ok "a slot you paused yourself stays paused after a release" 'H gpu-release >/dev/null; [ -e "$T/etc/drain-a" ]'
reset new a b; H gpu-run <<<"$SPEC"; echo "config device add gpu-vm gpu" > "$T/incus-fail"; H gpu-apply >/dev/null
ok "a half-made GPU VM is reported, not kept" 'grep -q "^failed" "$T/run/gpu.phase" && grep -q "delete -f gpu-vm" "$T/incus.log"'
reset new a b; H gpu-run <<<"$SPEC"; echo "ollama pull" > "$T/incus-fail"; H gpu-apply >/dev/null
ok "a model that can't be pulled is named" 'grep -q "^failed.*could not pull the model hf.co/u/M-GGUF" "$T/run/gpu.phase"'
reset new a b; H gpu-run <<<"$SPEC"; H gpu-apply >/dev/null; touch "$T/switching"
printf '5.0 2000 4096000 sha256-ab-partial\n4.0 1 1 old.part\n' > "$T/find"
ok "status shows how far a model is" 'H status | jq -e ".gpu.download|[.file,.done,.total] == [\"sha256-ab-partial\",1024000,4096000]"'
echo '5.0 8 700 m.bin.part' > "$T/find"; echo 1000 > "$T/run/gpu.total"
ok "  and a file" 'H status | jq -e ".gpu.download|[.done,.total] == [700,1000]"'
rm "$T/find"
ok "  and nothing when nothing downloads" 'H status | jq -e ".gpu.download == null"'
rm "$T/switching"
reset new a; rm -f "$T/tc"
ok "a cap that is not set shows as not in force" 'H status | jq -e ".net|[.cap,.in_force] == [5,false]"'
ok "the default cap" 'H cap-apply; H status | jq -e ".net|[.cap,.in_force,.vms[0].name,.vms[0].down] == [5,true,\"job-a\",777]"'
ok "another cap" 'H cap 12 | grep -q "12 MB/s" && H status | jq -e ".net|[.cap,.in_force] == [12,true]"'
ok "no cap" 'H cap 0 | grep -q none && H status | jq -e ".net|[.cap,.in_force] == [0,true]"'
ok "odd caps are refused" 'H cap "5;id" | grep -q "a number" && H cap | grep -q "a number"'
reset new a; rm -rf "$T/vmfs" "$T/nas"; mkdir -p "$T/nas"; head -c 60000000 /dev/urandom > "$T/model"; SUM=$(sha256sum < "$T/model" | cut -d' ' -f1)
export CONSOLE_STAGE="$T/stage" CONSOLE_SPARE=1000000; B="/data/ollama/models/blobs/sha256-$SUM"
H gpu-run <<<"$SPEC"; H gpu-apply >/dev/null
ok "without a NAS the model is downloaded and nothing is saved" '! grep -q store-apply "$T/switches" && H store | grep -q "may not write"'
printf 'CACHE_SHARE_READ=rsync://r@nas/ci/caches\nCACHE_SHARE_WRITE=rsync://p@nas/ci-publish/caches\n' > "$T/etc/cache.env"
H gpu-apply >/dev/null
ok "saving starts once the workload is up" 'grep -q store-apply "$T/switches" && [ "$(cat "$T/run/gpu.phase")" = ready ]'
mkdir -p "$T/vmfs$(dirname "$B")"; echo "not the model" > "$T/vmfs$B"
ok "a file that is not its publisher's is never saved" 'H store-apply > "$T/out.txt"; grep -q "failed.*not what its publisher has" "$T/out.txt" && [ ! -e "$T/nas/models" ]'
cp "$T/model" "$T/vmfs$B"
ok "the model is saved on the NAS" 'H store-apply >/dev/null; cmp -s "$T/model" "$T/nas/models/blobs/sha256-$SUM" && H status | jq -e ".gpu.store.state == \"saved\""'
printf saving > "$T/run/store.state"; printf '   1000B 25%% 1MB/s\r   2,000B 50%% 1MB/s' > "$T/run/store.out"; echo 4000 > "$T/run/store.total"; touch "$T/switching"
sed -i 's/\*gh-console-gpu\*)/*gh-console-gpu*|*gh-console-store*)/' "$T/bin/systemctl"
ok "  showing how far it is" 'H status | jq -e ".gpu.store|[.state,.done,.total] == [\"saving\",2000,4000]"'
rm "$T/switching"; printf saved > "$T/run/store.state"
ok "  leaving nothing behind" '[ -z "$(find "$T/stage" -type f)" ]'
rm "$T/vmfs$B"
ok "another machine gets it from there" 'H gpu-apply > "$T/out.txt"; grep -q "from the NAS" "$T/out.txt" && cmp -s "$T/model" "$T/vmfs$B" && [ ! -e "$T/run/restore" ] && [ -z "$(find "$T/stage" -type f)" ]'
rm "$T/vmfs$B"; printf X | dd of="$T/nas/models/blobs/sha256-$SUM" conv=notrunc 2>/dev/null
ok "a damaged copy is not used" 'H gpu-apply > "$T/out.txt"; grep -q "downloading instead" "$T/out.txt" && [ ! -e "$T/vmfs$B" ] && [ "$(cat "$T/run/gpu.phase")" = ready ]'
touch "$T/nas-down"
ok "a NAS that is off does not stop the switch" 'H gpu-apply >/dev/null; [ "$(cat "$T/run/gpu.phase")" = ready ]'
rm "$T/nas-down"
# The workload's image on the NAS.
eval "$(sed -n '/^image_parts()/,/^}/p' host/console-helper.sh)"
ok "image names are read as Docker reads them" '[ "$(image_parts ollama/ollama)" = "docker.io ollama/ollama latest" ] && [ "$(image_parts ubuntu:26.04)" = "docker.io library/ubuntu 26.04" ] \
  && [ "$(image_parts ghcr.io/docling-project/docling-serve-cu13:v1.9.0)" = "ghcr.io docling-project/docling-serve-cu13 v1.9.0" ] \
  && [ "$(image_parts "localhost:5000/a/b:t@sha256:$(printf %064d 0)")" = "localhost:5000 a/b sha256:$(printf %064d 0)" ]'
ok "  and odd ones refused" '! image_parts "a/../../x:t" && ! image_parts "ghcr.io/a/b:-x"'
reset new a; rm -rf "$T/vmfs" "$T/nas" "$T/model"; mkdir -p "$T/nas"
printf 'CACHE_SHARE_READ=rsync://r@nas/ci/caches\nCACHE_SHARE_WRITE=rsync://p@nas/ci-publish/caches\n' > "$T/etc/cache.env"
export CFG=$(printf 'c%.0s' {1..64})
echo "{\"config\":{\"digest\":\"sha256:$CFG\"},\"layers\":[]}" > "$T/manifest.json"; P=$(sha256sum < "$T/manifest.json" | cut -d' ' -f1)
echo "{\"manifests\":[{\"digest\":\"sha256:$(printf 'a%.0s' {1..64})\",\"platform\":{\"os\":\"linux\",\"architecture\":\"arm64\"}},{\"digest\":\"sha256:$P\",\"platform\":{\"os\":\"linux\",\"architecture\":\"amd64\"}}]}" > "$T/index.json"
D=$(sha256sum < "$T/index.json" | cut -d' ' -f1); IMG="$T/nas/images/docker.io/ollama/ollama/sha256-$D.tar.zst"
H gpu-run <<<"$SPEC"; H gpu-apply >/dev/null
ok "without an answer from the registry the image is pulled, as before" 'grep -q pulled "$T/docker.log" && [ "$(cat "$T/run/gpu.phase")" = ready ]'
ok "  and not saved" 'H store-apply >/dev/null; [ ! -e "$T/nas/images" ]'
touch "$T/registry"; rm "$T/dimg" "$T/docker.log"
ok "a new image is pulled" 'H gpu-apply >/dev/null; grep -q pulled "$T/docker.log" && [ "$(cat "$T/run/gpu.phase")" = ready ]'
ok "  and saved on the NAS under its publisher's digest" 'H store-apply >/dev/null; [ "$(zstd -dcq < "$IMG")" = "IMAGE:$CFG" ] && H status | jq -e ".gpu.store.state == \"saved\""'
ok "  leaving nothing behind" '[ -z "$(find "$T/stage" -type f)" ]'
ok "  with all its platforms on the classic image store" 'grep -q "^save docker save ollama/ollama:latest$" "$T/docker.log"'
touch "$T/containerd"; rm "$IMG"; H store-apply >/dev/null
ok "  and only its own with containerd's" 'grep -q "^save docker save --platform linux/amd64 ollama/ollama:latest$" "$T/docker.log"'
rm "$T/containerd"; : > "$T/docker.log"
ok "the image the VM has is kept" 'H gpu-apply >/dev/null; [ ! -s "$T/docker.log" ] && [ "$(cat "$T/run/gpu.phase")" = ready ]'
ok "  and saved only once" 'H store-apply >/dev/null; [ ! -s "$T/docker.log" ]'
rm "$T/dimg"
ok "another machine gets it from the NAS" 'H gpu-apply > "$T/out.txt"; grep -q "ollama/ollama:latest from the NAS" "$T/out.txt" && grep -q loaded "$T/docker.log" && ! grep -q pulled "$T/docker.log" && [ "$(cat "$T/dimg")" = "$CFG" ]'
ok "  leaving nothing behind" '[ ! -e "$T/run/restore" ] && [ -z "$(find "$T/stage" -type f)" ]'
echo "$P" > "$T/dimg"
ok "an image whose ID is the publisher's amd64 manifest counts as its own" ': > "$T/docker.log"; H gpu-apply >/dev/null; [ ! -s "$T/docker.log" ]'
echo IMAGE:$(printf 'e%.0s' {1..64}) | zstd -q > "$IMG"; rm "$T/dimg"
ok "an image that is not the publisher's is thrown away, and the real one pulled" 'H gpu-apply > "$T/out.txt"; grep -q "downloading instead" "$T/out.txt" && grep -q pulled "$T/docker.log" && [ "$(cat "$T/dimg")" = "$CFG" ] && [ "$(cat "$T/run/gpu.phase")" = ready ]'
zstd -dcq < "$IMG" >/dev/null && echo "IMAGE:$CFG" | zstd -qf -o "$IMG"; rm "$T/dimg"; : > "$T/docker.log"; touch "$T/other-manifest"
ok "a manifest that is not the one the index names is not trusted" 'H gpu-apply > "$T/out.txt"; ! grep -q "from the NAS" "$T/out.txt" && grep -q pulled "$T/docker.log"'
rm "$T/other-manifest"
echo "{\"manifests\":[]}" > "$T/index.json"; rm "$T/dimg"; : > "$T/docker.log"
ok "an image without a linux/amd64 manifest is pulled" 'H gpu-apply >/dev/null; grep -q pulled "$T/docker.log"'
reset new a; H status >/dev/null; touch "$T/incus-slow"; START=$SECONDS
ok "status does not wait for a VM that is starting" 'H status | jq -e ".slots[0].vm == \"RUNNING\" and .net.vms[0].name == \"job-a\"" && [ $((SECONDS - START)) -lt 12 ]'
rm "$T/incus-slow"

# --- The other instances ---
others() { H status | jq -e ".others|$1"; }
reset new a b; mkdir "$T/lib"; touch "$T/lib/sandbox-ready"; echo RUNNING > "$T/vms/sandbox"; echo STOPPED > "$T/vms/gpu-vm"
ok "VMs that have a row of their own are not listed again" 'others ". == []"'
ok "  and for them nothing is asked inside the VMs" '! grep -q "recursion=2" "$T/incus.log"'
cat > "$T/mine.json" <<'J'
[{"name":"base", "type":"virtual-machine", "status":"Stopped", "expanded_config":{"limits.cpu":"32", "limits.memory":"28GiB"}, "state":{"memory":{"usage":0, "total":0}, "disk":null}},
 {"name":"box", "type":"container", "status":"Frozen", "expanded_config":{}, "state":{"memory":{"usage":5, "total":33}, "disk":{"root":{"usage":1, "total":0}}}},
 {"name":"dev", "type":"virtual-machine", "status":"Running", "last_used_at":"2026-12-15T07:47:59.981692743Z", "config":{"volatile.eth0.hwaddr":"10:66:6a:00:00:02", "environment.KEY":"secret"},
  "expanded_config":{"limits.cpu":"0-5,8,9", "limits.memory":"24GiB", "environment.KEY":"secret"}, "expanded_devices":{"data":{"path":"/data"}, "main":{"path":"/"}},
  "state":{"memory":{"usage":6000, "total":25000}, "disk":{"data":{"usage":1, "total":4}, "main":{"usage":7, "total":60}}}},
 {"name":"small", "type":"virtual-machine", "status":"Ready", "expanded_config":{}, "state":{"memory":{"usage":0, "total":0}, "disk":null}}]
J
ok "all others are, the running ones first" 'others "map([.name, .status]|join(\" \")) == [\"dev Running\",\"small Running\",\"base Stopped\",\"box Frozen\"]"'
ok "  with their size and what they use" 'others ".[0]|[.cpu,.memory,.mem_used,.disk_used,.disk_total,.since] == [8,25769803776,6000,7,60,\"2026-12-15T07:47:59.981692743Z\"]"'
ok "  a VM without limits has Incus's, a container what it sees" 'others "(.[1]|[.cpu,.memory]) == [1,1073741824] and (.[3]|[.type,.cpu,.memory]) == [\"container\",null,33]"'
ok "  and nothing else of their settings" '! H status | grep -q secret'
mkdir -p "$T/leases/mybr0"; echo "1797102373 10:66:6a:00:00:02 10.99.0.51 dev ff:49" > "$T/leases/mybr0/dnsmasq.leases"; H cap-apply
ok "one on a network without a cap has no internet use, not that of another VM" 'H status | jq -e "[.net.vms[]|select(.name == \"dev\")] == []"'
echo "1797102373 10:66:6a:00:00:02 10.77.0.51 dev ff:49" >> "$T/leases/incusbr0/dnsmasq.leases"
ok "  and on the runners' network it has" 'H status | jq -e ".net.vms[]|select(.name == \"dev\").down == 777"'
touch "$T/inside-slow"; jq -c 'map(if .name == "base" then .status = "Running" else . end)' "$T/mine.json" > "$T/x" && mv "$T/x" "$T/mine.json"; START=$SECONDS
ok "a VM that does not answer holds up no state, only what they use" 'others "(.[0]|[.name,.status,.mem_used]) == [\"base\",\"Running\",0] and (.[1]|[.name,.mem_used]) == [\"dev\",6000]" && [ $((SECONDS - START)) -lt 8 ]'
rm "$T/lib/sandbox-ready" "$T/inside-slow"; echo RUNNING > "$T/vms/job-gone"
ok "one only named like the console's is listed too" 'others "map(.name)|index(\"sandbox\") and index(\"job-gone\")"'

# --- What VMs may reach ---
reset new a
set_net() { H net "$1" <<<"$2"; }
conf() { jq -r --arg k "$2" '.config[$k] // ""' "$T/nets/$1.json"; }
of() { H status | jq -c ".access[]|select(.group == \"$1\")"; }
ok "jobs start with the internet and not the LAN" 'of jobs | jq -e ".mode == \"internet\" and .allow == [] and .in_force"'
set_net jobs '{"mode":"internet","allow":[{"to":"192.168.1.5","port":"8080","note":"my pc"}]}' >/dev/null
ok "a LAN address can be let through" 'of jobs | jq -e ".allow[0].note == \"my pc\" and .in_force" && [ "$(conf incusbr0 security.acls)" = console-jobs-a ] && [ "$(conf incusbr0 security.acls.default.egress.action)" = allow ]'
ok "  without cutting what is running" '[ ! -e "$T/cut" ] && [ ! -e "$T/proxy-on" ]'
ok "  and the rest of the LAN stays shut" 'jq -e "[.egress[]|.action]|unique == [\"reject\"]" "$T/acls/console-jobs-a"'
set_net jobs '{"mode":"only","allow":[{"to":"github.com"},{"to":"*.github.com"}]}' >/dev/null
ok "only listed sites" 'of jobs | jq -e ".mode == \"only\" and .in_force" && [ "$(conf incusbr0 security.acls.default.egress.action)" = reject ] && grep -q "str github.com" "$T/proxy/proxy.cfg" && grep -q "end .github.com" "$T/proxy/proxy.cfg" && [ -e "$T/proxy-on" ]'
ok "  under the other ACL name, never half changed" '[ "$(conf incusbr0 security.acls)" = console-jobs-b ] && [ ! -e "$T/acls/console-jobs-a" ] && [ ! -e "$T/wrong" ]'
ok "  no name is asked outside" 'conf incusbr0 raw.dnsmasq | grep -qx "address=/#/198.18.0.1"'
ok "  and what was connected is cut" 'grep -q -- "-D -s 10.77.0.0/24" "$T/cut"'
rm "$T/cut"; : > "$T/proxy.log"
set_net jobs '{"mode":"only","allow":[{"to":"github.com"},{"to":"*.github.com"},{"to":"crates.io"}]}' >/dev/null
ok "adding a site cuts nothing" '[ ! -e "$T/cut" ] && grep -q "^reload" "$T/proxy.log" && ! grep -q "^restart" "$T/proxy.log"'
jq '.config["security.acls.default.egress.action"] = "allow"' "$T/nets/incusbr0.json" > "$T/x" && mv "$T/x" "$T/nets/incusbr0.json"
ok "rules changed behind our back are noticed" 'of jobs | jq -e ".in_force == false"'
ok "  and put back" 'H net-apply; of jobs | jq -e ".in_force"'
before=$(cat "$T/lib/net-jobs.json")
for bad in '{"mode":"open"}' '{"mode":"only","allow":[{"to":"x.com; reboot"}]}' '{"mode":"only","allow":[{"to":"0.0.0.0/0"}]}' '{"mode":"only","allow":[{"to":"1.2.3.4","port":"0"}]}' 'nonsense'; do
  ok "refused: ${bad:0:60}" '[ -n "$(set_net jobs "$bad")" ] && [ "$(cat "$T/lib/net-jobs.json")" = "$before" ]'
done
ok "a group that is none is refused" 'set_net "../x" "{\"mode\":\"only\"}" | grep -q "the groups are"'
touch "$T/proxy-broken"; rm "$T/proxy-on"
ok "a proxy that does not start is said, and the rules hold" 'set_net jobs "{\"mode\":\"only\",\"allow\":[]}" | grep -q "proxy does not run" && [ "$(conf incusbr0 security.acls.default.egress.action)" = reject ]'
rm "$T/proxy-broken"
set_net jobs '{"mode":"internet","allow":[]}' >/dev/null
ok "back to the start: the ACL of the host setup, no proxy" '[ "$(conf incusbr0 security.acls)" = runner-egress ] && [ -z "$(conf incusbr0 raw.dnsmasq)" ] && [ ! -e "$T/proxy-on" ] && [ -z "$(ls "$T/acls")" ]'
set_net gpu '{"mode":"only","allow":[]}' >/dev/null
ok "rules of a bridge to come are kept" '[ -s "$T/lib/net-gpu.json" ]'

# --- The sandbox ---
reset new a
ok "no sandbox yet; it would reach nothing" 'H status | jq -e ".sandbox.state == \"none\" and (.access[]|select(.group == \"sandbox\")|.mode == \"only\" and .allow == [])"'
ok "nothing to start or wipe" 'H sandbox-wipe | grep -q "there is no sandbox" && H sandbox-start | grep -q "there is no sandbox"'
ok "too little memory is said" 'H sandbox-create <<<"{\"cpu\":1,\"memory\":64}" | grep -q "not enough memory"'
ok "odd sizes are refused" 'H sandbox-create <<<"{\"cpu\":\"1;x\",\"memory\":4}" | grep -q "give it 1 to"'
ok "a runner between jobs keeps its memory" 'rm "$T/vms/job-a"; H sandbox-create <<<"{\"cpu\":1,\"memory\":8}" | grep -q "leave 6 GB"'
echo RUNNING > "$T/vms/job-a"
H sandbox-create <<<'{"cpu":1,"memory":4}' >/dev/null
ok "making it runs on its own" 'grep -q sandbox-apply "$T/switches"'
H sandbox-apply >/dev/null
ok "it is made, closed and running" 'H status | jq -e "(.sandbox|.state == \"running\" and .phase == \"ready\" and .memory == 4) and (.access[]|select(.group == \"sandbox\")|.in_force and .mode == \"only\")" && [ "$(conf sandbr0 security.acls.default.egress.action)" = reject ]'
ok "  it had the internet, not the LAN, for its setup only" '[ "$(cat "$T/setup-acl")" = runner-egress ] && [ -e "$T/clean" ]'
ok "wiping puts the clean copy back and starts it" 'H sandbox-wipe | grep -q "as new" && [ "$(cat "$T/vms/sandbox")" = RUNNING ]'
rm -f "$T/vms/job-a"; touch "$T/etc/drain-a"
echo '{"cpu":1,"memory":8}' > "$T/lib/sandbox.json"
ok "a runner that would not fit beside it is not resumed" 'H resume a | grep -q "stop the sandbox first" && [ -e "$T/etc/drain-a" ]'
echo '{"cpu":1,"memory":4}' > "$T/lib/sandbox.json"
H sandbox-stop >/dev/null
ok "  and is once it is stopped" 'H resume a | grep -q resumed'
ok "wiping a stopped one leaves it stopped" 'H sandbox-wipe | grep -q "as new" && [ "$(cat "$T/vms/sandbox")" = STOPPED ]'
echo "network set" > "$T/incus-fail"; jq '.config["security.acls.default.egress.action"] = "allow"' "$T/nets/sandbr0.json" > "$T/x" && mv "$T/x" "$T/nets/sandbr0.json"
ok "it never starts without its rules" 'H sandbox-start | grep -q "not started" && [ "$(cat "$T/vms/sandbox")" = STOPPED ]'
rm "$T/incus-fail"
ok "it starts once they hold" 'H sandbox-start | grep -q "runs" && [ "$(conf sandbr0 security.acls.default.egress.action)" = reject ]'
H sandbox-delete >/dev/null
ok "it can be removed" '[ ! -e "$T/vms/sandbox" ] && H status | jq -e ".sandbox.state == \"none\" and .sandbox.phase == \"\""'
echo "exec sandbox -- bash" > "$T/incus-fail"; H sandbox-create <<<'{"cpu":1,"memory":4}' >/dev/null; H sandbox-apply >/dev/null
ok "a setup that fails leaves no VM and a closed network" '[ ! -e "$T/vms/sandbox" ] && [ "$(conf sandbr0 security.acls.default.egress.action)" = reject ] && H status | jq -e ".sandbox.state == \"none\" and (.sandbox.phase|startswith(\"failed\"))"'
exit $failed
