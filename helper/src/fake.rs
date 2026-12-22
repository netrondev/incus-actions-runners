//! A pretend host for tests: Incus, systemd, the NAS and the clock, all in memory. It knows the commands
//! this program gives and does to its own world what they would do; `on` adds or replaces any of them.

use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    ops::Deref,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::sys::{Cmd, Done, Host, Input, Output, Paths, Sys};

pub type Files = BTreeMap<String, Vec<u8>>;
type Answer = Box<dyn FnMut(&mut World, &Cmd, &[u8]) -> Done + Send>;

#[derive(Clone, Debug, Default)]
pub struct Vm {
    /// RUNNING or STOPPED.
    pub state: String,
    pub config: BTreeMap<String, String>,
    /// Device: its settings.
    pub devices: BTreeMap<String, BTreeMap<String, String>>,
    /// Its disk: what is in it, by path.
    pub files: Files,
    pub ephemeral: bool,
    pub snapshots: BTreeMap<String, Files>,
}

#[derive(Default)]
pub struct World {
    pub now: u64,
    pub vms: BTreeMap<String, Vm>,
    /// Images by alias: their disk.
    pub images: BTreeMap<String, Files>,
    /// Networks by name: their config.
    pub networks: BTreeMap<String, BTreeMap<String, String>>,
    /// ACLs by name, as Incus's API gives them.
    pub acls: BTreeMap<String, Value>,
    /// Custom storage volumes by name: their config (`user.…`).
    pub volumes: BTreeMap<String, BTreeMap<String, String>>,
    /// Units by name: what `systemctl is-active` says.
    pub units: BTreeMap<String, String>,
    /// Units this program started for itself, with their arguments: "gh-console-gpu gpu-apply".
    pub spawned: Vec<String>,
    /// What units wrote to the journal, as `journalctl -o short-unix` lines.
    pub journal: BTreeMap<String, Vec<String>>,
    /// The NAS, by path under its module: "agents/vms/fix/head".
    pub nas: Files,
    pub nas_down: bool,
    /// Every command that was run, as one line.
    pub log: Vec<String>,
    /// Whether a job's hook was told to let the job go on.
    pub released: bool,
    /// Commands that contain one of these fail.
    pub fail: Vec<String>,
}

pub struct Fake {
    world: Arc<Mutex<World>>,
    answers: Arc<Mutex<HashMap<String, Answer>>>,
}

/// A `Host` on a pretend machine, with its files in a temporary folder.
pub struct Pretend {
    pub host: Host,
    world: Arc<Mutex<World>>,
    answers: Arc<Mutex<HashMap<String, Answer>>>,
    _dir: TempDir,
}

impl Deref for Pretend {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.host
    }
}

pub fn done(text: impl Into<String>) -> Done {
    Done {
        code: Some(0),
        stdout: text.into().into_bytes(),
        stderr: Vec::new(),
    }
}
pub fn failed(code: i32, why: &str) -> Done {
    Done {
        code: Some(code),
        stdout: Vec::new(),
        stderr: why.as_bytes().to_vec(),
    }
}

impl Pretend {
    /// A host with these runner slots, each listening for a job in its VM `job-<slot>`.
    pub fn new(slots: &[&str]) -> Self {
        let dir = tempfile::tempdir().expect("a temporary folder");
        let paths = Paths::under(&dir.path().display().to_string());
        for folder in [
            &paths.etc,
            &paths.opt,
            &paths.run,
            &paths.lib,
            &paths.proc,
            &paths.stage,
        ] {
            fs::create_dir_all(folder).expect("a folder");
        }
        fs::write(paths.proc.join("meminfo"), "MemTotal:   33554432 kB\n").expect("meminfo");
        fs::write(
            paths.etc.join("config.env"),
            "GH_SCOPE=orgs/x\nGOLDEN=base/golden\nLABELS=self-hosted,linux\nVM_CPU=8\nVM_MEMORY=24GiB\n",
        )
        .expect("config.env");
        fs::create_dir_all(paths.proc.join("self")).expect("a folder");
        fs::write(&paths.this, "the program").expect("the program");
        fs::write(paths.etc.join("token"), "secret\n").expect("token");
        let mut world = World {
            now: 1_800_000_000,
            ..World::default()
        };
        let bridge = [
            ("ipv4.address", "10.77.0.1/24"),
            ("security.acls", "runner-egress"),
            ("security.acls.default.egress.action", "allow"),
        ];
        world.networks.insert(
            "incusbr0".into(),
            bridge.map(|(k, v)| (k.into(), v.into())).into(),
        );
        world.vms.insert(
            "base".into(),
            Vm {
                state: "STOPPED".into(),
                ..Vm::default()
            },
        );
        for slot in slots {
            world
                .units
                .insert(format!("gh-runner@{slot}.service"), "active".into());
            world.vms.insert(
                format!("job-{slot}"),
                Vm {
                    state: "RUNNING".into(),
                    ephemeral: true,
                    ..Vm::default()
                },
            );
            world.journal.insert(
                format!("gh-runner@{slot}"),
                vec![format!("100 h s: [{slot}] listening for a job")],
            );
        }
        let world = Arc::new(Mutex::new(world));
        let answers = Arc::new(Mutex::new(HashMap::new()));
        let fake = Fake {
            world: Arc::clone(&world),
            answers: Arc::clone(&answers),
        };
        Self {
            host: Host {
                sys: Box::new(fake),
                paths,
                known: Mutex::default(),
            },
            world,
            answers,
            _dir: dir,
        }
    }

    /// Lets this machine read and write the NAS.
    pub fn with_nas(self) -> Self {
        let secret = self.paths.etc.join("nas.secret").display().to_string();
        let env = format!(
            "CACHE_SHARE_READ=rsync://r@nas/ci/caches\nCACHE_SHARE_READ_SECRET={secret}\nCACHE_SHARE_WRITE=rsync://p@nas/ci-publish/caches\nCACHE_SHARE_WRITE_SECRET={secret}\n"
        );
        fs::write(self.paths.etc.join("cache.env"), env).expect("cache.env");
        self
    }

    /// The same NAS, seen from another machine.
    pub fn nas_of(self, other: &Pretend) -> Self {
        let nas = other.world().nas.clone();
        self.world().nas = nas;
        self
    }

    /// The way to this same machine, for a `Host` of one's own.
    pub fn sys_again(&self) -> Box<dyn Sys> {
        Box::new(Fake {
            world: Arc::clone(&self.world),
            answers: Arc::clone(&self.answers),
        })
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().expect("the pretend world")
    }

    /// Answers a program, or an Incus command ("incus file"), instead of what is built in. It is given
    /// the command and all of its input.
    pub fn on(
        &self,
        program: &str,
        answer: impl FnMut(&mut World, &Cmd, &[u8]) -> Done + Send + 'static,
    ) {
        self.answers
            .lock()
            .expect("the answers")
            .insert(program.into(), Box::new(answer));
    }

    /// How often a command like this was run.
    pub fn ran(&self, part: &str) -> usize {
        self.world().log.iter().filter(|l| l.contains(part)).count()
    }
    pub fn file(&self, vm: &str, path: &str) -> Option<String> {
        let world = self.world();
        world
            .vms
            .get(vm)?
            .files
            .get(path)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
    pub fn set_file(&self, vm: &str, path: &str, content: &str) {
        let mut world = self.world();
        let vm = world.vms.get_mut(vm).expect("the VM");
        vm.files.insert(path.into(), content.into());
    }
    pub fn pass(&self, seconds: u64) {
        self.world().now += seconds;
    }
}

impl Sys for Fake {
    fn run(&self, cmd: &Cmd) -> io::Result<Done> {
        let input = match &cmd.stdin {
            Input::Nothing | Input::Ours => Vec::new(),
            Input::Bytes(bytes) => bytes.clone(),
            Input::File(path) => fs::read(path)?,
            Input::From(source) => {
                let done = self.run(source)?;
                if !done.ok() {
                    return Ok(done);
                }
                done.stdout
            }
        };
        let mut world = self.world.lock().expect("the pretend world");
        let line = cmd.line();
        world.log.push(line.clone());
        let broken = world.fail.iter().any(|f| line.contains(f.as_str()));
        let mut answers = self.answers.lock().expect("the answers");
        let two = cmd
            .argv
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        let key = if answers.contains_key(&two) {
            two
        } else {
            cmd.argv[0].clone()
        };
        let mut done = if broken {
            failed(1, "made to fail")
        } else if let Some(answer) = answers.get_mut(&key) {
            answer(&mut world, cmd, &input)
        } else {
            world.answer(cmd, &input)
        };
        if let Output::File(path) = &cmd.stdout {
            fs::write(path, std::mem::take(&mut done.stdout))?;
        }
        Ok(done)
    }

    fn follow(&self, cmd: &Cmd, line: &mut dyn FnMut(&str)) -> io::Result<Option<i32>> {
        let done = self.run(cmd)?;
        for text in String::from_utf8_lossy(&done.stdout).lines() {
            self.world.lock().expect("the pretend world").released = false;
            line(text);
            // A job's first step waits for its hook, for two seconds of the tests' time at most.
            for _ in 0..if text.contains("Running job:") {
                400
            } else {
                0
            } {
                if self.world.lock().expect("the pretend world").released {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(done.code)
    }

    fn now(&self) -> u64 {
        self.world.lock().expect("the pretend world").now
    }

    fn sleep(&self, time: Duration) {
        self.world.lock().expect("the pretend world").now += time.as_secs().max(1);
    }
}

/// What a disk or folder is in a file: JSON, so a test can also look into it.
fn pack(files: &Files) -> Vec<u8> {
    serde_json::to_vec(files).expect("files")
}

impl World {
    pub fn answer(&mut self, cmd: &Cmd, input: &[u8]) -> Done {
        let argv: Vec<&str> = cmd.argv.iter().map(String::as_str).collect();
        match argv[0] {
            "incus" => self.incus(&argv[1..], input),
            "systemctl" => self.systemctl(&argv[1..]),
            "systemd-run" => {
                let unit = argv
                    .iter()
                    .find_map(|a| a.strip_prefix("--unit="))
                    .unwrap_or_default();
                let after = argv
                    .iter()
                    .position(|a| a.ends_with("runner-helper"))
                    .map_or(0, |i| i + 1);
                self.spawned
                    .push(format!("{unit} {}", argv[after..].join(" ")));
                done("")
            }
            "journalctl" => {
                let unit = argv
                    .iter()
                    .find(|a| a.starts_with("gh-"))
                    .map_or("", |u| u.trim_end_matches(".service"));
                done(
                    self.journal
                        .get(unit)
                        .map_or(String::new(), |l| l.join("\n")),
                )
            }
            "rsync" => self.rsync(&argv[1..]),
            "ip" => match argv[1..].join(" ").as_str() {
                route if route.contains("route get") => {
                    done("1.1.1.1 via 192.168.7.1 dev eth9 src 192.168.7.5 uid 0")
                }
                link if link.contains("link show") => {
                    let there = argv.last().is_some_and(|n| self.networks.contains_key(*n));
                    if there {
                        done("")
                    } else {
                        failed(1, "does not exist")
                    }
                }
                _ => done(""),
            },
            "nproc" => done("12"),
            "df" => done("Avail\n900000000000"),
            _ => done(""),
        }
    }

    fn systemctl(&mut self, argv: &[&str]) -> Done {
        match argv {
            ["is-active", .., unit] => match self
                .units
                .get(*unit)
                .or_else(|| self.units.get(&format!("{unit}.service")))
            {
                Some(state) => done(state.clone()),
                None => Done {
                    code: Some(3),
                    ..done("inactive")
                },
            },
            ["list-units" | "list-unit-files", pattern, ..] => {
                let (start, end) = pattern.split_once('*').unwrap_or((pattern, ""));
                let ours = self
                    .units
                    .iter()
                    .filter(|(name, _)| name.starts_with(start) && name.ends_with(end));
                done(
                    ours.map(|(name, state)| format!("{name} loaded {state} running\n"))
                        .collect::<String>(),
                )
            }
            ["stop", unit] => {
                self.units.remove(*unit);
                done("")
            }
            _ => done(""),
        }
    }

    fn incus(&mut self, argv: &[&str], input: &[u8]) -> Done {
        let missing = |what: &str| failed(1, &format!("Error: {what} not found"));
        match argv {
            ["list", name, "-c", "s", "-f", "csv"] => {
                let name = name.trim_start_matches('^').trim_end_matches('$');
                done(
                    self.vms
                        .get(name)
                        .map_or(String::new(), |vm| vm.state.clone()),
                )
            }
            ["copy", from, to, rest @ ..] => {
                let (vm, snapshot) = from.split_once('/').unwrap_or((from, ""));
                let Some(vm) = self.vms.get(vm) else {
                    return missing("instance");
                };
                let files = vm.snapshots.get(snapshot).unwrap_or(&vm.files).clone();
                let ephemeral = rest.contains(&"--ephemeral");
                self.vms.insert(
                    (*to).into(),
                    Vm {
                        state: "STOPPED".into(),
                        files,
                        ephemeral,
                        ..Vm::default()
                    },
                );
                done("")
            }
            ["init", rest @ ..] => {
                let names: Vec<_> = rest.iter().filter(|a| !a.starts_with('-')).collect();
                let [image, vm, ..] = names[..] else {
                    return missing("name");
                };
                let Some(files) = self
                    .images
                    .get(*image)
                    .cloned()
                    .or_else(|| image.starts_with("images:").then(Files::new))
                else {
                    return missing("image");
                };
                self.vms.insert(
                    (*vm).into(),
                    Vm {
                        state: "STOPPED".into(),
                        files,
                        ..Vm::default()
                    },
                );
                done("")
            }
            ["start", name] => self.vm(name, |vm| vm.state = "RUNNING".into()),
            ["stop", rest @ ..] => {
                let Some(name) = rest
                    .iter()
                    .find(|a| !a.starts_with('-') && a.parse::<u64>().is_err())
                else {
                    return missing("name");
                };
                let done = self.vm(name, |vm| vm.state = "STOPPED".into());
                if self.vms.get(*name).is_some_and(|vm| vm.ephemeral) {
                    self.vms.remove(*name);
                }
                done
            }
            ["delete", rest @ ..] => {
                let Some(name) = rest.iter().find(|a| !a.starts_with('-')) else {
                    return missing("name");
                };
                match self.vms.remove(*name) {
                    Some(_) => done(""),
                    None => missing("instance"),
                }
            }
            ["config", "set", name, pairs @ ..] => {
                let pairs: Vec<_> = pairs
                    .iter()
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                self.vm(name, |vm| vm.config.extend(pairs))
            }
            ["config", "get", name, key] => match self.vms.get(*name) {
                Some(vm) => done(vm.config.get(*key).cloned().unwrap_or_default()),
                None => missing("instance"),
            },
            [
                "config",
                "device",
                "override" | "add",
                name,
                device,
                kind,
                pairs @ ..,
            ] => {
                let mut settings: BTreeMap<_, _> = pairs
                    .iter()
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                settings.insert("type".into(), (*kind).into());
                let device = (*device).to_owned();
                self.vm(name, |vm| drop(vm.devices.insert(device, settings)))
            }
            ["config", "device", "remove", name, device] => match self
                .vms
                .get_mut(*name)
                .and_then(|vm| vm.devices.remove(*device))
            {
                Some(_) => done(""),
                None => missing("device"),
            },
            ["config", "device", "get", name, device, key] => {
                match self.vms.get(*name).and_then(|vm| vm.devices.get(*device)) {
                    Some(d) => done(d.get(*key).cloned().unwrap_or_default()),
                    None => missing("device"),
                }
            }
            ["exec", name, rest @ ..] => {
                let Some(vm) = self.vms.get(*name) else {
                    return missing("instance");
                };
                if vm.state != "RUNNING" {
                    return failed(1, "Error: Instance is not running");
                }
                let after = rest.iter().position(|a| *a == "--").map_or(0, |i| i + 1);
                match &rest[after..] {
                    ["cat", path] => match vm.files.get(*path) {
                        Some(content) => Done {
                            stdout: content.clone(),
                            ..done("")
                        },
                        None => failed(1, "No such file or directory"),
                    },
                    _ => done(""),
                }
            }
            ["file", "push", rest @ ..] => {
                let Some((name, path)) = rest.last().and_then(|to| to.split_once('/')) else {
                    return missing("path");
                };
                let (path, content) = (format!("/{path}"), input.to_vec());
                self.vm(name, |vm| drop(vm.files.insert(path, content)))
            }
            ["snapshot", "create", name, snapshot, ..] => {
                let snapshot = (*snapshot).to_owned();
                self.vm(name, |vm| {
                    drop(vm.snapshots.insert(snapshot, vm.files.clone()))
                })
            }
            ["snapshot", "delete", name, snapshot] => {
                self.vm(name, |vm| drop(vm.snapshots.remove(*snapshot)))
            }
            ["snapshot", "restore", name, snapshot] => self.vm(name, |vm| {
                if let Some(files) = vm.snapshots.get(*snapshot) {
                    vm.files = files.clone();
                }
            }),
            ["publish", from, "--alias", alias, ..] => {
                let (vm, snapshot) = from.split_once('/').unwrap_or((from, ""));
                let Some(vm) = self.vms.get(vm) else {
                    return missing("instance");
                };
                let files = vm.snapshots.get(snapshot).unwrap_or(&vm.files).clone();
                self.images.insert((*alias).into(), files);
                done("")
            }
            ["image", "export", alias, to] => match self.images.get(*alias) {
                Some(files) => match fs::write(Path::new(to).join("0123abcd.tar.zst"), pack(files))
                {
                    Ok(()) => done(""),
                    Err(e) => failed(1, &e.to_string()),
                },
                None => missing("image"),
            },
            ["image", "import", file, "--alias", alias, ..] => match fs::read(file)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
            {
                Some(files) => {
                    self.images.insert((*alias).into(), files);
                    done("")
                }
                None => failed(1, "Error: not an image"),
            },
            ["image", "delete", alias] => match self.images.remove(*alias) {
                Some(_) => done(""),
                None => missing("image"),
            },
            ["storage", "volume", "copy", from, to, ..] => {
                let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
                match self.volumes.get(&name(from)).cloned() {
                    Some(config) => {
                        self.volumes.insert(name(to), config);
                        done("")
                    }
                    None => missing("volume"),
                }
            }
            ["storage", "volume", what, _pool, name, rest @ ..] => self.volume(what, name, rest),
            ["network", "get", name, key] => done(
                self.networks
                    .get(*name)
                    .and_then(|n| n.get(*key))
                    .cloned()
                    .unwrap_or_default(),
            ),
            ["network", "show", name] => {
                if self.networks.contains_key(*name) {
                    done("")
                } else {
                    missing("network")
                }
            }
            ["network", "create" | "set", name, pairs @ ..] => {
                let pairs = pairs
                    .iter()
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()));
                self.networks
                    .entry((*name).into())
                    .or_default()
                    .extend(pairs);
                done("")
            }
            ["network", "acl", what, name, ..] => match *what {
                "show" => {
                    if self.acls.contains_key(*name) {
                        done("")
                    } else {
                        missing("ACL")
                    }
                }
                "delete" => match self.acls.remove(*name) {
                    Some(_) => done(""),
                    None => missing("ACL"),
                },
                "create" => {
                    self.acls
                        .insert((*name).into(), json!({ "egress": [], "ingress": [] }));
                    done("")
                }
                "edit" => match serde_json::from_slice(input) {
                    Ok(acl) => {
                        self.acls.insert((*name).into(), acl);
                        done("")
                    }
                    Err(e) => failed(1, &e.to_string()),
                },
                _ => done(""),
            },
            ["query", path] => self.query(path),
            _ => done(""),
        }
    }

    fn vm(&mut self, name: &str, change: impl FnOnce(&mut Vm)) -> Done {
        match self.vms.get_mut(name) {
            Some(vm) => {
                change(vm);
                done("")
            }
            None => failed(1, "Error: Instance not found"),
        }
    }

    fn volume(&mut self, what: &str, name: &str, rest: &[&str]) -> Done {
        let there = self.volumes.contains_key(name);
        let missing = failed(1, "Error: Storage volume not found");
        match what {
            "create" if there => failed(1, "Error: already exists"),
            "create" => {
                self.volumes.insert(name.into(), BTreeMap::new());
                done("")
            }
            "show" if there => done(""),
            "delete" if there => {
                self.volumes.remove(name);
                done("")
            }
            "rename" if there => {
                let config = self.volumes.remove(name).unwrap_or_default();
                self.volumes.insert(rest[0].into(), config);
                done("")
            }
            "get" if there => done(self.volumes[name].get(rest[0]).cloned().unwrap_or_default()),
            "set" if there => {
                let pairs = rest
                    .iter()
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()));
                self.volumes.entry(name.into()).or_default().extend(pairs);
                done("")
            }
            _ => missing,
        }
    }

    fn query(&mut self, path: &str) -> Done {
        let (path, _) = path.split_once('?').unwrap_or((path, ""));
        let answer = match path.trim_start_matches("/1.0/").split('/').collect::<Vec<_>>()[..] {
            ["instances"] => Value::from_iter(self.vms.iter().map(|(name, vm)| {
                let status = if vm.state == "RUNNING" { "Running" } else { "Stopped" };
                json!({ "name": name, "status": status, "type": "virtual-machine", "config": vm.config, "expanded_config": vm.config,
                    "expanded_devices": vm.devices, "state": null })
            })),
            ["networks", name] => match self.networks.get(name) {
                Some(config) => json!({ "name": name, "config": config }),
                None => return failed(1, "Error: Network not found"),
            },
            ["network-acls", name] => match self.acls.get(name) {
                Some(acl) => acl.clone(),
                None => return failed(1, "Error: Network ACL not found"),
            },
            ["storage-pools", _, "resources"] => json!({ "space": { "total": 100, "used": 5 } }),
            _ => json!([]),
        };
        done(answer.to_string())
    }

    /// Copies between a folder here and the NAS, or lists a folder of the NAS.
    fn rsync(&mut self, argv: &[&str]) -> Done {
        if self.nas_down {
            return failed(10, "rsync: connection refused");
        }
        let remote = |p: &str| {
            p.strip_prefix("rsync://")
                .and_then(|p| p.splitn(3, '/').nth(2))
                .map(str::to_owned)
        };
        let flag = |f: &str| argv.iter().any(|a| a.starts_with(f));
        let places: Vec<&str> = argv
            .iter()
            .copied()
            .filter(|a| !a.starts_with('-'))
            .collect();
        let under = |nas: &Files, dir: &str| -> Vec<(String, Vec<u8>)> {
            nas.iter()
                .filter_map(|(p, b)| Some((p.strip_prefix(dir)?.to_owned(), b.clone())))
                .collect()
        };
        match places[..] {
            [from] => {
                let from = remote(from).unwrap_or_default();
                if let Some(content) = self.nas.get(&from) {
                    return done(format!(
                        "-rw-r--r-- {} 2026/01/02 03:04:05 {}",
                        content.len(),
                        from.rsplit('/').next().unwrap_or_default()
                    ));
                }
                let dir = format!("{}/", from.trim_end_matches('/'));
                let mut names: Vec<_> = under(&self.nas, &dir)
                    .into_iter()
                    .map(|(p, b)| match p.split_once('/') {
                        Some((folder, _)) => {
                            format!("drwxr-xr-x 4096 2026/01/02 03:04:05 {folder}")
                        }
                        None => format!("-rw-r--r-- {} 2026/01/02 03:04:05 {p}", b.len()),
                    })
                    .collect();
                names.dedup();
                if names.is_empty() {
                    failed(23, "No such file or directory")
                } else {
                    done(names.join("\n"))
                }
            }
            [from, to] => match (remote(from), remote(to)) {
                (Some(from), None) => {
                    let target = Path::new(to);
                    if let Some(content) = self.nas.get(&from) {
                        let file = if to.ends_with('/') {
                            target.join(from.rsplit('/').next().unwrap_or_default())
                        } else {
                            target.into()
                        };
                        return fs::write(file, content)
                            .map_or_else(|e| failed(11, &e.to_string()), |()| done(""));
                    }
                    let files = under(&self.nas, &from);
                    if files.is_empty() || !from.ends_with('/') {
                        return failed(23, "No such file or directory");
                    }
                    for (path, content) in files {
                        let file = target.join(path);
                        let _ = fs::create_dir_all(file.parent().expect("a folder"));
                        let _ = fs::write(file, content);
                    }
                    done("")
                }
                (None, Some(to)) => {
                    // --include=/NAME/ with an empty folder deletes that one; see nas.rs.
                    if let Some(name) = argv
                        .iter()
                        .find_map(|a| a.strip_prefix("--include=/"))
                        .filter(|_| flag("--delete"))
                    {
                        let gone = format!("{to}{}/", name.trim_end_matches(['/', '*']));
                        self.nas.retain(|p, _| !p.starts_with(&gone));
                        return done("");
                    }
                    let source = Path::new(from);
                    if source.is_file() {
                        let path = if to.ends_with('/') {
                            format!(
                                "{to}{}",
                                source.file_name().expect("a name").to_string_lossy()
                            )
                        } else {
                            to
                        };
                        self.nas.insert(path, fs::read(source).expect("the file"));
                        return done("");
                    }
                    let mut files = Files::new();
                    gather(source, "", &mut files);
                    files.retain(|p, _| !p.rsplit('/').next().unwrap_or_default().starts_with('.'));
                    if flag("--delete") {
                        self.nas.retain(|p, _| {
                            p.strip_prefix(&to).is_none_or(|p| files.contains_key(p))
                        });
                    }
                    self.nas
                        .extend(files.into_iter().map(|(p, b)| (format!("{to}{p}"), b)));
                    done("")
                }
                _ => failed(1, "the pretend rsync copies to or from the NAS"),
            },
            _ => failed(1, "the pretend rsync has one or two places"),
        }
    }
}

fn gather(dir: &Path, prefix: &str, files: &mut Files) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        match entry.path() {
            path if path.is_dir() => gather(&path, &format!("{name}/"), files),
            path => drop(files.insert(name, fs::read(path).unwrap_or_default())),
        }
    }
}
