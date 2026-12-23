//! What a machine is doing, as JSON for the console.

use std::{collections::BTreeMap, fs};

use serde_json::{Value, json};

use crate::{
    cmd,
    host::{POOL, State, read_json, write},
    net::Running,
    sys::Host,
};

/// A VM or container on this machine.
struct Instance {
    name: String,
    kind: String,
    /// Running, Stopped, …
    status: String,
    since: Value,
    cpu: Option<u64>,
    memory: Option<u64>,
    mac: String,
}

/// 24GiB, 512MB or a number of bytes.
fn bytes(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = text[digits.len()..].trim_end_matches('B');
    let (letter, base) = unit
        .strip_suffix('i')
        .map_or((unit, 1000_u64), |letter| (letter, 1024));
    let power = ["", "k", "M", "G", "T", "P"]
        .iter()
        .position(|u| u.eq_ignore_ascii_case(letter))?;
    digits
        .parse::<u64>()
        .ok()?
        .checked_mul(base.pow(power.try_into().ok()?))
}

/// 8, or the threads of 0-3,8.
fn cpus(text: &str) -> Option<u64> {
    if let Ok(count) = text.parse() {
        return Some(count);
    }
    let range = |part: &str| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        Some(b.parse::<u64>().ok()?.checked_sub(a.parse().ok()?)? + 1)
    };
    text.split(',').map(range).sum()
}

impl Host {
    /// A list from Incus. It doesn't answer while a VM with a GPU starts (half a minute), so this waits a
    /// little and then gives what it knew last.
    fn incus_list(&self, name: &str, path: &str, seconds: u64) -> Vec<Value> {
        let file = self.paths.run.join(format!("{name}.json"));
        match self.query(path, seconds) {
            Ok(now) => {
                let _ = write(&file, now.to_string());
                now
            }
            Err(_) => read_json(&file).unwrap_or_default(),
        }
        .as_array()
        .cloned()
        .unwrap_or_default()
    }

    fn instances(&self) -> Vec<Instance> {
        let one = |i: &Value| {
            let vm = i["type"] == "virtual-machine";
            let limit = |key: &str, default: &str| {
                let set = i["expanded_config"][key].as_str().filter(|v| !v.is_empty());
                set.map(str::to_owned)
                    .or_else(|| vm.then(|| default.to_owned()))
            };
            let text = |key: &str| i[key].as_str().unwrap_or_default().to_owned();
            Instance {
                name: text("name"),
                kind: text("type"),
                status: if i["status"] == "Ready" {
                    "Running".into()
                } else {
                    text("status")
                },
                since: i["last_used_at"].clone(),
                cpu: limit("limits.cpu", "1").and_then(|t| cpus(&t)),
                memory: limit("limits.memory", "1GiB").and_then(|t| bytes(&t)),
                mac: i["config"]["volatile.eth0.hwaddr"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            }
        };
        self.incus_list("instances", "/1.0/instances?recursion=1", 4)
            .iter()
            .map(one)
            .collect()
    }

    /// Whether a slot still runs another program than the one installed: it takes that at its next restart.
    fn runs_older(&self, slot: &str) -> bool {
        let pid = self
            .run(&cmd![
                "systemctl",
                "show",
                "-p",
                "MainPID",
                "--value",
                format!("gh-runner@{slot}")
            ])
            .text();
        // (The kernel adds " (deleted)" to one that has been replaced.)
        let runs = fs::read_link(self.paths.proc.join(&pid).join("exe"));
        !matches!(pid.as_str(), "" | "0")
            && runs.is_ok_and(|exe| exe != self.paths.opt.join("runner-helper"))
    }

    pub fn status(&self) -> Value {
        let all = self.instances();
        let known: BTreeMap<_, _> = all
            .iter()
            .map(|i| {
                (
                    i.name.clone(),
                    match i.status.as_str() {
                        "Running" => State::Running,
                        "Stopped" => State::Stopped,
                        _ => State::Other,
                    },
                )
            })
            .collect();
        let know = |known| *self.known.lock().unwrap_or_else(|e| e.into_inner()) = known;
        know(Some(known));
        let status = self.status_of(&all);
        know(None);
        status
    }

    fn status_of(&self, all: &[Instance]) -> Value {
        let gpu_slot = self.gpu_slot();
        let slots = self.slots();
        let slot = |slot: &String| {
            let (set, now) = (self.settings(slot), self.activity(slot));
            let labels: Vec<_> = [set.get("LABELS"), set.get("EXTRA_LABELS")]
                .into_iter()
                .flat_map(|l| l.split(','))
                .filter(|l| !l.is_empty())
                .collect();
            let vm = all
                .iter()
                .find(|i| i.name == format!("job-{slot}"))
                .map_or(String::new(), |i| i.status.to_uppercase());
            json!({ "name": slot, "activity": now.state, "since": now.since, "detail": now.detail, "unit": self.run(&cmd!["systemctl", "is-active", format!("gh-runner@{slot}")]).text(),
                "vm": vm, "drain": self.draining(slot), "cpu": set.get("VM_CPU"), "memory": set.get("VM_MEMORY"), "labels": labels, "gpu": Some(slot) == gpu_slot.as_ref() })
        };
        let running: Vec<_> = all
            .iter()
            .filter(|i| i.status == "Running")
            .map(|i| Running {
                name: &i.name,
                mac: &i.mac,
            })
            .collect();
        let pool = self
            .query(&format!("/1.0/storage-pools/{POOL}/resources"), 4)
            .map_or(Value::Null, |p| p["space"].clone());
        let gpu = self.gpu_status();
        json!({
            "version": common::VERSION,
            "installed": 1,
            "code": common::CODE,
            "stale": slots.iter().filter(|s| self.runs_older(s)).collect::<Vec<_>>(),
            "slots": slots.iter().map(slot).collect::<Vec<_>>(),
            "others": self.others(all, &slots, !gpu.is_null()),
            "gpu": gpu,
            "net": self.cap_status(&running),
            "pool": pool,
            "access": self.access_status(),
            "sandbox": self.sandbox_status(),
            "agents": self.agents_status(),
        })
    }

    /// Every other instance on the machine, made by hand or a template (`others.rs`). What they use takes a
    /// second list, when one of them runs: Incus asks inside every VM for it, and one that stops, hangs or
    /// starts with a GPU holds that up. Their state never waits for it.
    fn others(&self, all: &[Instance], slots: &[String], gpu: bool) -> Value {
        let templates = self.templates(slots);
        let mut others: Vec<_> = all
            .iter()
            .filter(|i| !self.ours(&i.name, slots, gpu))
            .collect();
        others.sort_by_key(|i| i.status != "Running");
        let used = if others.iter().any(|i| i.status == "Running") {
            self.incus_list("usage", "/1.0/instances?recursion=2", 2)
        } else {
            Vec::new()
        };
        let one = |i: &&Instance| {
            let mut out = json!({ "name": i.name, "type": i.kind, "status": i.status, "since": i.since, "cpu": i.cpu, "memory": i.memory,
                "template": templates.contains(&i.name) });
            if let Some(used) = used
                .iter()
                .find(|u| u["name"] == i.name.as_str())
                .filter(|_| i.status != "Stopped")
            {
                let devices = used["expanded_devices"].as_object();
                let root = devices
                    .and_then(|d| d.iter().find(|(_, d)| d["path"] == "/"))
                    .map_or("", |(name, _)| name);
                let (memory, disk) = (&used["state"]["memory"], &used["state"]["disk"][root]);
                out["mem_used"] = memory["usage"].clone();
                out["disk_used"] = disk["usage"].clone();
                out["disk_total"] = disk["total"].clone();
                if i.memory.is_none() {
                    out["memory"] = memory["total"].clone();
                }
            }
            if i.status == "Running" {
                let usage = used.iter().find(|u| u["name"] == i.name.as_str());
                let ns = usage.and_then(|u| u["state"]["cpu"]["usage"].as_f64());
                // A container without a limit has the machine's.
                let cpus = i.cpu.unwrap_or_else(|| {
                    std::thread::available_parallelism().map_or(1, |n| n.get() as u64)
                });
                out["cpu_use"] = self.cpu_ticks(&i.name, cpus, ns);
            }
            out
        };
        others.iter().map(one).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Pretend, done};

    #[test]
    fn sizes_are_read_as_incus_does() {
        assert_eq!(
            ["24GiB", "512MB", "7", "3kB", "x"].map(bytes),
            [Some(24 << 30), Some(512_000_000), Some(7), Some(3000), None]
        );
        assert_eq!(
            ["8", "0-3", "0,2-4", "x"].map(cpus),
            [Some(8), Some(4), Some(4), None]
        );
    }

    #[test]
    fn it_tells_what_the_machine_does_but_no_secret() {
        let host = Pretend::new(&["a", "b"]);
        host.world().vms.insert(
            "mine".into(),
            crate::fake::Vm {
                state: "STOPPED".into(),
                ..Default::default()
            },
        );
        let now = host.status();
        let slots: Vec<_> = now["slots"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|s| format!("{}:{}:{}", s["name"], s["activity"], s["vm"]))
            .collect();
        assert_eq!(
            slots,
            ["\"a\":\"idle\":\"RUNNING\"", "\"b\":\"idle\":\"RUNNING\""]
        );
        assert_eq!(
            (
                now["version"].as_str(),
                now["gpu"].is_null(),
                now["pool"]["total"].as_u64()
            ),
            (Some(common::VERSION), true, Some(100))
        );
        let others: Vec<_> = now["others"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|o| o["name"].clone())
            .collect();
        assert_eq!(others, ["base", "mine"]);
        assert_eq!(now["others"][0]["template"], true);
        assert_eq!(now["others"][1]["template"], false);
        assert!(!now.to_string().contains("secret"));
    }

    #[test]
    fn while_incus_is_busy_it_tells_what_it_knew() {
        let host = Pretend::new(&["a"]);
        host.status();
        host.world().fail.push("incus query".into());
        assert_eq!(host.status()["slots"][0]["vm"], "RUNNING");
        assert_eq!(host.ran("incus list"), 0);
    }

    #[test]
    fn a_slot_with_another_program_than_the_installed_one_is_told() {
        let host = Pretend::new(&["a", "b", "c"]);
        host.on("systemctl show", |_, cmd, _| {
            done(match cmd.argv.last().map(String::as_str) {
                Some("gh-runner@a") => "11",
                Some("gh-runner@b") => "12",
                _ => "0",
            })
        });
        let installed = host.paths.opt.join("runner-helper").display().to_string();
        for (pid, exe) in [
            ("11", installed.clone()),
            ("12", format!("{installed} (deleted)")),
        ] {
            fs::create_dir_all(host.paths.proc.join(pid)).expect("a folder");
            std::os::unix::fs::symlink(exe, host.paths.proc.join(pid).join("exe")).expect("a link");
        }
        assert_eq!(host.status()["stale"], json!(["b"]));
    }
}
