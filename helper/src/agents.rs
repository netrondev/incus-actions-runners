//! VMs that AI sessions ask for through the console's MCP service: agent-<name>, with root for whoever
//! asked, on the local network as agent-<name>.local. Each is a copy of the runners' base image, or of
//! another of these that was saved.
//!
//! They are kept like any computer: when one stops, the whole of it is saved on the NAS
//! (agents/vms/<name>/), and starting it, here or on another machine, brings back the same VM with
//! everything in it, its logins and its address. To make room a runner may be paused, after its job; it
//! takes jobs again when no agent VM runs here, unless you paused or resumed it yourself meanwhile.
//!
//! Each has an owner: the hash of a token only the session that asked for it was given. The MCP service
//! passes the hash of the token it is shown with every request, and one that differs is refused. The
//! console's own page, which is yours, passes none.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{POOL, State, lock, private_dir, read_text, remove, utc, write},
    inside,
    nas::Way,
    sys::Host,
};

/// Seconds without a command or a login after which one is stopped.
pub const IDLE: u64 = 7200;
const HOUR: u64 = 3600;
/// Of their names in Incus.
pub const PREFIX: &str = "agent-";
/// Where they are on the NAS.
const SAVED: &str = "agents/vms";

/// What was asked for, and what is known of it since. A copy of it is saved with the VM.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Agent {
    name: String,
    cpu: u64,
    /// GB
    memory: u64,
    ssh_key: String,
    owner: String,
    #[serde(default)]
    made_by: String,
    #[serde(default)]
    may_pause: bool,
    /// The saved VM it is a copy of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default, skip_serializing)]
    from_owner: Option<String>,
    #[serde(default)]
    created: String,
    /// Its network card's address, which goes with it from machine to machine, and so, mostly, its IP address.
    #[serde(default)]
    mac: String,
    /// The save this copy is, or stems from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_key: Option<String>,
}

fn proper_name(name: &str) -> bool {
    name.len() <= 31
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A name and owner that don't go together are refused as if there were no such VM, so that names don't leak.
fn none_named(name: &str) -> anyhow::Error {
    anyhow::anyhow!("there is no agent VM named {name} that this token opens")
}

impl Agent {
    fn check(&self, cpus: u64) -> Result<()> {
        ensure!(
            proper_name(&self.name),
            "a name is a lowercase letter, then up to 30 lowercase letters, digits or dashes"
        );
        ensure!(
            self.from.as_deref().is_none_or(proper_name),
            "the VM to copy has no such name"
        );
        ensure!(
            (1..=cpus).contains(&self.cpu) && (2..=512).contains(&self.memory),
            "give it 1 to {cpus} CPUs and at least 2 GB of memory"
        );
        let key = self
            .ssh_key
            .strip_prefix("ssh-ed25519 ")
            .unwrap_or_default();
        ensure!(
            (40..=100).contains(&key.len())
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
            "the SSH key is not one"
        );
        ensure!(
            self.owner.len() == 64 && self.owner.bytes().all(|b| b.is_ascii_hexdigit()),
            "it has no owner"
        );
        ensure!(
            self.made_by.chars().count() <= 200 && !self.made_by.contains(['\n', '\r']),
            "what it is for takes one line"
        );
        Ok(())
    }
    fn vm(&self) -> String {
        vm_of(&self.name)
    }
    fn may(&self, owner: Option<&str>) -> Result<()> {
        ensure!(
            owner.is_none_or(|o| o == self.owner),
            none_named(&self.name)
        );
        Ok(())
    }
}

fn vm_of(name: &str) -> String {
    format!("{PREFIX}{name}")
}
fn unit(name: &str) -> String {
    format!("gh-console-agent@{name}")
}
fn save_unit(name: &str) -> String {
    format!("gh-console-agent-save@{name}")
}
/// A local image, only while a VM is saved or brought back.
fn image(name: &str) -> String {
    format!("agent-image-{name}")
}
fn phase(name: &str) -> String {
    format!("agent-{name}.phase")
}
fn save_note(name: &str) -> String {
    format!("agent-{name}.save")
}

/// Why a VM could not be made ready.
enum Stop {
    /// It was deleted meanwhile.
    Gone,
    Failed(anyhow::Error),
}
impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

impl Host {
    // --- Its files: <name>.json, .used (when last), .unsaved (it ran since it was saved), .saving ---

    fn agent_file(&self, name: &str, what: &str) -> PathBuf {
        self.paths.lib.join(format!("agents/{name}.{what}"))
    }
    fn agent(&self, name: &str) -> Option<Agent> {
        serde_json::from_str(&read_text(&self.agent_file(name, "json"))).ok()
    }
    fn need_agent(&self, name: &str, owner: Option<&str>) -> Result<Agent> {
        let agent = self
            .agent(name)
            .filter(|_| proper_name(name))
            .ok_or_else(|| none_named(name))?;
        agent.may(owner)?;
        Ok(agent)
    }
    fn agent_names(&self) -> Vec<String> {
        let files = fs::read_dir(self.paths.lib.join("agents"))
            .into_iter()
            .flatten()
            .flatten();
        let names = files.filter_map(|f| {
            f.file_name()
                .to_str()?
                .strip_suffix(".json")
                .filter(|n| proper_name(n))
                .map(str::to_owned)
        });
        names.collect::<BTreeSet<_>>().into_iter().collect()
    }
    fn agent_write(&self, agent: &Agent) -> Result<()> {
        write(
            &self.agent_file(&agent.name, "json"),
            serde_json::to_string(agent)?,
        )
    }
    /// Starting and saving can be at it at once.
    fn agent_change(&self, name: &str, change: impl FnOnce(&mut Agent)) -> Result<()> {
        let _lock = lock(&self.paths.run.join(format!("agent-{name}.lock")))?;
        let Some(mut agent) = self.agent(name) else {
            return Ok(());
        };
        change(&mut agent);
        self.agent_write(&agent)
    }
    fn agent_used(&self, name: &str, at: u64) {
        if let Err(e) = write(&self.agent_file(name, "used"), at.to_string()) {
            eprintln!("{e:#}");
        }
    }
    fn agent_last_used(&self, name: &str) -> u64 {
        read_text(&self.agent_file(name, "used"))
            .trim()
            .parse()
            .unwrap_or(0)
    }
    fn agent_busy(&self, name: &str) -> bool {
        self.active(&unit(name))
    }
    fn agent_saving(&self, name: &str) -> bool {
        self.active(&save_unit(name))
    }
    fn agent_phase(&self, name: &str) -> String {
        self.noted(&phase(name)).map(|n| n.text).unwrap_or_default()
    }

    // --- Room ---

    /// GB of those that run, and of those that were promised room and are on their way up.
    pub fn agents_memory(&self) -> u64 {
        let promised =
            |n: &str| self.paths.run.join(format!("agent-{n}.room")).exists() && self.agent_busy(n);
        let counts = |n: &&String| self.vm_runs(&vm_of(n)) || promised(n);
        self.agent_names()
            .iter()
            .filter(counts)
            .filter_map(|n| Some(self.agent(n)?.memory))
            .sum()
    }
    /// The slots that could be paused for room, the one with the GPU last.
    fn slots_to_pause(&self) -> Vec<String> {
        let gpu = self.gpu_slot();
        let mut slots = self.slots();
        slots.sort_by_key(|s| Some(s) == gpu.as_ref());
        slots.retain(|s| !self.draining(s));
        slots
    }
    fn pausable(&self) -> u64 {
        self.slots_to_pause()
            .iter()
            .map(|s| self.slot_memory(s))
            .sum()
    }
    /// The paused ones whose job hasn't ended yet, which then gives its memory back.
    fn slots_ending(&self) -> Vec<String> {
        let ending = |s: &String| self.draining(s) && self.vm(&format!("job-{s}")).is_some();
        self.slots().into_iter().filter(ending).collect()
    }
    fn room_coming(&self) -> u64 {
        self.slots_ending()
            .iter()
            .map(|s| self.slot_memory(s))
            .sum()
    }
    /// An error if there is no way to make room.
    fn agent_fits(&self, agent: &Agent) -> Result<()> {
        let (name, wants, room) = (&agent.name, agent.memory, self.agent_room());
        if room >= wants {
            return Ok(());
        }
        ensure!(
            agent.may_pause,
            "not enough memory: {name} wants {wants} GB, and this machine has {room} GB beside its runners"
        );
        let most = room + self.room_coming() + self.pausable();
        ensure!(
            most >= wants,
            "not enough memory even with the runners here paused: {name} wants {wants} GB, at most {most} GB"
        );
        Ok(())
    }
    /// The runners that were paused for room take jobs again once no agent VM runs, or is being made, here.
    fn agents_resume(&self, but: Option<&str>) {
        let names = self.agent_names();
        if names
            .iter()
            .any(|n| self.vm_runs(&vm_of(n)) || (but != Some(n) && self.agent_busy(n)))
        {
            return;
        }
        for slot in self.slots() {
            let mark = self.paths.lib.join(format!("agent-paused-{slot}"));
            if mark.exists() {
                remove(&mark);
                match self.resume(&slot) {
                    Ok(_) => println!("{slot} takes jobs again"),
                    Err(e) => eprintln!("{slot}: {e:#}"),
                }
            }
        }
    }

    // --- What is on the NAS: <name>/{head,<time>.json,<time>.tar.zst} ---

    /// When a VM was last saved, if it was. An error if the NAS doesn't tell.
    fn vm_head(&self, name: &str) -> Result<Option<u64>> {
        if !self.nas_can(Way::Read) {
            return Ok(None);
        }
        private_dir(&self.paths.run)?;
        let file = self
            .paths
            .run
            .join(format!("head-{name}-{}", std::process::id()));
        let got = self.nas_get(&format!("{SAVED}/{name}/head"), &file);
        let text = read_text(&file);
        remove(&file);
        if !got.with_context(|| format!("the NAS does not say whether it has a VM named {name}"))? {
            return Ok(None);
        }
        text.trim()
            .parse()
            .map(Some)
            .with_context(|| format!("the NAS's note about {name} is not readable"))
    }
    /// A saved one as it was asked for.
    fn vm_saved(&self, name: &str, time: u64) -> Result<Agent> {
        let file = self
            .paths
            .run
            .join(format!("spec-{name}-{}", std::process::id()));
        let got = self.nas_get(&format!("{SAVED}/{name}/{time}.json"), &file);
        let agent = serde_json::from_str::<Agent>(&read_text(&file));
        remove(&file);
        let agent = agent
            .ok()
            .filter(|a| a.name == name && matches!(got, Ok(true)));
        let mut agent =
            agent.with_context(|| format!("could not read what was saved of {name}"))?;
        agent.saved = Some(time);
        Ok(agent)
    }
    /// The saved VM as a local image.
    fn vm_fetch(&self, name: &str, time: u64) -> Result<()> {
        let path = format!("{SAVED}/{name}/{time}.tar.zst");
        let size = self.nas_bytes(&path).context("it is not on the NAS")?;
        ensure!(
            self.room_for(size),
            "not enough room on this machine's disk"
        );
        let dir = self.paths.stage.join("in");
        private_dir(&dir)?;
        let file = dir.join(format!("vm-{name}-{time}.tar.zst"));
        self.run(&cmd!["incus", "image", "delete", image(name)]);
        let import = cmd![
            "incus",
            "image",
            "import",
            file.display().to_string(),
            "--alias",
            image(name)
        ]
        .limit(HOUR);
        let done = self.nas_get(&path, &file).and_then(|_| self.read(&import));
        remove(&file);
        done.map(drop)
    }

    // --- The commands ---

    /// Makes one, from its description in JSON.
    pub fn agent_create(&self, description: &[u8]) -> Result<String> {
        let mut agent: Agent = serde_json::from_slice(description)
            .context("the description of the VM is not readable")?;
        let cpus = self.read(&cmd!["nproc"])?.parse().context("nproc")?;
        agent.check(cpus)?;
        let name = agent.name.clone();
        ensure!(
            self.agent(&name).is_none() && !self.agent_busy(&name),
            "the name {name} is taken"
        );
        ensure!(self.vm_head(&name)?.is_none(), "the name {name} is taken");
        if let Some(from) = &agent.from {
            let time = self.vm_head(from)?.ok_or_else(|| none_named(from))?;
            let owner = agent.from_owner.take().unwrap_or_default();
            self.vm_saved(from, time)?
                .may(Some(&owner))
                .map_err(|_| none_named(from))?;
        }
        self.agent_fits(&agent)?;
        let waits = self.agent_room() < agent.memory;
        let random = random(3)?;
        agent.mac = format!(
            "10:66:6a:{:02x}:{:02x}:{:02x}",
            random[0], random[1], random[2]
        );
        agent.created = utc(self.now());
        (agent.saved, agent.ip, agent.host_key) = (None, None, None);
        self.agent_write(&agent)?;
        self.forget_note(&save_note(&name));
        self.agent_go(&name)?;
        Ok(format!(
            "making agent-{name}{}",
            if waits {
                "; a runner here is paused for room, after its job"
            } else {
                ""
            }
        ))
    }

    /// In a unit of its own: it is "busy" meanwhile.
    fn agent_go(&self, name: &str) -> Result<()> {
        remove(&self.paths.run.join(format!("agent-{name}.room")));
        self.agent_used(name, self.now());
        self.note(&phase(name), "starting");
        self.spawn(&unit(name), &["agent-apply", name])
    }

    /// One that is here, or else one that was saved, with the size and the rest it had.
    pub fn agent_start(&self, name: &str, owner: Option<&str>) -> Result<String> {
        ensure!(proper_name(name), none_named(name));
        if let Some(agent) = self.agent(name) {
            agent.may(owner)?;
            ensure!(!self.agent_busy(name), "{name} is being made or started");
            if self.vm_runs(&agent.vm()) {
                self.agent_used(name, self.now());
                return Ok(format!("agent-{name} runs"));
            }
            self.agent_fits(&agent)?;
        } else {
            let time = self.vm_head(name)?.ok_or_else(|| none_named(name))?;
            let agent = self.vm_saved(name, time)?;
            agent.may(owner)?;
            self.agent_fits(&agent)?;
            self.agent_write(&agent)?;
        }
        self.agent_go(name)?;
        Ok(format!("starting agent-{name}"))
    }

    /// Makes and starts it, in its own unit; every step checks before it acts.
    pub fn agent_apply(&self, name: &str) -> Result<()> {
        let agent = self.need_agent(name, None)?;
        let mut made = self.vm(&agent.vm()).is_none(); // nothing to keep if this fails
        let done = self.agent_ready(name, &mut made);
        remove(&self.paths.run.join(format!("agent-{name}.room")));
        match done {
            Ok(()) => {
                self.agent_used(name, self.now());
                self.note(&phase(name), "ready");
                Ok(())
            }
            Err(Stop::Gone) => {
                self.forget_note(&phase(name));
                self.agents_resume(Some(name));
                Ok(())
            }
            Err(Stop::Failed(e)) => {
                if made {
                    self.run(&cmd!["incus", "delete", "-f", agent.vm()]);
                    ["json", "used", "unsaved", "saving"]
                        .iter()
                        .for_each(|f| remove(&self.agent_file(name, f)));
                }
                self.note(
                    &phase(name),
                    &format!("failed: {}", format!("{e:#}").replace('\n', " ")),
                );
                self.agents_resume(Some(name));
                Err(e)
            }
        }
    }

    fn agent_ready(&self, name: &str, made: &mut bool) -> Result<(), Stop> {
        self.agent_wait_for_room(name)?;
        let mut agent = self.agent(name).ok_or(Stop::Gone)?;
        let vm = agent.vm();

        // It may have been on another machine since: then this copy is the older one.
        if self.vm(&vm) == Some(State::Stopped) && !self.agent_saving(name) {
            let head = self.vm_head(name).unwrap_or_default(); // while the NAS is away, the one here will do
            if let Some(time) = head.filter(|t| Some(*t) > agent.saved) {
                if self.agent_file(name, "unsaved").exists() {
                    return Err(anyhow::anyhow!("a newer one was saved from another machine, and this one has work that was never saved").into());
                }
                let newer = self.vm_saved(name, time)?;
                self.must(
                    &cmd!["incus", "delete", "-f", &vm],
                    "could not replace the older copy here",
                )?;
                self.agent_write(&newer)?;
                agent = newer;
                *made = false; // the NAS has it, and this machine's note of it may stay
            }
        }

        let new = self.vm(&vm).is_none() && agent.saved.is_none();
        if self.vm(&vm).is_none() {
            self.agent_disk(&agent)?;
        }
        if !self.vm_runs(&vm) {
            write(&self.agent_file(name, "unsaved"), "")?;
            self.note(&phase(name), "starting the VM");
            self.agent_network(&vm, &agent.mac)?;
            let (cpu, memory) = (
                format!("limits.cpu={}", agent.cpu),
                format!("limits.memory={}GiB", agent.memory),
            );
            self.must(
                &cmd!["incus", "config", "set", &vm, cpu, memory],
                "the VM could not be given its size",
            )?;
            self.must(&cmd!["incus", "start", &vm], "the VM did not start")?;
        }
        if !self.vm_up(&vm) {
            return Err(anyhow::anyhow!("the VM did not come up").into());
        }
        self.note(&phase(name), "setting up its address and SSH");
        self.push_self(&vm)?;
        let login = [
            inside::PROGRAM,
            "in-vm",
            "login",
            &vm,
            &agent.ssh_key,
            if new { "new" } else { "returns" },
        ];
        let said = self
            .read(&self.in_vm(&vm, login).limit(1800))
            .context("could not set up SSH in the VM")?;
        let said: Value = serde_json::from_str(said.lines().last().unwrap_or_default())
            .context("the VM's answer is not readable")?;
        let text = |name: &str| {
            said[name]
                .as_str()
                .filter(|t| !t.contains('\n'))
                .map(str::to_owned)
        };
        self.agent_change(name, |a| {
            (a.ip, a.host_key) = (text("ip"), text("host_key"))
        })?;
        Ok(())
    }

    /// Until there is room, pausing a runner if that is allowed. One at a time, so two can't be promised the same.
    fn agent_wait_for_room(&self, name: &str) -> Result<(), Stop> {
        for i in 1.. {
            let agent = self.agent(name).ok_or(Stop::Gone)?;
            if self.vm_runs(&agent.vm()) {
                return Ok(());
            }
            {
                let _lock = lock(&self.paths.run.join("agents.lock"))?;
                if self.agent_room() >= agent.memory {
                    write(&self.paths.run.join(format!("agent-{name}.room")), "")?;
                    return Ok(());
                }
            }
            if agent.may_pause
                && self.agent_room() + self.room_coming() < agent.memory
                && let Some(slot) = self.slots_to_pause().first()
            {
                write(&self.paths.lib.join(format!("agent-paused-{slot}")), "")?;
                self.pause(slot)?;
            }
            let ending = self.slots_ending();
            // Again now and then: a slot that was starting up is idle later.
            if i % 6 == 0 {
                for slot in ending
                    .iter()
                    .filter(|s| self.paths.lib.join(format!("agent-paused-{s}")).exists())
                {
                    self.pause(slot)?;
                }
            }
            if !ending.is_empty() {
                self.note(
                    &phase(name),
                    &format!(
                        "waiting for {} to finish its job, for room",
                        ending.join(" and ")
                    ),
                );
            } else if i > 6 {
                return Err(anyhow::anyhow!(
                    "not enough memory: it wants {} GB, and this machine has {} GB",
                    agent.memory,
                    self.agent_room()
                )
                .into());
            }
            self.sleep(10);
        }
        Ok(())
    }

    /// The VM, stopped, from what was saved of it, or of the one it copies, or from the runners' base image.
    fn agent_disk(&self, agent: &Agent) -> Result<()> {
        let (name, vm) = (&agent.name, agent.vm());
        let source = match (agent.saved, &agent.from) {
            (Some(time), _) => Some((name, time)),
            (None, Some(from)) => {
                Some((from, self.vm_head(from)?.ok_or_else(|| none_named(from))?))
            }
            (None, None) => None,
        };
        if let Some((source, time)) = source {
            self.note(&phase(name), &format!("copying {source} from the NAS"));
            self.vm_fetch(source, time)
                .with_context(|| format!("could not copy {source} from the NAS"))?;
            self.note(&phase(name), "unpacking it");
            let made = self.must(
                &cmd![
                    "incus",
                    "init",
                    "-q",
                    image(source),
                    &vm,
                    "--vm",
                    "-s",
                    POOL
                ]
                .limit(HOUR),
                "could not make the VM from what was saved",
            );
            self.run(&cmd!["incus", "image", "delete", image(source)]);
            made?;
        } else {
            self.note(&phase(name), "copying the base image");
            let slot = self.slots().into_iter().next().unwrap_or_default();
            let base = self.settings(&slot).get("GOLDEN").to_owned();
            self.must(
                &cmd!["incus", "copy", &base, &vm],
                &format!("could not copy {base}"),
            )?;
        }
        self.must(
            &cmd![
                "incus",
                "config",
                "set",
                &vm,
                "security.secureboot=false",
                "boot.autostart=false"
            ],
            "could not configure the VM",
        )
    }

    /// On this machine's own network. Set at every start, as a network adapter's name can change.
    fn agent_network(&self, vm: &str, mac: &str) -> Result<()> {
        let route = self
            .run(&cmd!["ip", "-4", "route", "get", "1.1.1.1"])
            .text();
        let mut words = route.split_whitespace().skip_while(|w| *w != "dev");
        let device = words
            .nth(1)
            .context("this machine has no network to put a VM on")?;
        let about = self.paths.sys.join("class/net").join(device);
        ensure!(
            !about.join("wireless").exists(),
            "this machine has no wired network to put a VM on"
        );
        if self
            .run(&cmd![
                "incus", "config", "device", "get", vm, "eth0", "parent"
            ])
            .text()
            == device
        {
            return Ok(());
        }
        self.run(&cmd!["incus", "config", "device", "remove", vm, "eth0"]);
        let kind = if about.join("bridge").exists() {
            "nictype=bridged"
        } else {
            "nictype=macvlan"
        };
        let add = cmd![
            "incus",
            "config",
            "device",
            "add",
            vm,
            "eth0",
            "nic",
            "name=eth0",
            kind,
            format!("parent={device}"),
            format!("hwaddr={mac}")
        ];
        self.must(&add, "could not put the VM on this machine's network")
    }

    /// A command, as root, in the home folder unless it says otherwise. The answer is JSON; of long output
    /// the end is kept, which is where the errors are.
    pub fn agent_run(&self, name: &str, owner: Option<&str>, asked: &[u8]) -> Result<String> {
        #[derive(Deserialize)]
        struct Asked {
            command: String,
            cwd: Option<String>,
            timeout: Option<f64>,
        }
        let agent = self.need_agent(name, owner)?;
        let asked: Asked = serde_json::from_slice(asked).context("give a command")?;
        let (cwd, seconds) = (
            asked.cwd.unwrap_or_else(|| "/root".into()),
            asked.timeout.unwrap_or(600.0),
        );
        ensure!(
            (1..=100_000).contains(&asked.command.len()) && !asked.command.contains('\0'),
            "give a command"
        );
        ensure!(
            cwd.starts_with('/') && !cwd.contains('\0'),
            "the folder starts with /"
        );
        ensure!(
            (1.0..=14400.0).contains(&seconds),
            "the timeout is in seconds, up to 14400"
        );
        let limit = seconds.ceil() as u64;
        if !self.vm_runs(&agent.vm()) {
            ensure!(
                !self.agent_busy(name),
                "agent-{name} is not running yet: {}",
                self.agent_phase(name)
            );
            bail!("agent-{name} is not running; start it");
        }
        let run = cmd![
            "incus",
            "exec",
            agent.vm(),
            "-T",
            "--cwd",
            cwd,
            "--env",
            "HOME=/root",
            "--"
        ]
        .args([
            "timeout",
            "-k",
            "10",
            &limit.to_string(),
            "bash",
            "-lc",
            &asked.command,
        ])
        .limit(limit + 60)
        .keep(60_001);
        let start = self.now();
        // While it runs, its VM is in use.
        let done = thread::scope(|scope| {
            let (end, ended) = mpsc::channel::<()>();
            scope.spawn(move || {
                while ended.recv_timeout(Duration::from_secs(60))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    self.agent_used(name, self.now());
                }
            });
            let done = self.run(&run);
            drop(end);
            done
        });
        self.agent_used(name, self.now());
        let tail = |all: &[u8], most: usize| {
            let text =
                String::from_utf8_lossy(&all[all.len().saturating_sub(most)..]).replace('\0', "");
            (
                text.trim_start_matches('\u{fffd}')
                    .trim_end_matches('\n')
                    .to_owned(),
                all.len() > most,
            )
        };
        let ((out, cut), (err, also)) = (tail(&done.stdout, 60_000), tail(&done.stderr, 20_000));
        let timed_out = done.code.is_none_or(|c| c == 124 || c == 137);
        Ok(json!({ "exit": done.code.unwrap_or(137), "seconds": self.now() - start, "stdout": out, "stderr": err,
            "timed_out": timed_out, "truncated": cut || also })
        .to_string())
    }

    pub fn agent_stop(&self, name: &str, owner: Option<&str>) -> Result<String> {
        let agent = self.need_agent(name, owner)?;
        ensure!(
            !self.agent_busy(name),
            "agent-{name} is busy: {}",
            self.agent_phase(name)
        );
        if !self.vm_runs(&agent.vm()) {
            return Ok(format!("agent-{name} is stopped"));
        }
        self.vm_stop(&agent.vm(), 60)?;
        self.forget_note(&phase(name));
        self.agents_resume(None);
        Ok(match self.agent_save(name, None) {
            Ok(_) => format!("agent-{name} is stopped, and being saved on the NAS"),
            Err(_) => format!("agent-{name} is stopped; its disk is kept here"),
        })
    }

    /// For good: here, and what was saved of it.
    pub fn agent_delete(&self, name: &str, owner: Option<&str>) -> Result<String> {
        ensure!(proper_name(name), none_named(name));
        let (here, head) = (self.agent(name), self.vm_head(name)?);
        match (&here, head) {
            (Some(agent), _) => agent.may(owner)?,
            (None, Some(time)) if owner.is_some() => self.vm_saved(name, time)?.may(owner)?,
            (None, Some(_)) => {}
            // One that could not be made is only a note of why: you can put that away on the page.
            (None, None) if owner.is_none() && self.noted(&phase(name)).is_some() => {}
            (None, None) => return Err(none_named(name)),
        }
        self.agent_remove(name)?; // first, as it may be saving
        if head.is_some() || here.is_some_and(|a| a.saved.is_some()) {
            self.nas_drop(SAVED, name).with_context(|| {
                format!(
                    "agent-{name} is deleted here, but the NAS did not delete what was saved of it"
                )
            })?;
        }
        Ok(format!("agent-{name} is deleted"))
    }
    /// Only here.
    fn agent_remove(&self, name: &str) -> Result<()> {
        self.stop_unit(&unit(name));
        self.stop_unit(&save_unit(name));
        if self.vm(&vm_of(name)).is_some() {
            self.must(
                &cmd!["incus", "delete", "-f", vm_of(name)],
                &format!("agent-{name} could not be deleted"),
            )?;
        }
        ["json", "used", "unsaved", "saving"]
            .iter()
            .for_each(|f| remove(&self.agent_file(name, f)));
        ["phase", "save", "room"]
            .iter()
            .for_each(|f| remove(&self.paths.run.join(format!("agent-{name}.{f}"))));
        let _ = fs::remove_dir_all(self.agent_stage(name));
        self.agents_resume(Some(name));
        Ok(())
    }
    fn agent_stage(&self, name: &str) -> PathBuf {
        self.paths.stage.join(format!("out-vm-{name}"))
    }

    // --- Saving ---

    /// The whole VM to the NAS, as it is now, in a unit of its own.
    pub fn agent_save(&self, name: &str, owner: Option<&str>) -> Result<String> {
        let agent = self.need_agent(name, owner)?;
        ensure!(
            self.nas_can(Way::Write),
            "this machine may not write to the NAS"
        );
        ensure!(
            !self.agent_saving(name),
            "agent-{name} is being saved already"
        );
        ensure!(
            self.vm(&agent.vm()).is_some(),
            "agent-{name} is not made yet"
        );
        self.note(&save_note(name), "saving");
        self.spawn(&save_unit(name), &["agent-save-apply", name])?;
        Ok(format!("saving agent-{name} on the NAS"))
    }
    pub fn agent_save_apply(&self, name: &str) -> Result<()> {
        let agent = self.need_agent(name, None)?;
        let stage = self.agent_stage(name);
        let _ = fs::remove_dir_all(&stage);
        private_dir(&stage)?;
        // Later than the one it stems from, also where this machine's clock is behind.
        let time = self.now().max(agent.saved.map_or(0, |t| t + 1));
        let done = self.agent_pack(&agent, time, &stage);
        let _ = fs::remove_dir_all(&stage);
        self.run(&cmd!["incus", "image", "delete", image(name)]);
        let (saving, unsaved) = (
            self.agent_file(name, "saving"),
            self.agent_file(name, "unsaved"),
        );
        match &done {
            Ok(()) => {
                remove(&saving);
                self.agent_change(name, |a| a.saved = Some(time))?;
                self.note(&save_note(name), &format!("saved at {}", utc(time)));
            }
            Err(e) => {
                if saving.exists() {
                    fs::rename(saving, unsaved)?;
                }
                self.note(
                    &save_note(name),
                    &format!("failed: {}", format!("{e:#}").replace('\n', " ")),
                );
            }
        }
        done
    }
    /// From a snapshot, so the VM can go on, or start, meanwhile.
    fn agent_pack(&self, agent: &Agent, time: u64, dir: &Path) -> Result<()> {
        let (name, vm, image) = (&agent.name, agent.vm(), image(&agent.name));
        let head = self.vm_head(name).context("the NAS does not answer")?;
        ensure!(
            head <= agent.saved,
            "the NAS has a newer one, saved from another machine"
        );
        if self.vm_runs(&vm) {
            self.run(&self.in_vm(&vm, ["sync"]));
        } else if self.agent_file(name, "unsaved").exists() {
            fs::rename(
                self.agent_file(name, "unsaved"),
                self.agent_file(name, "saving"),
            )?;
        }
        self.note(&save_note(name), "saving: copying the disk");
        self.must(
            &cmd!["incus", "snapshot", "create", &vm, "save", "--reuse"],
            "no snapshot",
        )?;
        let publish = cmd![
            "incus",
            "publish",
            format!("{vm}/save"),
            "--alias",
            &image,
            "--reuse",
            "--compression",
            "zstd"
        ];
        let published = self.must(&publish.limit(4 * HOUR), "could not pack it");
        self.run(&cmd!["incus", "snapshot", "delete", &vm, "save"]);
        published?;
        self.must(
            &cmd![
                "incus",
                "image",
                "export",
                &image,
                format!("{}/", dir.display())
            ]
            .limit(HOUR),
            "could not pack it",
        )?;
        let packed = fs::read_dir(dir)?
            .flatten()
            .find(|e| e.file_name().to_string_lossy().ends_with(".tar.zst"));
        let file = dir.join(format!("{time}.tar.zst"));
        fs::rename(packed.context("could not pack it")?.path(), &file)?;
        let kept = Agent {
            saved: None,
            ip: None,
            host_key: None,
            ..agent.clone()
        };
        write(
            &dir.join(format!("{time}.json")),
            serde_json::to_string(&kept)?,
        )?;
        // The files first, then the head that names them; only after that do the older ones go.
        self.note(
            &save_note(name),
            &format!(
                "saving: copying {} bytes to the NAS",
                fs::metadata(&file)?.len()
            ),
        );
        let to = format!("{SAVED}/{name}");
        self.nas_make(SAVED, name)
            .and_then(|()| self.nas_add(dir, &to))
            .context("the NAS did not take it")?;
        write(&dir.join("head"), time.to_string())?;
        self.nas_add(dir, &to)
            .and_then(|()| self.nas_replace(dir, &to))
            .context("the NAS did not take it")
    }

    /// Every five minutes, from gh-console-agents.timer: one that nobody used for two hours is stopped and
    /// saved. Nothing in it is lost, and its memory goes back to the runners. Those that are stopped are saved
    /// again where that failed, and a copy here goes when a newer one was saved from another machine.
    pub fn agent_idle(&self) -> Result<()> {
        for name in self.agent_names() {
            let vm = vm_of(&name);
            if self.agent_busy(&name) {
                continue;
            }
            match self.vm(&vm) {
                Some(State::Running) => {
                    // SSH goes straight to the VM: an open connection counts as use, else the last login.
                    let open = self.run(
                        &self
                            .in_vm(
                                &vm,
                                ["ss", "-Htn", "state", "established", "( sport = :22 )"],
                            )
                            .limit(30),
                    );
                    let login = self
                        .run(
                            &self
                                .in_vm(&vm, ["stat", "-c", "%Y", "/run/ssh-used"])
                                .limit(30),
                        )
                        .text()
                        .parse()
                        .unwrap_or(0);
                    let used = if open.ok() && !open.text().is_empty() {
                        self.now()
                    } else {
                        login
                    };
                    let last = self.agent_last_used(&name).max(used);
                    self.agent_used(&name, last);
                    if self.now().saturating_sub(last) >= IDLE {
                        match self.agent_stop(&name, None) {
                            Ok(_) => self.note(
                                &phase(&name),
                                &format!("stopped after {} minutes without use", IDLE / 60),
                            ),
                            Err(e) => eprintln!("{name}: {e:#}"),
                        }
                    }
                }
                Some(_) if self.agent_saving(&name) => {}
                Some(_)
                    if self.agent_file(&name, "unsaved").exists()
                        || self.agent_file(&name, "saving").exists() =>
                {
                    if self.nas_can(Way::Write) {
                        self.agent_save(&name, None)?;
                    }
                }
                Some(_) => {
                    let here = self.agent(&name).and_then(|a| a.saved);
                    if self.vm_head(&name).is_ok_and(|head| head > here) {
                        self.agent_remove(&name)?;
                        println!("the older copy of agent-{name} here is deleted");
                    }
                }
                None => {}
            }
        }
        self.agents_resume(None);
        Ok(())
    }

    /// For the console; `owner` goes along so that it can tell whose each is.
    pub fn agents_status(&self) -> Value {
        let mut names: BTreeSet<_> = self.agent_names().into_iter().collect();
        // One that could not be made has only its phase left.
        let notes = fs::read_dir(&self.paths.run)
            .into_iter()
            .flatten()
            .flatten();
        names.extend(notes.filter_map(|f| {
            f.file_name()
                .to_str()?
                .strip_prefix("agent-")?
                .strip_suffix(".phase")
                .map(str::to_owned)
        }));
        let one = |name: &String| {
            let agent = self.agent(name);
            let state = match self.vm(&vm_of(name)) {
                _ if self.agent_busy(name) => "busy",
                Some(State::Running) => "running",
                Some(_) => "stopped",
                None => "failed",
            };
            let (phase, save) = (self.noted(&phase(name)), self.noted(&save_note(name)));
            let mut all = agent.map_or_else(|| json!({ "name": name }), |a| json!(a));
            if let Some(all) = all.as_object_mut() {
                all.remove("ssh_key");
                all.remove("mac");
            }
            let more = json!({ "state": state, "phase_since": phase.as_ref().map_or(0, |p| p.at), "phase": phase.map_or(String::new(), |p| p.text),
                "save": save.map_or(String::new(), |s| s.text), "used": self.agent_last_used(name), "unsaved": self.agent_file(name, "unsaved").exists() });
            if let (Some(all), Some(more)) = (all.as_object_mut(), more.as_object()) {
                all.extend(more.clone());
            }
            all
        };
        json!({ "vms": names.iter().map(one).collect::<Vec<_>>(), "room": self.agent_room(), "pausable": self.pausable(), "idle_after": IDLE })
    }
}

fn random(bytes: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut all = vec![0; bytes];
    fs::File::open("/dev/urandom")?.read_exact(&mut all)?;
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{Pretend, done, failed},
        sys::Cmd,
    };

    const MINE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// 32 GB, of which one paused slot leaves 30.
    fn machine() -> Pretend {
        let host = Pretend::new(&["alpha"]).with_nas();
        write(&host.paths.etc.join("drain-alpha"), "").expect("paused");
        host.world().vms.remove("job-alpha");
        host.on("incus exec", |world, cmd, _| {
            let vm = world.vms.get(&cmd.argv[2]).cloned().unwrap_or_default();
            match cmd.line() {
                _ if vm.state != "RUNNING" => failed(1, "Error: Instance is not running"),
                line if line.contains("in-vm login") => {
                    done("{\"ip\":\"192.168.7.50\",\"host_key\":\"ssh-ed25519 HOST\"}")
                }
                line if line.contains("ss -Htn") => done(""),
                line if line.contains("stat -c") => failed(1, "No such file"),
                line if line.contains("exit 3") => failed(3, "oops"),
                line if line.contains("bash -lc") => done("hello\n"),
                _ => done(""),
            }
        });
        host
    }
    fn asked(change: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut all = json!({ "name": "fix", "cpu": 4, "memory": 8, "ssh_key": format!("ssh-ed25519 {}", "A".repeat(68)), "owner": MINE, "made_by": "a test" });
        change(&mut all);
        all.to_string().into_bytes()
    }
    /// What the units would do.
    fn make(host: &Pretend, change: impl FnOnce(&mut Value)) -> Result<()> {
        let asked = asked(change);
        let name = serde_json::from_slice::<Value>(&asked)?["name"]
            .as_str()
            .context("a name")?
            .to_owned();
        host.agent_create(&asked)?;
        host.agent_apply(&name)
    }
    fn up(host: &Pretend) {
        host.agent_start("fix", Some(MINE)).expect("starts");
        host.agent_apply("fix").expect("up");
    }
    fn down(host: &Pretend) {
        host.pass(10);
        host.agent_stop("fix", Some(MINE)).expect("stops");
        host.agent_save_apply("fix").expect("saved");
    }
    fn head(host: &Pretend) -> Option<String> {
        host.world()
            .nas
            .get("agents/vms/fix/head")
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
    fn status(host: &Pretend) -> Value {
        host.agents_status()["vms"][0].clone()
    }

    #[test]
    fn one_is_made_from_the_base_image_on_the_local_network() {
        let host = machine();
        assert_eq!(
            host.agent_create(&asked(|_| ())).expect("made"),
            "making agent-fix"
        );
        assert_eq!(
            host.world().spawned,
            ["gh-console-agent@fix agent-apply fix"]
        );
        host.agent_apply("fix").expect("ready");
        assert_eq!(host.ran("incus copy base/golden agent-fix"), 1);
        assert_eq!(host.ran("nictype=macvlan parent=eth9 hwaddr=10:66:6a:"), 1);
        assert_eq!(
            (
                host.ran("limits.memory=8GiB"),
                host.ran("in-vm login agent-fix ssh-ed25519")
            ),
            (1, 1)
        );
        let now = status(&host);
        assert_eq!(
            (
                now["state"].as_str(),
                now["phase"].as_str(),
                now["ip"].as_str()
            ),
            (Some("running"), Some("ready"), Some("192.168.7.50"))
        );
        assert!(now.get("ssh_key").is_none() && now["unsaved"] == true);
        assert_eq!(host.agent_room(), 22);
    }

    #[test]
    fn odd_wishes_are_refused() {
        let host = machine();
        let wishes: [(&str, Value); 12] = [
            ("name", json!("../x")),
            ("name", json!("Fix")),
            ("name", json!("")),
            ("cpu", json!(0)),
            ("cpu", json!(99)),
            ("memory", json!(1)),
            ("memory", json!(31)),
            ("from", json!("../x")),
            ("made_by", json!("a\nb")),
            ("ssh_key", json!("ssh-rsa x")),
            (
                "ssh_key",
                json!(format!("ssh-ed25519 {}\nssh-ed25519 more", "A".repeat(50))),
            ),
            ("owner", json!("")),
        ];
        for (field, value) in wishes {
            assert!(
                host.agent_create(&asked(|a| a[field] = value.clone()))
                    .is_err(),
                "{field}: {value}"
            );
        }
        assert!(host.agent_names().is_empty() && host.world().spawned.is_empty());
    }

    #[test]
    fn nobody_else_gets_at_it_running_or_saved() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        let refused = |host: &Pretend, owner: &str| {
            let tries = [
                host.agent_start("fix", Some(owner)),
                host.agent_stop("fix", Some(owner)),
                host.agent_save("fix", Some(owner)),
                host.agent_delete("fix", Some(owner)),
                host.agent_run("fix", Some(owner), b"{\"command\":\"id\"}"),
            ];
            tries.iter().all(|t| {
                t.as_ref()
                    .is_err_and(|e| e.to_string().contains("that this token opens"))
            })
        };
        assert!(refused(&host, OTHER) && refused(&host, ""));
        assert!(host.vm_runs("agent-fix") && host.ran("bash -lc") == 0);
        assert!(
            host.agent_create(&asked(|a| a["owner"] = json!(OTHER)))
                .expect_err("taken")
                .to_string()
                .contains("taken")
        );
        down(&host);
        assert!(refused(&host, OTHER));
        let elsewhere = machine().nas_of(&host);
        assert!(
            refused(&elsewhere, OTHER),
            "also when it is only on the NAS"
        );
        let copy = |owner: Value| {
            elsewhere.agent_create(&asked(|a| {
                a["name"] = json!("spy");
                a["owner"] = json!(OTHER);
                a["from"] = json!("fix");
                a["from_owner"] = owner.clone();
            }))
        };
        assert!(
            copy(json!(null)).is_err() && copy(json!(OTHER)).is_err(),
            "nor through a copy"
        );
        assert!(copy(json!(MINE)).is_ok());
        assert!(head(&elsewhere).is_some());
    }

    #[test]
    fn it_returns_as_it_was() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        host.set_file("agent-fix", "/root/work", "mine");
        down(&host);
        assert_eq!(
            (
                host.vm("agent-fix"),
                status(&host)["unsaved"].as_bool(),
                host.agent_room()
            ),
            (Some(State::Stopped), Some(false), 30)
        );
        assert!(
            status(&host)["save"]
                .as_str()
                .expect("text")
                .starts_with("saved at 2027-")
        );
        assert!(host.world().images.is_empty() && !host.agent_stage("fix").exists());
        up(&host);
        assert_eq!(
            host.file("agent-fix", "/root/work").as_deref(),
            Some("mine")
        );
        assert_eq!(
            (
                host.ran("incus copy"),
                host.ran("device add agent-fix eth0")
            ),
            (1, 1),
            "the same disk and network card"
        );
        assert_eq!(host.ran("returns"), 1, "its identity is kept");
        let first = head(&host);
        down(&host);
        assert!(head(&host) > first);
        assert_eq!(host.world().nas.len(), 3, "the older save is gone");
    }

    #[test]
    fn another_machine_brings_it_back_with_its_owner_key_and_address() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        host.set_file("agent-fix", "/root/work", "mine");
        let before = host.agent("fix").expect("there");
        down(&host);
        let other = machine().nas_of(&host);
        up(&other);
        let after = other.agent("fix").expect("there");
        assert_eq!(
            (before.mac, before.ssh_key, before.owner),
            (after.mac, after.ssh_key, after.owner)
        );
        assert_eq!(
            other.file("agent-fix", "/root/work").as_deref(),
            Some("mine")
        );
        assert!(other.world().images.is_empty());
        // Back on the first machine, which still has its older copy.
        other.set_file("agent-fix", "/root/work", "newer");
        down(&other);
        let host = host.nas_of(&other);
        up(&host);
        assert_eq!(
            host.file("agent-fix", "/root/work").as_deref(),
            Some("newer")
        );
    }

    #[test]
    fn an_older_copy_goes_by_itself_but_never_unsaved_work() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        down(&host);
        host.world()
            .nas
            .insert("agents/vms/fix/head".into(), b"1900000000".into());
        write(&host.agent_file("fix", "unsaved"), "").expect("marked");
        assert!(
            host.agent_apply("fix")
                .expect_err("refused")
                .to_string()
                .contains("never saved")
        );
        assert!(
            host.agent_save_apply("fix")
                .expect_err("refused")
                .to_string()
                .contains("a newer one")
        );
        assert!(host.vm("agent-fix").is_some() && status(&host)["unsaved"] == true);
        remove(&host.agent_file("fix", "unsaved"));
        host.agent_idle().expect("looked");
        assert!(host.vm("agent-fix").is_none() && host.agent_names().is_empty());
    }

    #[test]
    fn a_save_that_fails_is_tried_again() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        host.agent_stop("fix", None).expect("stops");
        host.world().fail.push("incus publish".into());
        assert!(host.agent_save_apply("fix").is_err());
        assert!(
            status(&host)["save"]
                .as_str()
                .expect("text")
                .starts_with("failed: could not pack it")
                && status(&host)["unsaved"] == true
        );
        host.world().fail.clear();
        host.world().spawned.clear();
        host.agent_idle().expect("looked");
        assert_eq!(
            host.world().spawned,
            ["gh-console-agent-save@fix agent-save-apply fix"]
        );
        host.agent_save_apply("fix").expect("saved");
        assert_eq!(status(&host)["unsaved"], false);
    }

    #[test]
    fn one_nobody_uses_is_stopped_and_one_with_a_connection_is_not() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        host.pass(IDLE - 600);
        host.agent_idle().expect("looked");
        assert!(host.vm_runs("agent-fix"));
        host.pass(600);
        host.agent_run("fix", Some(MINE), b"{\"command\":\"true\"}")
            .expect("runs");
        host.agent_idle().expect("looked");
        assert!(host.vm_runs("agent-fix"));
        host.pass(IDLE);
        host.agent_idle().expect("looked");
        assert!(
            !host.vm_runs("agent-fix")
                && status(&host)["phase"]
                    .as_str()
                    .expect("text")
                    .contains("without use")
        );
        assert!(
            host.world()
                .spawned
                .iter()
                .any(|s| s.contains("agent-save-apply fix"))
        );
    }

    #[test]
    fn a_command_says_how_it_went() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        let run = |asked: Value| {
            host.agent_run("fix", Some(MINE), asked.to_string().as_bytes())
                .map(|t| serde_json::from_str::<Value>(&t).expect("json"))
        };
        let said = run(json!({ "command": "echo \"it's\" $HOME", "cwd": "/tmp" })).expect("runs");
        assert_eq!(
            (
                said["exit"].as_i64(),
                said["stdout"].as_str(),
                said["timed_out"].as_bool()
            ),
            (Some(0), Some("hello"), Some(false))
        );
        assert_eq!(
            run(json!({ "command": "exit 3" })).expect("runs")["exit"],
            3
        );
        assert!(
            host.world()
                .log
                .iter()
                .any(|l| l.contains("--cwd /tmp") && l.ends_with("bash -lc echo \"it's\" $HOME"))
        );
        for odd in [
            json!({}),
            json!({ "command": "" }),
            json!({ "command": "x", "cwd": "tmp" }),
            json!({ "command": "x", "timeout": 0 }),
        ] {
            assert!(run(odd).is_err());
        }
        host.agent_stop("fix", None).expect("stops");
        assert!(
            run(json!({ "command": "id" }))
                .expect_err("refused")
                .to_string()
                .contains("start it")
        );
    }

    #[test]
    fn deleting_is_for_good_and_for_that_one_only() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        down(&host);
        host.world()
            .nas
            .insert("agents/vms/other/head".into(), b"5".into());
        let elsewhere = machine().nas_of(&host);
        elsewhere
            .agent_delete("fix", Some(MINE))
            .expect("deleted from a machine without a copy");
        assert_eq!(
            elsewhere.world().nas.keys().collect::<Vec<_>>(),
            ["agents/vms/other/head"]
        );
        host.agent_delete("fix", Some(MINE)).expect("deleted");
        assert!(
            host.vm("agent-fix").is_none()
                && head(&host).is_none()
                && host.agent_names().is_empty()
        );
        assert!(host.agent_delete("fix", Some(MINE)).is_err());
    }

    /// GitHub lets the idle runner go.
    fn runner(host: &Pretend, state: &str) {
        host.on("curl", |_, cmd: &Cmd, _| {
            done(if cmd.line().contains("DELETE") {
                ""
            } else {
                "{\"runners\":[{\"name\":\"alpha\",\"id\":1}]}"
            })
        });
        remove(&host.paths.etc.join("drain-alpha"));
        let mut world = host.world();
        world.vms.insert(
            "job-alpha".into(),
            crate::fake::Vm {
                state: "RUNNING".into(),
                ..Default::default()
            },
        );
        world
            .journal
            .insert("gh-runner@alpha".into(), vec![format!("1 h s: {state}")]);
    }

    #[test]
    fn a_runner_is_paused_for_room_only_with_leave_and_takes_jobs_again() {
        let host = machine();
        runner(&host, "[alpha] listening for a job");
        assert!(
            make(&host, |_| ())
                .expect_err("refused")
                .to_string()
                .contains("beside its runners")
        );
        assert!(
            make(&host, |a| {
                a["may_pause"] = json!(true);
                a["memory"] = json!(40);
            })
            .is_err()
        );
        assert!(!host.draining("alpha"));
        make(&host, |a| a["may_pause"] = json!(true)).expect("made");
        assert!(host.draining("alpha") && host.vm("job-alpha").is_none());
        assert!(host.resume("alpha").is_err(), "not beside it");
        host.agent_stop("fix", None).expect("stops");
        assert!(!host.draining("alpha"));
    }

    #[test]
    fn a_running_job_is_waited_for_and_not_cut_off() {
        let host = machine();
        runner(&host, "Running job: build");
        host.on("journalctl", |world, _, _| {
            if world.now > 1_800_000_100 {
                world.vms.remove("job-alpha");
            }
            done("1 h s: Running job: build")
        });
        make(&host, |a| a["may_pause"] = json!(true)).expect("made");
        assert!(host.ran("delete -f job-alpha") == 0 && host.vm_runs("agent-fix"));
    }

    #[test]
    fn a_runner_you_paused_stays_paused() {
        let host = machine();
        make(&host, |a| a["may_pause"] = json!(true)).expect("made");
        host.agent_stop("fix", None).expect("stops");
        assert!(host.draining("alpha"));
    }

    #[test]
    fn one_that_can_not_be_made_leaves_nothing_but_why() {
        for (broken, says) in [
            ("incus copy", "could not copy base/golden"),
            ("in-vm login", "could not set up SSH"),
            ("incus start", "did not start"),
        ] {
            let host = machine();
            host.world().fail.push(broken.into());
            assert!(make(&host, |_| ()).is_err());
            assert!(host.vm("agent-fix").is_none() && host.agent_names().is_empty());
            assert!(
                status(&host)["state"] == "failed"
                    && status(&host)["phase"]
                        .as_str()
                        .expect("text")
                        .contains(says),
                "{broken}: {}",
                status(&host)["phase"]
            );
            host.world().fail.clear();
            make(&host, |_| ()).expect("the name is free again");
        }
    }

    #[test]
    fn why_one_could_not_be_made_can_be_put_away() {
        let host = machine();
        host.world().fail.push("incus copy".into());
        assert!(make(&host, |_| ()).is_err());
        assert!(host.agent_delete("fix", Some(MINE)).is_err());
        host.agent_delete("fix", None).expect("put away");
        assert_eq!(host.agents_status()["vms"], json!([]));
        assert!(host.agent_delete("fix", None).is_err(), "nothing is left");
    }

    #[test]
    fn while_the_nas_is_away_none_is_made_but_one_here_starts() {
        let host = machine();
        make(&host, |_| ()).expect("made");
        host.agent_stop("fix", None).expect("stops");
        host.world().nas_down = true;
        up(&host);
        assert!(
            host.agent_create(&asked(|a| a["name"] = json!("two")))
                .expect_err("refused")
                .to_string()
                .contains("the NAS does not say")
        );
    }

    #[test]
    fn without_a_nas_it_is_kept_where_it_is() {
        let host = machine();
        remove(&host.paths.etc.join("cache.env"));
        make(&host, |_| ()).expect("made");
        assert!(
            host.agent_stop("fix", Some(MINE))
                .expect("stops")
                .contains("kept here")
        );
        up(&host);
        host.agent_delete("fix", Some(MINE)).expect("deleted");
    }
}
