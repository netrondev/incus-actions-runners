//! Facts any Linux machine can give, with nothing installed on it and without root.

use serde_json::{Value, json};

/// `head` names each file it shows, as "==> path <=="; the programs' output is marked in the same way.
pub const COMMAND: &str = "export LC_ALL=C; head -n 1000 /etc/os-release /proc/sys/kernel/hostname /proc/sys/kernel/osrelease /proc/uptime /proc/loadavg /proc/meminfo /proc/stat /proc/net/route /proc/net/dev 2>/dev/null; \
echo '==> model <=='; grep -m1 '^model name' /proc/cpuinfo; echo '==> df <=='; df -kP / /mnt/user 2>/dev/null; \
echo '==> lspci <=='; lspci 2>/dev/null; echo '==> docker <=='; docker ps --format '{{.Names}}\t{{.Status}}' 2>/dev/null; true";

pub fn facts(out: &str) -> Value {
    let part = |name: &str| {
        let title = format!("==> {name} <==");
        out.lines()
            .skip_while(move |l| *l != title)
            .skip(1)
            .take_while(|l| !(l.starts_with("==> ") && l.ends_with(" <==")))
    };
    let first = |name: &str| part(name).next().unwrap_or_default().to_owned();
    let number = |text: &str| text.parse::<f64>().unwrap_or(0.0);
    let after_colon = |line: &str| {
        line.split_once(':')
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default()
    };

    let memory = |name: &str| {
        let line = part("/proc/meminfo").find(|l| l.split(':').next() == Some(name));
        line.and_then(|l| l.split_whitespace().nth(1)?.parse::<i64>().ok())
            .unwrap_or(0)
    };
    // As htop counts it: shared memory (which is what VMs run in) is inside the kernel's Cached.
    let shared = memory("Shmem");
    let cache = memory("Cached") + memory("SReclaimable") + memory("Buffers") - shared;

    // Ticks since boot, busy and in all: for the whole machine, then for each core.
    let ticks: Vec<[f64; 2]> = part("/proc/stat")
        .filter(|l| l.starts_with("cpu"))
        .map(|line| {
            let n: Vec<f64> = line
                .split_whitespace()
                .skip(1)
                .take(8)
                .map(number)
                .collect();
            let all: f64 = n.iter().sum();
            let idle: f64 = n.iter().skip(3).take(2).sum();
            [all - idle, all]
        })
        .collect();

    let clock = number(first("/proc/uptime").split(' ').next().unwrap_or_default());
    let os = part("/etc/os-release")
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned();
    let mut facts = json!({
        "hostname": first("/proc/sys/kernel/hostname"),
        "os": os,
        "kernel": first("/proc/sys/kernel/osrelease"),
        "uptime": clock.floor(),
        "clock": clock,
        "cpus": ticks.len().saturating_sub(1),
        "cpu_model": after_colon(&first("model")),
        "load": number(first("/proc/loadavg").split(' ').next().unwrap_or_default()),
        "mem_total_kb": memory("MemTotal"),
        "mem_available_kb": memory("MemAvailable"),
        "mem_shared_kb": shared,
        "mem_cache_kb": cache,
        "mem_used_kb": memory("MemTotal") - memory("MemFree") - cache - shared,
        "ticks": ticks,
    });
    let mut set = |name: &str, value: Value| facts[name] = value;

    // The network card on the way to the internet: that of the default route, the cheapest if there are more.
    let routes = part("/proc/net/route")
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|r| r.len() > 7 && r[1] == "00000000" && r[7] == "00000000");
    if let Some(route) = routes.min_by_key(|r| r[6].parse::<u64>().unwrap_or(u64::MAX))
        && let Some(counts) =
            part("/proc/net/dev").find_map(|l| l.trim().strip_prefix(route[0])?.strip_prefix(':'))
    {
        let n: Vec<_> = counts.split_whitespace().map(number).collect();
        if let (Some(rx), Some(tx)) = (n.first(), n.get(8)) {
            set("net_dev", json!(route[0]));
            set("net_rx", json!(rx));
            set("net_tx", json!(tx));
        }
    }
    // The last: a NAS has its disks under /mnt/user.
    if let Some(disk) = part("df")
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|d| d.len() == 6 && d[1].parse::<u64>().is_ok())
        .last()
    {
        set("disk_path", json!(disk[5]));
        set("disk_total_kb", json!(number(disk[1])));
        set("disk_used_kb", json!(number(disk[2])));
    }
    let gpus = part("lspci")
        .filter(|l| l.contains("VGA") || l.contains("3D controller"))
        .filter_map(|l| Some(l.split_once(' ')?.1.split_once(": ")?.1));
    set("gpus", gpus.collect());
    let containers = part("docker")
        .map(|l| l.split_once('\t').unwrap_or((l, "")))
        .map(|(name, status)| json!({ "name": name, "status": status }));
    set("containers", containers.collect());
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machines_files_become_facts() {
        let out = "==> /etc/os-release <==\nNAME=x\nPRETTY_NAME=\"Ubuntu 26.04\"\n\n==> /proc/sys/kernel/hostname <==\nbox\n\n==> /proc/uptime <==\n99.5 12.0\n\n\
            ==> /proc/loadavg <==\n0.25 0.1 0.1 1/2 3\n\n==> /proc/meminfo <==\nMemTotal: 100 kB\nMemFree: 10 kB\nBuffers: 5 kB\nCached: 40 kB\nShmem: 20 kB\nSReclaimable: 5 kB\n\n\
            ==> /proc/stat <==\ncpu  10 0 10 70 10 0 0 0 5 0\ncpu0 5 0 5 35 5 0 0 0 0 0\nintr 5\n\n\
            ==> /proc/net/route <==\nIface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\nwl0 00000000 0107A8C0 0003 0 0 600 00000000 0 0 0\neth0 00000000 0107A8C0 0003 0 0 100 00000000 0 0 0\n\n\
            ==> /proc/net/dev <==\nInter-| Receive\n  eth0: 1000 1 0 0 0 0 0 0 2000 1 0 0 0 0 0 0\n==> model <==\nmodel name\t: A CPU\n\
            ==> df <==\nFilesystem 1024-blocks Used Available Capacity Mounted on\n/dev/a 500 100 400 20% /\nshfs 900 300 600 33% /mnt/user\n\
            ==> lspci <==\n00:02.0 VGA compatible controller: Maker Card [Name]\n00:03.0 Audio device: x\n==> docker <==\nweb\tUp 2 days\n";
        let f = facts(out);
        assert_eq!(
            (
                f["hostname"].as_str(),
                f["os"].as_str(),
                f["cpu_model"].as_str()
            ),
            (Some("box"), Some("Ubuntu 26.04"), Some("A CPU"))
        );
        assert_eq!(
            (
                f["cpus"].as_u64(),
                f["uptime"].as_f64(),
                f["ticks"][0].clone()
            ),
            (Some(1), Some(99.0), json!([20.0, 100.0]))
        );
        assert_eq!(
            (f["mem_cache_kb"].as_i64(), f["mem_used_kb"].as_i64()),
            (Some(30), Some(40))
        );
        assert_eq!(
            (
                f["net_dev"].as_str(),
                f["net_rx"].as_f64(),
                f["net_tx"].as_f64()
            ),
            (Some("eth0"), Some(1000.0), Some(2000.0))
        );
        assert_eq!(
            (f["disk_path"].as_str(), f["disk_used_kb"].as_f64()),
            (Some("/mnt/user"), Some(300.0))
        );
        assert_eq!(
            (f["gpus"].clone(), f["containers"][0]["status"].as_str()),
            (json!(["Maker Card [Name]"]), Some("Up 2 days"))
        );
        assert_eq!(facts("")["cpus"], 0);
    }
}
