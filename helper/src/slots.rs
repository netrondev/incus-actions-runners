//! The runner slots: what they do, pausing and resuming them, and restarting their supervisors.

use std::{collections::BTreeSet, fs};

use anyhow::{Result, bail, ensure};

use crate::{
    cmd,
    host::{plain_name, read_json, read_text, remove, write},
    sandbox,
    sys::Host,
};

/// What a slot is doing, from the last telling line in its journal.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    /// starting, idle, busy, finishing, drained or error
    pub state: &'static str,
    pub since: u64,
    /// The job, or what went wrong.
    pub detail: String,
}

impl Activity {
    fn read(journal: &str) -> Self {
        let mut now = Self {
            state: "starting",
            ..Self::default()
        };
        for line in journal.lines() {
            let after = |what: &str| {
                line.split_once(what)
                    .map(|(_, rest)| rest.trim().to_owned())
            };
            let (state, detail) = if line.contains("] draining") {
                ("drained", String::new())
            } else if line.contains("] listening for a job") {
                ("idle", String::new())
            } else if let Some(job) = after("Running job: ") {
                ("busy", job)
            } else if line.contains("] runner exited") {
                ("finishing", String::new())
            } else if line.contains("retrying in 60s") {
                ("error", after("] ").unwrap_or_default())
            } else {
                continue;
            };
            let since = line
                .split(['.', ' '])
                .next()
                .and_then(|t| t.parse().ok())
                .unwrap_or(0);
            now = Self {
                state,
                since,
                detail,
            };
        }
        now
    }
}

impl Host {
    pub fn slots(&self) -> Vec<String> {
        let list = |what: &str, filter: &str| {
            self.run(&cmd![
                "systemctl",
                what,
                "gh-runner@*.service",
                filter,
                "--no-legend",
                "--plain"
            ])
            .text()
        };
        let units = [
            list("list-unit-files", "--state=enabled"),
            list("list-units", "--all"),
        ]
        .join("\n");
        let name = |line: &str| {
            let unit = line.split_whitespace().next()?;
            let slot = unit.strip_prefix("gh-runner@")?.strip_suffix(".service")?;
            plain_name(slot).then(|| slot.to_owned())
        };
        units
            .lines()
            .filter_map(name)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    pub fn need_slot(&self, slot: &str) -> Result<()> {
        ensure!(
            self.slots().iter().any(|s| s == slot),
            "no runner slot named {slot:?} on this host"
        );
        Ok(())
    }
    /// The slot whose VMs get the GPU.
    pub fn gpu_slot(&self) -> Option<String> {
        self.slots()
            .into_iter()
            .find(|s| !self.settings(s).get("GPU_PCI").is_empty())
    }
    /// Whether it takes no new jobs.
    pub fn draining(&self, slot: &str) -> bool {
        self.paths.etc.join("drain").exists()
            || self.paths.etc.join(format!("drain-{slot}")).exists()
    }
    /// Whether nothing of it is left to wait for.
    pub fn drained(&self, slot: &str) -> bool {
        self.vm(&format!("job-{slot}")).is_none() && self.activity(slot).state == "drained"
    }
    pub fn activity(&self, slot: &str) -> Activity {
        let unit = format!("gh-runner@{slot}");
        let journal = cmd![
            "journalctl",
            "-u",
            unit,
            "-n",
            "600",
            "-o",
            "short-unix",
            "--no-pager"
        ]
        .limit(20);
        Activity::read(&self.run(&journal).text())
    }
    /// GiB its job VMs get.
    pub fn slot_memory(&self, slot: &str) -> u64 {
        self.settings(slot)
            .get("VM_MEMORY")
            .trim_end_matches("GiB")
            .parse()
            .unwrap_or(0)
    }

    /// No new job for it. What it is at is finished.
    pub fn pause(&self, slot: &str) -> Result<String> {
        if !self.draining(slot) {
            write(&self.paths.etc.join(format!("drain-{slot}")), "")?;
        }
        if self.activity(slot).state != "idle" {
            return Ok("pausing after the current job".into());
        }
        // The slot is registered and would still take one job. GitHub refuses to delete a runner that has
        // a job, so a successful delete means none can arrive; only then is the VM removed. (Not a restart
        // of the unit: that would also stop a cache upload still running behind it.)
        let scope = self.settings(slot).get("GH_SCOPE").to_owned();
        let Ok(ids) = self.registered(&scope, slot) else {
            return Ok("pausing after the next job (GitHub did not answer)".into());
        };
        if ids.is_empty() {
            return Ok("pausing after the current job".into());
        }
        for id in ids {
            if self
                .github("DELETE", &format!("{scope}/actions/runners/{id}"), None)
                .is_err()
            {
                return Ok("pausing after the current job (it has just started one)".into());
            }
        }
        self.run(&cmd!["incus", "delete", "-f", format!("job-{slot}")]);
        Ok("paused".into())
    }

    pub fn resume(&self, slot: &str) -> Result<String> {
        let workload = read_json(&self.paths.lib.join("workload.json"));
        if let Some(workload) = workload.filter(|_| self.gpu_slot().as_deref() == Some(slot)) {
            let name = workload["name"].as_str().unwrap_or("a workload").to_owned();
            bail!("the GPU is in use by {name}; give it back to the runner instead");
        }
        if self.draining(slot) && self.vm(&format!("job-{slot}")).is_none() {
            let mut others = Vec::new();
            if self.vm_runs(sandbox::VM) {
                others.push("the sandbox");
            }
            if self.agents_memory() > 0 {
                others.push("the agent VMs");
            }
            let others = others.join(" and ");
            if !others.is_empty() && self.agent_room() < self.slot_memory(slot) {
                bail!("not enough memory for {slot} beside {others}; stop {others} first");
            }
        }
        // The whole host was paused: the other slots stay so.
        let all = self.paths.etc.join("drain");
        if all.exists() {
            for other in self.slots().iter().filter(|s| *s != slot) {
                write(&self.paths.etc.join(format!("drain-{other}")), "")?;
            }
            fs::remove_file(all)?;
        }
        remove(&self.paths.etc.join(format!("drain-{slot}")));
        Ok("resumed".into())
    }

    /// Pausing or resuming it yourself: nothing this program meant to do with it later holds any more.
    pub fn forget_plans(&self, slot: &str) {
        remove(&self.paths.lib.join(format!("restart-resume-{slot}")));
        remove(&self.paths.lib.join(format!("agent-paused-{slot}")));
    }

    /// Restarts a slot's supervisor, to load a new one, without cutting off a job and without changing
    /// whether the slot takes jobs. One that isn't paused is paused for it, and marked so that it is
    /// resumed afterwards; one you paused stays paused. Pausing or resuming it yourself meanwhile wins.
    pub fn restart(&self, slot: &str) -> Result<String> {
        let mark = self.paths.lib.join(format!("restart-resume-{slot}"));
        if !self.draining(slot) {
            write(&mark, "")?;
            self.pause(slot)?;
        }
        let unit = format!("gh-console-restart@{slot}");
        self.stop_unit(&unit);
        self.spawn(&unit, &["restart-apply", slot])?;
        Ok(if mark.exists() {
            "restarting after the current job, then taking jobs again".into()
        } else {
            "restarting after the current job; it stays paused".into()
        })
    }
    pub fn restart_apply(&self, slot: &str) -> Result<String> {
        let mark = self.paths.lib.join(format!("restart-resume-{slot}"));
        loop {
            if !self.draining(slot) {
                remove(&mark);
                return Ok(format!("{slot} was resumed meanwhile; not restarted"));
            }
            if self.drained(slot) {
                break;
            }
            self.sleep(15);
        }
        let unit = format!("gh-runner@{slot}");
        self.must(
            &cmd!["systemctl", "restart", &unit],
            &format!("could not restart {unit}"),
        )?;
        if !mark.exists() {
            return Ok("restarted; still paused".into());
        }
        remove(&mark);
        self.resume(slot)?;
        Ok("restarted; taking jobs again".into())
    }
}

/// GB in a file that says so, such as `sandbox.json`.
pub fn memory_in(path: &std::path::Path) -> u64 {
    read_json(path)
        .and_then(|j| j["memory"].as_u64())
        .unwrap_or(0)
}

impl Host {
    /// GB the sandbox could have: all memory, less 2 for the host and what the other VMs may grow to. A
    /// runner that is between jobs counts: its next VM would not fit, or would push another one out.
    pub fn room(&self) -> u64 {
        let meminfo = read_text(&self.paths.proc.join("meminfo"));
        let total = meminfo.lines().find_map(|l| {
            l.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        });
        let gpu_slot = self.gpu_slot();
        let in_use = |slot: &&String| {
            !self.draining(slot)
                || self.vm(&format!("job-{slot}")).is_some()
                || (Some(*slot) == gpu_slot.as_ref() && self.vm_runs("gpu-vm"))
        };
        let slots: u64 = self
            .slots()
            .iter()
            .filter(in_use)
            .map(|s| self.slot_memory(s))
            .sum();
        (total.unwrap_or(0) / 1_048_576).saturating_sub(2 + slots + self.agents_memory())
    }
    /// GB an agent VM could have: what the sandbox could, less the sandbox itself when it runs.
    pub fn agent_room(&self) -> u64 {
        let sandbox = if self.vm_runs(sandbox::VM) {
            memory_in(&self.paths.lib.join("sandbox.json"))
        } else {
            0
        };
        self.room().saturating_sub(sandbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{Pretend, done, failed},
        sys::Cmd,
    };

    /// GitHub knows every slot; deleting one answers as told.
    fn with_github(host: &Pretend, slot: &'static str, deletes: bool) {
        host.on("curl", move |_, cmd: &Cmd, headers| {
            assert!(String::from_utf8_lossy(headers).contains("Bearer secret\n"));
            assert!(
                !cmd.line().contains("secret"),
                "the token is in the list of processes"
            );
            match cmd.line().contains("-X DELETE") {
                true if deletes => done(""),
                true => failed(22, "422"),
                false => done(format!(
                    "{{\"runners\":[{{\"name\":\"{slot}\",\"id\":7}},{{\"name\":\"x\",\"id\":8}}]}}"
                )),
            }
        });
    }

    #[test]
    fn the_last_telling_line_says_what_a_slot_does() {
        let read = |text: &str| Activity::read(text);
        assert_eq!(read("").state, "starting");
        let busy = read(
            "100.5 h s: [a] listening for a job\n101.9 h s: 2026: Running job: build (linux)\n102 h s: something else",
        );
        assert_eq!(
            (busy.state, busy.since, busy.detail.as_str()),
            ("busy", 101, "build (linux)")
        );
        let error = read("7.1 h s[1]: [a] VM copy failed; retrying in 60s");
        assert_eq!(
            (error.state, error.detail.as_str()),
            ("error", "VM copy failed; retrying in 60s")
        );
        assert_eq!(
            read("5 h s: [a] draining: no new runner until the drain file is removed").state,
            "drained"
        );
    }

    #[test]
    fn pausing_an_idle_slot_takes_it_off_github_first() {
        let host = Pretend::new(&["a", "b"]);
        with_github(&host, "a", true);
        assert_eq!(host.pause("a").expect("paused"), "paused");
        assert!(host.draining("a") && !host.draining("b"));
        assert_eq!(host.ran("runners/7"), 1);
        assert!(host.vm("job-a").is_none() && host.vm("job-b").is_some());
    }

    #[test]
    fn one_that_just_took_a_job_keeps_its_vm() {
        let host = Pretend::new(&["a"]);
        with_github(&host, "a", false);
        assert!(host.pause("a").expect("paused").contains("just started"));
        assert!(host.vm("job-a").is_some());
        host.world()
            .journal
            .insert("gh-runner@a".into(), vec!["9 h s: Running job: x".into()]);
        assert!(host.pause("a").expect("paused").contains("current job"));
    }

    #[test]
    fn resuming_one_slot_of_a_paused_host_leaves_the_others_paused() {
        let host = Pretend::new(&["a", "b"]);
        fs::write(host.paths.etc.join("drain"), "").expect("paused");
        host.resume("a").expect("resumed");
        assert!(!host.draining("a") && host.draining("b"));
    }

    #[test]
    fn the_gpu_slot_is_not_resumed_while_its_gpu_is_used() {
        let host = Pretend::new(&["a"]);
        fs::write(host.paths.etc.join("a.env"), "GPU_PCI=01:00.0\n").expect("settings");
        write(
            &host.paths.lib.join("workload.json"),
            "{\"name\":\"Ollama\"}",
        )
        .expect("workload");
        assert!(
            host.resume("a")
                .expect_err("refused")
                .to_string()
                .contains("in use by Ollama")
        );
    }

    #[test]
    fn a_slot_is_not_resumed_into_memory_the_sandbox_has() {
        let host = Pretend::new(&["a"]);
        write(&host.paths.etc.join("drain-a"), "").expect("paused");
        write(
            &host.paths.lib.join("sandbox.json"),
            "{\"cpu\":2,\"memory\":8}",
        )
        .expect("sandbox");
        host.world().vms.remove("job-a");
        host.world().vms.insert(
            "sandbox".into(),
            crate::fake::Vm {
                state: "RUNNING".into(),
                ..Default::default()
            },
        );
        assert_eq!((host.room(), host.agent_room()), (30, 22));
        assert!(
            host.resume("a")
                .expect_err("refused")
                .to_string()
                .contains("beside the sandbox")
        );
        host.world().vms.remove("sandbox");
        host.resume("a").expect("resumed");
        assert_eq!(host.room(), 6);
    }

    #[test]
    fn a_restart_keeps_what_you_chose() {
        for (paused_by_you, says) in [(true, "still paused"), (false, "taking jobs again")] {
            let host = Pretend::new(&["a"]);
            with_github(&host, "a", true);
            if paused_by_you {
                write(&host.paths.etc.join("drain-a"), "").expect("paused");
                host.world().vms.remove("job-a");
            }
            host.restart("a").expect("started");
            assert_eq!(
                host.world().spawned,
                ["gh-console-restart@a restart-apply a"]
            );
            host.world()
                .journal
                .insert("gh-runner@a".into(), vec!["9 h s: [a] draining".into()]);
            assert!(host.restart_apply("a").expect("restarted").contains(says));
            assert_eq!(
                (
                    host.draining("a"),
                    host.ran("systemctl restart gh-runner@a")
                ),
                (paused_by_you, 1)
            );
        }
    }

    #[test]
    fn a_slot_resumed_meanwhile_is_not_restarted() {
        let host = Pretend::new(&["a"]);
        assert!(
            host.restart_apply("a")
                .expect("fine")
                .contains("not restarted")
        );
        assert_eq!(host.ran("systemctl restart"), 0);
    }

    #[test]
    fn only_slots_of_this_host_have_a_name() {
        let host = Pretend::new(&["a", "b-2"]);
        assert_eq!(host.slots(), ["a", "b-2"]);
        assert!(host.need_slot("b-2").is_ok() && host.need_slot("../x").is_err());
    }
}
