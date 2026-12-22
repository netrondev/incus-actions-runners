//! What the VMs get of the network: a share of the internet line each, and the places they may reach. Both
//! are kept on the host's side of the VMs' bridges, so nothing in a VM can lift them.

use std::{
    fmt::Write as _,
    fs,
    io::{Read, Write as _},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{read_text, write},
    rules::{self, Group, Mode, Rules},
    sys::Host,
};

/// MB/s to and from the internet, for each VM.
const DEFAULT_CAP: u64 = 5;
const PROXY_UNIT: &str = "gh-console-proxy";
/// Traffic with these is not slowed: the LAN using a published port, DNS, and the host itself.
const NOT_INTERNET: [&str; 6] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
    "100.64.0.0/10",
    "224.0.0.0/3",
];

/// How the proxy takes new rules; a restart also ends what is connected through it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Reload,
    Restart,
}

/// How rules were put in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Fully,
    /// But sites by name can't be reached: the proxy does not run.
    WithoutProxy,
}

/// A VM that runs, for the status.
pub struct Running<'a> {
    pub name: &'a str,
    pub mac: &'a str,
}

/// One class for each address of the /24 (minor 0x100 + its last number), so VMs don't share a cap.
fn shape(device: &str, vm: &str, internet: &str, bytes: u64) -> String {
    let mut out = format!(
        "qdisc add dev {device} root handle 1: htb\nclass add dev {device} parent 1: classid 1:1 htb rate 100gbit quantum 60000\n"
    );
    for net in NOT_INTERNET {
        let _ = writeln!(
            out,
            "filter add dev {device} parent 1: protocol ip prio 1 u32 match ip {internet} {net} flowid 1:1"
        );
    }
    for i in 0x102..=0x1fe {
        let _ = writeln!(
            out,
            "class add dev {device} parent 1: classid 1:{i:x} htb rate {bytes}bps burst 64k cburst 64k quantum 3000"
        );
        let _ = writeln!(
            out,
            "qdisc add dev {device} parent 1:{i:x} fq_codel flows 64 limit 1000"
        );
    }
    let _ = writeln!(
        out,
        "filter add dev {device} parent 1: protocol ip prio 2 handle 1 flow map key {vm} and 0xff baseclass 1:100"
    );
    out
}

impl Host {
    pub fn has_link(&self, device: &str) -> bool {
        self.ok(&cmd!["ip", "link", "show", device])
    }

    // --- The internet cap ---

    fn cap(&self) -> u64 {
        read_text(&self.paths.lib.join("net-cap"))
            .trim()
            .parse()
            .ok()
            .filter(|c| *c <= 9999)
            .unwrap_or(DEFAULT_CAP)
    }
    pub fn cap_set(&self, cap: &str) -> Result<String> {
        let cap: u64 = cap
            .parse()
            .ok()
            .filter(|c| *c <= 9999)
            .context("the cap is a number of MB/s, 0 for none")?;
        write(&self.paths.lib.join("net-cap"), cap.to_string())?;
        self.cap_all()?;
        Ok(format!(
            "internet cap for each VM: {}",
            if cap == 0 {
                "none".into()
            } else {
                format!("{cap} MB/s")
            }
        ))
    }
    pub fn cap_all(&self) -> Result<()> {
        let bad: Vec<_> = Group::ALL
            .iter()
            .filter_map(|g| self.cap_apply(g.bridge()).err())
            .collect();
        bad.into_iter().next().map_or(Ok(()), Err)
    }
    /// Downloads are shaped as they leave the bridge for a VM, uploads on their way in, through an ifb.
    pub fn cap_apply(&self, bridge: &str) -> Result<()> {
        ensure!(
            Group::ALL.iter().any(|g| g.bridge() == bridge),
            "no bridge {bridge:?}"
        );
        if !self.has_link(bridge) {
            return Ok(());
        }
        let ifb = format!("cap-{bridge}");
        self.run(&cmd!["tc", "qdisc", "del", "dev", bridge, "root"]);
        self.run(&cmd!["tc", "qdisc", "del", "dev", bridge, "ingress"]);
        self.run(&cmd!["ip", "link", "del", &ifb]);
        let bytes = self.cap() * 1_000_000;
        if bytes == 0 {
            return Ok(());
        }
        let redirect = [
            "prio", "1", "u32", "match", "u32", "0", "0", "action", "mirred", "egress", "redirect",
            "dev", &ifb,
        ];
        let steps = [
            cmd!["ip", "link", "add", &ifb, "type", "ifb"],
            cmd!["ip", "link", "set", &ifb, "up"],
            cmd!["tc", "-batch", "-"].input(shape(bridge, "dst", "src", bytes)),
            cmd!["tc", "-batch", "-"].input(shape(&ifb, "src", "dst", bytes)),
            cmd![
                "tc", "qdisc", "add", "dev", bridge, "handle", "ffff:", "ingress"
            ],
            cmd![
                "tc", "filter", "add", "dev", bridge, "parent", "ffff:", "protocol", "ip"
            ]
            .args(redirect),
        ];
        steps
            .iter()
            .try_for_each(|step| self.must(step, "could not set the cap"))
    }
    /// For a bridge that may just have appeared: its own unit does it, so it is never done twice at once.
    pub fn cap_ensure(&self, group: Group) {
        let bridge = group.bridge();
        if !self
            .run(&cmd!["tc", "qdisc", "show", "dev", bridge])
            .text()
            .contains("htb")
        {
            self.run(&cmd![
                "systemctl",
                "start",
                format!("gh-console-cap@{bridge}.service")
            ]);
        }
    }

    /// What is in force, as the kernel has it, and what each running VM has used. Addresses come from the
    /// bridges' DHCP leases: asking Incus for a VM's state waits while that VM starts.
    pub fn cap_status(&self, running: &[Running]) -> Value {
        let bytes = self.cap() * 1_000_000;
        let (mut in_force, mut vms) = (true, Vec::new());
        for group in Group::ALL {
            let bridge = group.bridge();
            if !self.has_link(bridge) {
                continue;
            }
            let classes = |device: &str| -> Vec<(String, u64, u64)> {
                let all = self
                    .run(&cmd!["tc", "-s", "-j", "class", "show", "dev", device])
                    .text();
                let all: Vec<Value> = serde_json::from_str(&all).unwrap_or_default();
                let of_vm = |c: &Value| {
                    c["class"] == "htb"
                        && c["handle"]
                            .as_str()
                            .is_some_and(|h| h.len() == 5 && h.starts_with("1:1"))
                };
                let one = |c: &Value| {
                    Some((
                        c["handle"].as_str()?.to_owned(),
                        c["rate"].as_u64()?,
                        c["stats"]["bytes"].as_u64()?,
                    ))
                };
                all.iter().filter(|c| of_vm(c)).filter_map(one).collect()
            };
            let (down, up) = (classes(bridge), classes(&format!("cap-{bridge}")));
            in_force &= if bytes == 0 {
                down.is_empty() && up.is_empty()
            } else {
                let right = |c: &[(String, u64, u64)]| {
                    !c.is_empty() && c.iter().all(|(_, rate, _)| *rate == bytes)
                };
                let filter = cmd!["tc", "filter", "show", "dev", bridge, "parent", "ffff:"];
                right(&down)
                    && right(&up)
                    && self.run(&filter).text().contains(&format!("cap-{bridge}"))
            };
            let leases = read_text(&self.paths.leases.join(bridge).join("dnsmasq.leases"));
            for vm in running {
                let lease = leases
                    .lines()
                    .map(|l| l.split(' ').collect::<Vec<_>>())
                    .find(|l| l.len() > 2 && l[1] == vm.mac);
                let Some(ip) = lease.map(|l| l[2].to_owned()) else {
                    continue;
                };
                let Some(class) = ip
                    .rsplit('.')
                    .next()
                    .and_then(|n| n.parse::<u8>().ok())
                    .map(|n| format!("1:1{n:02x}"))
                else {
                    continue;
                };
                let used =
                    |all: &[(String, u64, u64)]| all.iter().find(|c| c.0 == class).map(|c| c.2);
                vms.push(
                    json!({ "name": vm.name, "ip": ip, "down": used(&down), "up": used(&up) }),
                );
            }
        }
        json!({ "cap": self.cap(), "in_force": in_force, "clock": self.uptime(), "vms": vms })
    }
    /// Seconds since boot, with parts of them: what rates are counted by.
    pub fn uptime(&self) -> f64 {
        read_text(&self.paths.proc.join("uptime"))
            .split(' ')
            .next()
            .and_then(|t| t.parse().ok())
            .unwrap_or(0.0)
    }

    // --- What VMs may reach ---
    // Each bridge has its own rules, kept in net-<group>.json and enforced by Incus as the bridge's ACL, so
    // they outlive a restart. Sites allowed by name go through a proxy (HAProxy). rules.rs does the thinking.

    fn rules(&self, group: Group) -> Rules {
        let text = read_text(&self.paths.lib.join(format!("net-{}.json", group.name())));
        Rules::parse(&text).unwrap_or_else(|_| Rules::default_for(group))
    }

    /// Whether a bridge is set up as its rules want; nothing when Incus doesn't answer.
    fn access_in_force(&self, group: Group) -> Option<bool> {
        let plan = self.rules(group).plan(group);
        let now = self
            .query(&format!("/1.0/networks/{}", group.bridge()), 4)
            .ok()?;
        let config = |key: &str| now["config"][key].as_str().unwrap_or_default();
        let acl = config("security.acls");
        let right = config("security.acls.default.egress.action") == plan.default
            && config("raw.dnsmasq").trim_end_matches('\n') == plan.dns;
        if plan.shared {
            return Some(right && acl == "runner-egress");
        }
        if !acl.starts_with(&format!("console-{}-", group.name())) {
            return Some(false);
        }
        let has = self.query(&format!("/1.0/network-acls/{acl}"), 4).ok()?;
        let tidy = |rules: &[Value]| -> Vec<String> {
            let one = |r: &Value| {
                let set = r
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(_, v)| !v.is_null() && *v != "");
                Value::Object(set.map(|(k, v)| (k.clone(), v.clone())).collect()).to_string()
            };
            let mut all: Vec<_> = rules.iter().map(one).collect();
            all.sort();
            all
        };
        Some(
            right
                && tidy(has["egress"].as_array().map_or(&[], Vec::as_slice)) == tidy(&plan.egress),
        )
    }

    fn proxy_apply(&self, how: How) -> Result<()> {
        let there: Vec<_> = Group::ALL
            .into_iter()
            .filter(|g| self.has_link(g.bridge()))
            .map(|g| (g, self.rules(g)))
            .collect();
        let new = rules::proxy(&there);
        let file = self.paths.proxy.join("proxy.cfg");
        if new.is_empty() {
            self.run(&cmd!["systemctl", "disable", "-q", "--now", PROXY_UNIT]);
            let _ = fs::remove_file(file);
            return Ok(());
        }
        let runs = self.active(PROXY_UNIT);
        if how == How::Reload && runs && read_text(&file) == new {
            return Ok(());
        }
        write(&file, &new)?;
        // The proxy reads it as its own user.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;
        fs::set_permissions(&self.paths.proxy, fs::Permissions::from_mode(0o755))?;
        self.run(&cmd!["systemctl", "enable", "-q", PROXY_UNIT]);
        if how == How::Reload && runs {
            return self.must(
                &cmd!["systemctl", "reload", PROXY_UNIT],
                "the proxy did not take its new rules",
            );
        }
        self.run(&cmd!["systemctl", "reset-failed", PROXY_UNIT]);
        self.must(
            &cmd!["systemctl", "restart", PROXY_UNIT],
            "the proxy did not start",
        )
    }

    /// Puts a group's rules in force, if they aren't. The new ACL is written under the name that is not in
    /// use, then everything changes in one step: there is no moment with half of the old rules and half of
    /// the new.
    pub fn access_apply(&self, group: Group, how: How) -> Result<Applied> {
        let bridge = group.bridge();
        if !self.ok(&cmd!["incus", "network", "show", bridge]) {
            return Ok(Applied::Fully); // its rules apply once it exists
        }
        let plan = self.rules(group).plan(group);
        let proxy = self.proxy_apply(how);
        let get = |key: &str| {
            self.run(&cmd!["incus", "network", "get", bridge, key])
                .text()
        };
        if self.access_in_force(group) != Some(true) {
            let names = ["a", "b"].map(|n| format!("console-{}-{n}", group.name()));
            let next = if plan.shared {
                "runner-egress".to_owned()
            } else {
                let next = names[usize::from(get("security.acls") == names[0])].clone();
                if !self.ok(&cmd!["incus", "network", "acl", "show", &next]) {
                    self.must(
                        &cmd!["incus", "network", "acl", "create", &next],
                        "the rules could not be written",
                    )?;
                }
                let acl = json!({ "name": next, "description": "Written by the runner console", "config": {}, "ingress": [], "egress": plan.egress });
                self.must(
                    &cmd!["incus", "network", "acl", "edit", &next].input(acl.to_string()),
                    "the rules could not be written",
                )?;
                next
            };
            let set = [
                format!("security.acls={next}"),
                format!("security.acls.default.egress.action={}", plan.default),
                format!("raw.dnsmasq={}", plan.dns),
            ];
            self.must(
                &cmd!["incus", "network", "set", bridge].args(set),
                "the rules could not be put in force",
            )?;
            for old in names.iter().filter(|n| **n != next) {
                self.run(&cmd!["incus", "network", "acl", "delete", old]);
            }
        }
        // What is connected already is let through without looking at the rules: have it looked at again.
        if how == How::Restart {
            let net = get("ipv4.address");
            if let Some((start, _)) = net.rsplit_once('.') {
                self.run(&cmd!["conntrack", "-D", "-s", format!("{start}.0/24")]);
            }
        }
        ensure!(
            self.access_in_force(group) == Some(true),
            "the rules could not be put in force"
        );
        Ok(if proxy.is_ok() {
            Applied::Fully
        } else {
            Applied::WithoutProxy
        })
    }

    pub fn access_set(&self, group: Group, rules: &str) -> Result<String> {
        let new = Rules::parse(rules)?;
        let how = if new.only_add_to(&self.rules(group)) {
            How::Reload
        } else {
            How::Restart
        };
        write(
            &self.paths.lib.join(format!("net-{}.json", group.name())),
            serde_json::to_string(&new)?,
        )?;
        match self.access_apply(group, how)? {
            Applied::Fully => Ok("network access changed".into()),
            Applied::WithoutProxy => bail!(
                "in force, but sites by name can't be reached: the proxy does not run ({PROXY_UNIT})"
            ),
        }
    }

    pub fn access_status(&self) -> Value {
        let one = |group: Group| {
            let there = self.has_link(group.bridge());
            if !there && group != Group::Sandbox {
                return None;
            }
            let rules = self.rules(group);
            let refused = if rules.mode == Mode::Only {
                refused(group).unwrap_or_default()
            } else {
                Vec::new()
            };
            let in_force = match () {
                () if group == Group::Sandbox && self.sandbox_busy() => None,
                () if there => self.access_in_force(group),
                () => Some(true),
            };
            Some(
                json!({ "group": group.name(), "mode": rules.mode, "allow": rules.allow, "in_force": in_force, "refused": refused }),
            )
        };
        Group::ALL.into_iter().filter_map(one).collect()
    }
}

/// What the proxy turned away lately.
fn refused(group: Group) -> Result<Vec<String>> {
    let mut socket = UnixStream::connect(Path::new("/run/gh-console-proxy/stats.sock"))?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    writeln!(socket, "show table {}_refused", group.name())?;
    let mut table = Vec::new();
    socket.read_to_end(&mut table)?;
    Ok(rules::refused(&String::from_utf8_lossy(&table)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Pretend, done, failed};

    const ONLY: &str = "{\"mode\":\"only\",\"allow\":[{\"to\":\"github.com\"}]}";

    #[test]
    fn rules_change_in_one_step_and_back() {
        let host = Pretend::new(&["a"]);
        assert_eq!(host.access_in_force(Group::Jobs), Some(true));
        host.access_set(Group::Jobs, ONLY).expect("set");
        assert_eq!(host.access_in_force(Group::Jobs), Some(true));
        assert_eq!(
            host.world().networks["incusbr0"]["security.acls"],
            "console-jobs-a"
        );
        assert!(read_text(&host.paths.proxy.join("proxy.cfg")).contains("github.com"));
        assert_eq!(
            host.ran("conntrack -D -s 10.77.0.0/24"),
            1,
            "open connections are looked at again"
        );
        host.access_set(Group::Jobs, "{\"mode\":\"only\",\"allow\":[{\"to\":\"github.com\"},{\"to\":\"crates.io\"},{\"to\":\"10.1.1.1\"}]}").expect("set");
        assert_eq!(
            host.world().networks["incusbr0"]["security.acls"],
            "console-jobs-b"
        );
        assert_eq!(
            host.world().acls.keys().collect::<Vec<_>>(),
            ["console-jobs-b"]
        );
        assert_eq!(
            host.ran("conntrack"),
            1,
            "more is allowed: nothing is cut off"
        );
        host.access_set(Group::Jobs, "{\"mode\":\"internet\"}")
            .expect("set");
        assert!(host.world().acls.is_empty() && !host.paths.proxy.join("proxy.cfg").exists());
        assert_eq!(
            host.world().networks["incusbr0"]["security.acls"],
            "runner-egress"
        );
    }

    #[test]
    fn rules_that_are_tampered_with_show_and_are_put_back() {
        let host = Pretend::new(&["a"]);
        host.access_set(Group::Jobs, ONLY).expect("set");
        host.world().acls.insert(
            "console-jobs-a".into(),
            json!({ "egress": [{ "action": "allow" }] }),
        );
        assert_eq!(host.access_status()[0]["in_force"], false);
        host.access_apply(Group::Jobs, How::Reload)
            .expect("put back");
        assert_eq!(host.access_status()[0]["in_force"], true);
        assert!(
            host.access_set(
                Group::Jobs,
                "{\"mode\":\"only\",\"allow\":[{\"to\":\"127.0.0.1\"}]}"
            )
            .is_err()
        );
        assert_eq!(
            host.rules(Group::Jobs).allow[0].to,
            "github.com",
            "wrong rules change nothing"
        );
    }

    #[test]
    fn a_proxy_that_does_not_run_is_told() {
        let host = Pretend::new(&["a"]);
        host.world().fail.push("restart gh-console-proxy".into());
        assert!(
            host.access_set(Group::Jobs, ONLY)
                .expect_err("told")
                .to_string()
                .contains("sites by name can't be reached")
        );
        assert_eq!(host.access_in_force(Group::Jobs), Some(true));
    }

    #[test]
    fn rules_that_do_not_hold_are_an_error() {
        let host = Pretend::new(&["a"]);
        host.world().fail.push("network set".into());
        assert!(host.access_set(Group::Jobs, ONLY).is_err());
        let host = Pretend::new(&["a"]);
        host.world().fail.push("incus query".into());
        assert_eq!(host.access_in_force(Group::Jobs), None);
    }

    #[test]
    fn the_cap_is_set_and_seen() {
        let host = Pretend::new(&["a"]);
        host.on("tc", |world, cmd, _| {
            let batches = world.log.iter().filter(|l| *l == "tc -batch -").count();
            match cmd.line() {
                line if line.contains("class show") && batches > 0 => {
                    done("[{\"class\":\"htb\",\"handle\":\"1:1\",\"rate\":9},{\"class\":\"htb\",\"handle\":\"1:132\",\"rate\":12000000,\"stats\":{\"bytes\":777}}]")
                }
                line if line.contains("filter show") => done("mirred (Egress Redirect to device cap-incusbr0)"),
                _ => done(""),
            }
        });
        let lease = host.paths.leases.join("incusbr0");
        fs::create_dir_all(&lease).expect("a folder");
        fs::write(
            lease.join("dnsmasq.leases"),
            "9 10:66:6a:00:00:01 10.77.0.50 job-a *\n",
        )
        .expect("leases");
        let vms = [Running {
            name: "job-a",
            mac: "10:66:6a:00:00:01",
        }];
        assert_eq!(host.cap_status(&vms)["in_force"], false);
        assert!(host.cap_set("12").expect("set").contains("12 MB/s"));
        let now = host.cap_status(&vms);
        assert_eq!(
            (now["cap"].as_u64(), now["in_force"].as_bool()),
            (Some(12), Some(true))
        );
        assert_eq!(
            now["vms"],
            json!([{ "name": "job-a", "ip": "10.77.0.50", "down": 777, "up": 777 }])
        );
        assert!(
            host.cap_set("x").is_err()
                && host.cap_set("-1").is_err()
                && host.cap_apply("eth0").is_err()
        );
        host.on("tc", |_, _, _| failed(1, ""));
        assert!(host.cap_set("3").is_err());
    }

    #[test]
    fn every_address_has_a_class_of_its_own() {
        let batch = shape("br", "dst", "src", 5_000_000);
        assert_eq!(batch.matches("htb rate 5000000bps").count(), 253);
        assert!(
            batch.contains("classid 1:102 ")
                && batch.contains("classid 1:1fe ")
                && batch.contains("key dst and 0xff baseclass 1:100")
        );
    }
}
