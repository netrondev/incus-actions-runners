//! VMs and containers the console did not make, such as one made by hand for a test. The page can stop and
//! delete them, but never one of the console's own (those have their own buttons), and never delete the
//! instance the runners are copied from. Their CPU use is read here too, from outside them.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use crate::{
    agents, cmd, gpu,
    host::{Settings, State, plain_name, read_json, read_text, write},
    sandbox,
    sys::Host,
};

/// Clock ticks a second in /proc (USER_HZ): 100 on every Linux machine.
const HZ: f64 = 100.0;

impl Host {
    /// Whether the console made it: a slot's job VM, the GPU VM, the sandbox or an AI session's VM.
    pub fn ours(&self, name: &str, slots: &[String], gpu: bool) -> bool {
        let job = name
            .strip_prefix("job-")
            .is_some_and(|s| slots.iter().any(|slot| slot == s));
        job || (gpu && name == gpu::VM)
            || (name == sandbox::VM && self.sandbox_status()["state"] != "none")
            || name.starts_with(agents::PREFIX)
    }

    /// The instances runner VMs are copied from: `GOLDEN`, such as "base/golden", names "base".
    pub fn templates(&self, slots: &[String]) -> BTreeSet<String> {
        let shared = Settings::parse(&read_text(&self.paths.etc.join("config.env")));
        slots
            .iter()
            .map(|slot| self.settings(slot))
            .chain([shared])
            .filter_map(|set| {
                let golden = set.get("GOLDEN");
                let name = golden.split('/').next().unwrap_or_default();
                (!name.is_empty()).then(|| name.to_owned())
            })
            .collect()
    }

    /// One the page may stop or delete, and its state.
    fn other(&self, name: &str, slots: &[String]) -> Result<State> {
        ensure!(plain_name(name), "not a proper name: {name:?}");
        if self.ours(name, slots, self.gpu_slot().is_some()) {
            bail!("{name} is one of the console's own VMs: use its own buttons");
        }
        self.vm(name)
            .ok_or_else(|| anyhow!("there is no VM or container named {name} on this machine"))
    }

    pub fn other_stop(&self, name: &str) -> Result<String> {
        if self.other(name, &self.slots())? != State::Stopped {
            self.vm_stop(name, 30)?;
        }
        Ok(format!("{name} is stopped"))
    }

    /// For good, with its snapshots.
    pub fn other_delete(&self, name: &str) -> Result<String> {
        let slots = self.slots();
        self.other(name, &slots)?;
        ensure!(
            !self.templates(&slots).contains(name),
            "{name} is what the runner VMs are copied from, so it is not deleted from the console"
        );
        self.must(
            &cmd!["incus", "delete", "-f", name],
            &format!("{name} could not be deleted"),
        )?;
        Ok(format!("{name} is deleted"))
    }
}

impl Host {
    /// CPU time it used, as /proc/stat gives a machine's: `[busy, all]` clock ticks for all its CPUs, then
    /// for each. Each vCPU of a VM is a thread of its QEMU. A container, or a VM whose threads can't be
    /// told apart, has only what Incus counts for all of it (`incus_ns`). Null when there is nothing.
    pub fn cpu_ticks(&self, name: &str, cpus: u64, incus_ns: Option<f64>) -> Value {
        let uptime = read_text(&self.paths.proc.join("uptime"));
        let Some(clock) = uptime
            .split_whitespace()
            .next()
            .and_then(|t| t.parse::<f64>().ok())
        else {
            return Value::Null;
        };
        let all = clock * HZ;
        let cores = self.vcpus(name);
        if !cores.is_empty() {
            let mut ticks = vec![json!([cores.iter().sum::<f64>(), all * cores.len() as f64])];
            ticks.extend(cores.iter().map(|busy| json!([busy, all])));
            return json!({ "clock": clock, "ticks": ticks });
        }
        match incus_ns {
            Some(ns) if cpus > 0 => {
                json!({ "clock": clock, "ticks": [[ns / 1e9 * HZ, all * cpus as f64]] })
            }
            _ => Value::Null,
        }
    }

    /// The busy ticks of each vCPU of a running VM, in their order. A vCPU thread waits in an ioctl on its
    /// own `kvm-vcpu:<n>` file. One busy outside KVM at that moment is not seen, so the threads found are
    /// remembered for as long as that QEMU runs.
    fn vcpus(&self, name: &str) -> Vec<f64> {
        let pid = read_text(&self.paths.incus.join(name).join("qemu.pid"))
            .trim()
            .to_owned();
        if pid.parse::<u32>().is_err() {
            return Vec::new();
        }
        let process = self.paths.proc.join(&pid);
        let Ok(tasks) = fs::read_dir(process.join("task")) else {
            return Vec::new();
        };
        let file = self.paths.run.join("vcpus").join(format!("{name}.json"));
        let known: BTreeMap<String, u64> = read_json(&file)
            .filter(|k| k["pid"] == pid.as_str())
            .and_then(|k| serde_json::from_value(k["threads"].clone()).ok())
            .unwrap_or_default();
        let (mut found, mut busiest) = (BTreeMap::new(), BTreeMap::<u64, f64>::new());
        for task in tasks.flatten() {
            let tid = task.file_name().to_string_lossy().into_owned();
            let Some(cpu) = known
                .get(&tid)
                .copied()
                .or_else(|| vcpu_of(&process, &task.path()))
            else {
                continue;
            };
            found.insert(tid, cpu);
            // A thread that only once waited on that file, such as one parked for a vCPU yet to come, used none.
            let busy = busiest.entry(cpu).or_default();
            *busy = busy.max(thread_ticks(&task.path()));
        }
        if found != known {
            let _ = write(&file, json!({ "pid": pid, "threads": found }).to_string());
        }
        busiest.into_values().collect()
    }
}

/// The vCPU a QEMU thread runs, if it is in ioctl (16 on x86-64) on a vCPU's file now.
fn vcpu_of(process: &Path, task: &Path) -> Option<u64> {
    let call = fs::read_to_string(task.join("syscall")).ok()?;
    let mut words = call.split_whitespace();
    if words.next()? != "16" {
        return None;
    }
    let fd = u64::from_str_radix(words.next()?.trim_start_matches("0x"), 16).ok()?;
    let link = fs::read_link(process.join("fd").join(fd.to_string())).ok()?;
    link.to_str()?
        .strip_prefix("anon_inode:kvm-vcpu:")?
        .parse()
        .ok()
}

/// User and system time of a thread, in clock ticks: fields 14 and 15 of its stat, after the name.
fn thread_ticks(task: &Path) -> f64 {
    let stat = fs::read_to_string(task.join("stat")).unwrap_or_default();
    let after = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
    let field = |n| {
        after
            .split_whitespace()
            .nth(n)
            .and_then(|t| t.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    field(11) + field(12)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use serde_json::json;

    use crate::fake::{Pretend, Vm};

    /// A QEMU with a thread for each vCPU given (its number, busy ticks, whether it is in KVM now), and one
    /// other thread, with a file of each kind open.
    fn qemu(host: &Pretend, name: &str, pid: u32, vcpus: &[(u64, u64, bool)]) {
        let run = host.paths.incus.join(name);
        fs::create_dir_all(&run).expect("a folder");
        fs::write(run.join("qemu.pid"), format!("{pid}\n")).expect("the pid");
        let process = host.paths.proc.join(pid.to_string());
        let _ = fs::remove_dir_all(&process);
        fs::create_dir_all(process.join("fd")).expect("a folder");
        symlink("/dev/vhost-net", process.join("fd/9")).expect("a link");
        let thread = |tid: u32, call: &str, ticks: u64| {
            let task = process.join("task").join(tid.to_string());
            fs::create_dir_all(&task).expect("a folder");
            fs::write(task.join("syscall"), call).expect("syscall");
            let stat = format!(
                "{tid} (qemu-system-x86) S 1 1 1 0 -1 0 0 0 0 0 {} {} 0 0",
                ticks / 2,
                ticks - ticks / 2
            );
            fs::write(task.join("stat"), stat).expect("stat");
        };
        thread(pid, "16 0x9 0x1 0x0", 7);
        for (i, &(cpu, ticks, in_kvm)) in vcpus.iter().enumerate() {
            let fd = 20 + i;
            symlink(
                format!("anon_inode:kvm-vcpu:{cpu}"),
                process.join("fd").join(fd.to_string()),
            )
            .ok();
            let call = if in_kvm {
                format!("16 {fd:#x} 0xae80 0x0")
            } else {
                "running".to_owned()
            };
            thread(pid + 1 + u32::try_from(i).expect("few"), &call, ticks);
        }
    }

    #[test]
    fn each_vcpu_of_a_vm_is_read_from_its_thread() {
        let host = Pretend::new(&["a"]);
        fs::write(host.paths.proc.join("uptime"), "1000.00 5.0\n").expect("uptime");
        // vCPUs are numbered by their place, with gaps: here 0 and 13, and a parked one that never ran.
        qemu(
            &host,
            "perf",
            500,
            &[(13, 300, true), (0, 100, true), (13, 0, true)],
        );
        assert_eq!(
            host.cpu_ticks("perf", 2, Some(9e9)),
            json!({ "clock": 1000.0, "ticks": [[400.0, 200_000.0], [100.0, 100_000.0], [300.0, 100_000.0]] })
        );
        // Out of KVM for a moment: still known.
        qemu(
            &host,
            "perf",
            500,
            &[(13, 350, false), (0, 150, true), (13, 0, true)],
        );
        assert_eq!(
            host.cpu_ticks("perf", 2, None)["ticks"][0],
            json!([500.0, 200_000.0])
        );
        // Started again: another QEMU, whose threads are found anew.
        qemu(&host, "perf", 900, &[(0, 10, true), (1, 20, false)]);
        assert_eq!(
            host.cpu_ticks("perf", 2, None)["ticks"],
            json!([[10.0, 100_000.0], [10.0, 100_000.0]])
        );
    }

    #[test]
    fn without_its_threads_what_incus_counts_is_used() {
        let host = Pretend::new(&["a"]);
        fs::write(host.paths.proc.join("uptime"), "10.00 5.0\n").expect("uptime");
        assert_eq!(
            host.cpu_ticks("box", 4, Some(2e9)),
            json!({ "clock": 10.0, "ticks": [[200.0, 4000.0]] })
        );
        assert!(host.cpu_ticks("box", 4, None).is_null());
    }

    fn with(host: &Pretend, name: &str, state: &str) {
        host.world().vms.insert(
            name.into(),
            Vm {
                state: state.into(),
                ..Vm::default()
            },
        );
    }

    #[test]
    fn one_made_by_hand_can_be_stopped_and_deleted() {
        let host = Pretend::new(&["a"]);
        with(&host, "perf", "RUNNING");
        assert_eq!(host.other_stop("perf").expect("stopped"), "perf is stopped");
        assert_eq!(host.world().vms["perf"].state, "STOPPED");
        assert_eq!(
            host.other_stop("perf").expect("still stopped"),
            "perf is stopped"
        );
        assert_eq!(
            host.other_delete("perf").expect("deleted"),
            "perf is deleted"
        );
        assert!(!host.world().vms.contains_key("perf"));
    }

    #[test]
    fn a_running_one_is_deleted_too() {
        let host = Pretend::new(&["a"]);
        with(&host, "perf", "RUNNING");
        host.other_delete("perf").expect("deleted");
        assert_eq!(host.ran("incus delete -f perf"), 1);
    }

    #[test]
    fn the_runners_base_is_never_deleted() {
        let host = Pretend::new(&["a"]);
        let no = host.other_delete("base").expect_err("refused");
        assert!(no.to_string().contains("copied from"), "{no}");
        assert!(host.world().vms.contains_key("base"));
    }

    #[test]
    fn the_consoles_own_vms_are_left_to_their_own_buttons() {
        let host = Pretend::new(&["a"]);
        with(&host, "agent-fix", "RUNNING");
        for name in ["job-a", "agent-fix"] {
            let no = host.other_stop(name).expect_err("refused");
            assert!(no.to_string().contains("its own buttons"), "{no}");
            host.other_delete(name).expect_err("refused");
        }
        assert_eq!(host.world().vms["job-a"].state, "RUNNING");
        assert_eq!(host.ran("incus stop"), 0);
        assert_eq!(host.ran("incus delete"), 0);
    }

    #[test]
    fn a_name_that_is_not_there_or_not_proper_is_refused() {
        let host = Pretend::new(&["a"]);
        host.other_stop("nothing").expect_err("not there");
        host.other_delete("-f").expect_err("not a name");
        host.other_delete("a b").expect_err("not a name");
        assert_eq!(host.ran("incus delete"), 0);
    }
}
