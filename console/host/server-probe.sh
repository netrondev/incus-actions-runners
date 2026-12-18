# Facts about any Linux machine as key=value lines. Piped into `sh` over SSH; needs no root and
# nothing installed, and changes nothing.
export LC_ALL=C
echo "hostname=$(hostname)"
( . /etc/os-release 2>/dev/null; echo "os=$PRETTY_NAME" )
echo "kernel=$(uname -r)"
echo "uptime=$(cut -d. -f1 /proc/uptime)"
echo "cpus=$(grep -c ^processor /proc/cpuinfo)"
echo "cpu_model=$(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)"
echo "load=$(cut -d' ' -f1 /proc/loadavg)"
sed -nE 's/^MemTotal: +([0-9]+).*/mem_total_kb=\1/p; s/^MemAvailable: +([0-9]+).*/mem_available_kb=\1/p' /proc/meminfo
# As htop counts it: shared memory (which is what VMs run in) is inside the kernel's Cached.
awk '{ m[$1] = $2 } END { shared = m["Shmem:"]; cache = m["Cached:"] + m["SReclaimable:"] + m["Buffers:"] - shared
  print "mem_shared_kb=" shared "\nmem_cache_kb=" cache "\nmem_used_kb=" m["MemTotal:"] - m["MemFree:"] - cache - shared }' /proc/meminfo
echo "clock=$(cut -d' ' -f1 /proc/uptime)"
# Ticks since boot, busy and in all: for the whole machine, then for each core.
awk '/^cpu/ { all = 0; for (i = 2; i <= 9; i++) all += $i; print "ticks=" all - $5 - $6, all }' /proc/stat
net=$(ip -o route get 1.1.1.1 2>/dev/null | sed -nE 's/.* dev ([^ ]+).*/\1/p')
[ -n "$net" ] && [ -r "/sys/class/net/$net/statistics/rx_bytes" ] && {
  echo "net_dev=$net"
  echo "net_rx=$(cat "/sys/class/net/$net/statistics/rx_bytes")"
  echo "net_tx=$(cat "/sys/class/net/$net/statistics/tx_bytes")"
}
disk=/
[ -d /mnt/user ] && disk=/mnt/user
df -kP "$disk" 2>/dev/null | awk 'NR==2 { print "disk_path=" $6 "\ndisk_total_kb=" $2 "\ndisk_used_kb=" $3 }'
lspci 2>/dev/null | grep -E 'VGA|3D controller' | sed -E 's/^[^ ]+ [^:]*: /gpu=/'
command -v docker >/dev/null 2>&1 && docker ps --format 'container={{.Names}}	{{.Status}}' 2>/dev/null
exit 0
