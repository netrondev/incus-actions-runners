//! A VM for code you don't trust, from a plain Ubuntu image: the runners' base image has your build caches
//! in it, and perhaps your source. A snapshot taken before first use makes wiping quick.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{POOL, State, read_json, remove, write},
    inside,
    net::How,
    rules::Group,
    slots::memory_in,
    sys::{Cmd, Host, Input, Output},
};

pub const VM: &str = "sandbox";
pub const UNIT: &str = "gh-console-box";
const NET: &str = "sandbr0";
const PHASE: &str = "box.phase";

#[derive(Serialize, Deserialize)]
struct Size {
    cpu: u64,
    memory: u64,
}

impl Host {
    pub fn sandbox_busy(&self) -> bool {
        self.active(UNIT)
    }
    fn sandbox_made(&self) -> bool {
        self.paths.lib.join("sandbox-ready").exists() && self.vm(VM).is_some()
    }
    pub fn need_sandbox(&self) -> Result<()> {
        ensure!(!self.sandbox_busy(), "the sandbox is still being made");
        ensure!(self.sandbox_made(), "there is no sandbox on this machine");
        Ok(())
    }
    fn sandbox_room(&self, wants: u64) -> Result<()> {
        let room = self.agent_room();
        ensure!(
            room >= wants,
            "not enough memory: the sandbox wants {wants} GB, and this machine's runners leave {room} GB. Pause a runner here first"
        );
        Ok(())
    }
    pub fn sandbox_start(&self) -> Result<String> {
        if !self.vm_runs(VM) {
            self.sandbox_room(memory_in(&self.paths.lib.join("sandbox.json")))?;
            self.access_apply(Group::Sandbox, How::Reload)
                .context("not started")?;
            self.cap_ensure(Group::Sandbox);
            self.must(&cmd!["incus", "start", VM], "the sandbox did not start")?;
        }
        Ok("the sandbox runs".into())
    }
    pub fn sandbox_stop(&self) -> Result<String> {
        self.vm_stop(VM, 20)?;
        Ok("the sandbox is stopped".into())
    }

    pub fn sandbox_create(&self, size: &[u8]) -> Result<String> {
        ensure!(!self.sandbox_busy(), "the sandbox is already being made");
        ensure!(!self.sandbox_made(), "there is a sandbox already");
        let cpus: u64 = self.read(&cmd!["nproc"])?.parse().context("nproc")?;
        let wrong = || format!("give it 1 to {cpus} CPUs and at least 2 GB of memory");
        let size: Size = serde_json::from_slice(size).with_context(wrong)?;
        ensure!(
            (1..=cpus).contains(&size.cpu) && (2..=512).contains(&size.memory),
            wrong()
        );
        self.sandbox_room(size.memory)?;
        write(
            &self.paths.lib.join("sandbox.json"),
            serde_json::to_string(&size)?,
        )?;
        self.note(PHASE, "starting");
        self.spawn(UNIT, &["sandbox-apply"])?;
        Ok("making the sandbox".into())
    }

    /// Makes it, in a unit of its own.
    pub fn sandbox_apply(&self) -> Result<()> {
        remove(&self.paths.lib.join("sandbox-ready"));
        if let Err(e) = self.sandbox_make() {
            self.run(&cmd!["incus", "delete", "-f", VM]);
            let _ = self.access_apply(Group::Sandbox, How::Restart);
            self.note(PHASE, &format!("failed: {e:#}"));
            return Err(e);
        }
        write(&self.paths.lib.join("sandbox-ready"), "")?;
        match self.sandbox_start() {
            Ok(_) => self.note(PHASE, "ready"),
            Err(e) => self.note(
                PHASE,
                &format!("failed: it is made, but did not start: {e:#}"),
            ),
        }
        Ok(())
    }
    fn sandbox_make(&self) -> Result<()> {
        if self.vm(VM).is_some() {
            self.must(
                &cmd!["incus", "delete", "-f", VM],
                "could not remove the old one",
            )?;
        }
        if !self.ok(&cmd!["incus", "network", "show", NET]) {
            self.note(PHASE, "creating the network");
            if !self.ok(&cmd![
                "incus",
                "network",
                "acl",
                "show",
                "console-sandbox-a"
            ]) {
                self.must(
                    &cmd!["incus", "network", "acl", "create", "console-sandbox-a"],
                    "could not create its network rules",
                )?;
            }
            let create = cmd![
                "incus",
                "network",
                "create",
                NET,
                "ipv4.address=10.79.0.1/24",
                "ipv4.nat=true",
                "ipv6.address=none",
                "security.acls=console-sandbox-a",
                "security.acls.default.egress.action=reject",
                "security.acls.default.ingress.action=reject"
            ];
            self.must(&create, "could not create the network")?;
        }
        self.cap_ensure(Group::Sandbox);
        self.note(PHASE, "downloading Ubuntu");
        let size: Size = read_json(&self.paths.lib.join("sandbox.json"))
            .and_then(|s| serde_json::from_value(s).ok())
            .context("its size is not known")?;
        let (cpu, memory) = (
            format!("limits.cpu={}", size.cpu),
            format!("limits.memory={}GiB", size.memory),
        );
        let init = cmd![
            "incus",
            "init",
            "-q",
            "images:ubuntu/resolute/cloud",
            VM,
            "--vm",
            "-s",
            POOL,
            "-n",
            NET,
            "-d",
            "root,size=60GiB",
            "-c",
            "security.secureboot=false",
            "-c",
            "boot.autostart=false",
            "-c",
            cpu,
            "-c",
            memory
        ];
        self.must(&init.limit(3600), "could not make the VM")?;
        let card = cmd![
            "incus",
            "config",
            "device",
            "set",
            VM,
            "eth0",
            "ipv4.address=10.79.0.10",
            "security.mac_filtering=true",
            "security.ipv4_filtering=true",
            "security.port_isolation=true"
        ];
        self.must(&card, "could not set up its network card")?;
        self.note(PHASE, "installing tools");
        // Nothing untrusted is in it yet. It gets the internet for this, whatever its rules say.
        let open = cmd![
            "incus",
            "network",
            "set",
            NET,
            "security.acls=runner-egress",
            "security.acls.default.egress.action=allow",
            "raw.dnsmasq="
        ];
        self.must(&open, "could not open its network for the setup")?;
        self.must(&cmd!["incus", "start", VM], "the VM did not start")?;
        ensure!(self.vm_up(VM), "the VM did not come up");
        self.push_self(VM)?;
        self.must(
            &self
                .in_vm(VM, [inside::PROGRAM, "in-vm", "setup-sandbox"])
                .limit(3600),
            "could not install the tools",
        )?;
        self.access_apply(Group::Sandbox, How::Restart)
            .context("its network rules")?;
        self.note(PHASE, "saving a clean copy");
        self.vm_stop(VM, 60)?;
        self.must(
            &cmd!["incus", "snapshot", "create", VM, "clean"],
            "could not save a clean copy",
        )
    }

    pub fn sandbox_wipe(&self) -> Result<String> {
        let ran = self.vm(VM) == Some(State::Running);
        if ran {
            self.must(&cmd!["incus", "stop", "-f", VM], "the sandbox did not stop")?;
        }
        self.must(
            &cmd!["incus", "snapshot", "restore", VM, "clean"],
            "the clean copy could not be put back",
        )?;
        if ran {
            self.sandbox_start()?;
        }
        Ok("wiped: the sandbox is as new".into())
    }
    pub fn sandbox_delete(&self) -> Result<String> {
        ensure!(!self.sandbox_busy(), "the sandbox is still being made");
        if self.vm(VM).is_some() {
            self.must(
                &cmd!["incus", "delete", "-f", VM],
                "the sandbox could not be removed",
            )?;
        }
        remove(&self.paths.lib.join("sandbox-ready"));
        self.forget_note(PHASE);
        Ok("the sandbox is gone; its network rules are kept".into())
    }
    /// A terminal in it, or files into it (a tar archive, on this program's input), as its user.
    pub fn sandbox_enter(&self, put: bool) -> Cmd {
        let mut enter = if put {
            cmd![
                "incus",
                "exec",
                VM,
                "-T",
                "--",
                "su",
                "-l",
                "ubuntu",
                "-c",
                "tar -xzf -"
            ]
        } else {
            cmd!["incus", "exec", VM, "-t", "--", "su", "-l", "ubuntu"]
        };
        (enter.stdin, enter.stdout) = (Input::Ours, Output::Ours);
        enter.limit(30 * 24 * 3600)
    }

    pub fn sandbox_status(&self) -> Value {
        let busy = self.sandbox_busy();
        let note = self.noted(PHASE);
        let state = match self.vm(VM) {
            _ if busy => "creating",
            Some(state) if self.paths.lib.join("sandbox-ready").exists() => {
                if state == State::Running {
                    "running"
                } else {
                    "stopped"
                }
            }
            _ => "none",
        };
        let (at, mut phase) = note.map_or((0, String::new()), |n| (n.at, n.text));
        if state == "none" && !phase.is_empty() && !phase.starts_with("failed") {
            phase = "failed: it was interrupted".into();
        }
        let size = read_json(&self.paths.lib.join("sandbox.json")).unwrap_or_default();
        json!({ "state": state, "phase": phase, "phase_since": at, "cpu": size["cpu"], "memory": size["memory"], "room": self.room() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Pretend;

    /// Its one runner paused, and so 30 GB free.
    fn machine() -> Pretend {
        let host = Pretend::new(&["a"]);
        write(&host.paths.etc.join("drain-a"), "").expect("paused");
        host.world().vms.remove("job-a");
        host
    }
    fn made() -> Pretend {
        let host = machine();
        host.sandbox_create(b"{\"cpu\":2,\"memory\":8}")
            .expect("starts");
        host.sandbox_apply().expect("made");
        host
    }

    #[test]
    fn one_is_made_closed_and_wiped_to_as_new() {
        let host = made();
        assert_eq!(host.sandbox_status()["state"], "running");
        assert_eq!(host.sandbox_status()["phase"], "ready");
        assert_eq!(
            host.world().networks["sandbr0"]["security.acls.default.egress.action"],
            "reject"
        );
        assert_eq!(host.ran("setup-sandbox"), 1);
        host.set_file(VM, "/home/ubuntu/bad", "x");
        host.sandbox_wipe().expect("wiped");
        assert!(host.file(VM, "/home/ubuntu/bad").is_none() && host.vm_runs(VM));
        assert!(
            host.sandbox_create(b"{\"cpu\":2,\"memory\":8}").is_err(),
            "there is one"
        );
        host.sandbox_delete().expect("deleted");
        assert_eq!(
            (host.sandbox_status()["state"].as_str(), host.vm(VM)),
            (Some("none"), None)
        );
        assert!(host.need_sandbox().is_err());
    }

    #[test]
    fn it_needs_room_and_a_size() {
        let host = Pretend::new(&["a"]);
        assert!(
            host.sandbox_create(b"{\"cpu\":2,\"memory\":8}")
                .expect_err("refused")
                .to_string()
                .contains("leave 6 GB")
        );
        for odd in [
            "{}",
            "{\"cpu\":0,\"memory\":8}",
            "{\"cpu\":99,\"memory\":8}",
            "{\"cpu\":1.5,\"memory\":8}",
            "{\"cpu\":1,\"memory\":1}",
        ] {
            assert!(machine().sandbox_create(odd.as_bytes()).is_err(), "{odd}");
        }
    }

    #[test]
    fn a_failed_one_is_gone_and_its_network_closed_again() {
        let host = machine();
        host.world().fail.push("setup-sandbox".into());
        host.sandbox_create(b"{\"cpu\":2,\"memory\":8}")
            .expect("starts");
        assert!(host.sandbox_apply().is_err());
        assert!(
            host.vm(VM).is_none()
                && host.sandbox_status()["phase"]
                    .as_str()
                    .expect("text")
                    .contains("could not install the tools")
        );
        assert_eq!(
            host.world().networks["sandbr0"]["security.acls.default.egress.action"],
            "reject"
        );
    }

    #[test]
    fn it_does_not_start_with_rules_that_do_not_hold() {
        let host = made();
        host.sandbox_stop().expect("stops");
        host.world()
            .networks
            .get_mut("sandbr0")
            .expect("there")
            .insert("security.acls".into(), "runner-egress".into());
        host.world().fail.push("network set".into());
        assert!(host.sandbox_start().is_err() && !host.vm_runs(VM));
    }
}
