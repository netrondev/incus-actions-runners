//! What this program does inside a job VM, where the host puts a copy of it.
//!
//! The job's cache volume is mounted, filled and packed here and never on the host: a job can write
//! anything to it, and a host that mounts or unpacks what a job wrote could be attacked through it.
//!
//! The volume holds everything that makes the next build incremental, kept together so the sources'
//! timestamps and the build folder always belong to each other:
//!   ci-target/        -> ~/ci-target            (cargo target dirs; the runner's is ci-target/<runner name>)
//!   workspace/<repo>/ -> ~/actions-runner/_work/<repo>/<repo>   (the checkout)
//!   cargo/            -> ~/.cargo               (registry, git checkouts, installed tools)
//!   rustup/           -> ~/.rustup              (toolchains)

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{plain_name, read_text},
    sys::{Cmd, Host, Input, Output},
};

/// Where the host puts this program.
pub const PROGRAM: &str = "/opt/ci-cache/runner-helper";
/// The runner only takes hooks that are scripts. They never fail the job.
pub const HOOKS: [(&str, &str); 2] = [
    (
        "/opt/ci-cache/hook.sh",
        "#!/bin/sh\n/opt/ci-cache/runner-helper in-vm job-started || true\n",
    ),
    (
        "/opt/ci-cache/job-completed.sh",
        "#!/bin/sh\n/opt/ci-cache/runner-helper in-vm job-completed || true\n",
    ),
];
/// The runner's hint to the host about which run this is.
pub const REQUEST: &str = "/home/runner/.ci-cache-request";
const DISK: &str = "/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_incus_cache";
const HOUR: u64 = 3600;

pub struct Inside<'a> {
    pub host: &'a Host,
    /// The VM's own, but in tests.
    root: PathBuf,
}

impl<'a> Inside<'a> {
    pub fn real(host: &'a Host) -> Self {
        Self {
            host,
            root: "/".into(),
        }
    }
}

impl Inside<'_> {
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
    fn text(&self, path: &str) -> String {
        self.at(path).display().to_string()
    }

    /// Lets the waiting hook, and with it the job, go on.
    pub fn release(&self, message: &str) -> Result<()> {
        let ready = self.at("/run/ci-cache/ready");
        fs::create_dir_all(ready.parent().context("a folder")?)?;
        // In one step: the hook reads it as soon as it is there.
        let new = ready.with_extension("new");
        fs::write(&new, format!("{message}\n"))?;
        Ok(fs::rename(new, ready)?)
    }

    /// The runner's job-started hook, run as `runner` before the job's first step. It tells the host which
    /// run this job belongs to and waits for the host to mount the job's cache volume. What it writes is
    /// only a hint: the host asks GitHub what this runner is running. Without a cache the job runs cold.
    pub fn job_started(&self, env: impl Fn(&str) -> Option<String>) -> Result<String> {
        let get = |name: &str| env(name).unwrap_or_default();
        let attempt = env("GITHUB_RUN_ATTEMPT").unwrap_or_else(|| "1".into());
        let text = format!(
            "repo={}\nrun={}\nattempt={attempt}\n",
            get("GITHUB_REPOSITORY"),
            get("GITHUB_RUN_ID")
        );
        crate::host::write(&self.at(REQUEST), text)?;
        let wait: u64 = get("CI_CACHE_WAIT").parse().unwrap_or(120);
        for _ in 0..wait * 2 {
            let ready = read_text(&self.at("/run/ci-cache/ready"));
            if !ready.is_empty() {
                return Ok(format!("ci-cache: {}", ready.trim_end()));
            }
            self.host.sys.sleep(Duration::from_millis(500));
        }
        Ok(format!(
            "ci-cache: the host did not answer in {wait}s; running without a build cache"
        ))
    }

    /// The runner's job-completed hook. If the VM's kernel killed a process for memory during the job, this
    /// says so in the job's log and as an error on the run, so a job that died of it doesn't end with only
    /// "The operation was canceled" or a bare SIGKILL.
    pub fn job_completed(&self) -> String {
        let log = self
            .host
            .run(&cmd![
                "sudo",
                "-n",
                "journalctl",
                "-k",
                "--no-pager",
                "-o",
                "short-iso"
            ])
            .text();
        let meminfo = read_text(&self.at("/proc/meminfo"));
        let gb = |name: &str| {
            let line = meminfo.lines().find_map(|l| l.strip_prefix(name));
            line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0)
                / 1_048_576
        };
        let has = format!("{} GB RAM + {} GB swap", gb("MemTotal:"), gb("SwapTotal:"));
        let mut out = String::new();
        for line in log
            .lines()
            .filter(|l| l.contains("Out of memory: Killed process"))
        {
            let when = line.split(' ').next().unwrap_or_default();
            let name = line
                .split_once('(')
                .and_then(|(_, rest)| rest.split_once(')'))
                .map_or("a process", |(name, _)| name);
            let rss = line
                .split_once("anon-rss:")
                .and_then(|(_, rest)| rest.split_once("kB")?.0.parse::<u64>().ok());
            out += &format!(
                "::error title=Out of memory: {name} was killed::The job VM ({has}) ran out of memory at {when} and its kernel killed '{name}', which held {} GB. For a cargo test binary the name is <test target>-<hash>, cut to 15 characters; the tests of that binary with no result in the log were the ones running.\n",
                rss.unwrap_or(0) / 1_048_576
            );
        }
        if !out.is_empty() {
            let tells = |l: &&str| {
                ["invoked oom-killer", "Out of memory", "oom-kill:"]
                    .iter()
                    .any(|w| l.contains(w))
            };
            let lines: Vec<_> = log.lines().filter(tells).collect();
            out += "Kernel log:\n";
            lines[lines.len().saturating_sub(12)..]
                .iter()
                .for_each(|l| out += &format!("{l}\n"));
        }
        out
    }

    /// Mounts the volume the host attached as the disk `cache` and puts its folders where the job expects
    /// them, then lets the job go on. `unpack` fills a new volume first, from an archive on this program's
    /// input (another host's cache, by way of the NAS). `hold` leaves the job waiting, so the host can copy
    /// the volume as it is before the job changes it.
    pub fn mount(
        &self,
        repo: &str,
        runner: &str,
        message: &str,
        unpack: bool,
        hold: bool,
    ) -> Result<()> {
        let done = self.mounted(repo, runner, unpack);
        match &done {
            Ok(()) if hold => {}
            Ok(()) => self.release(message)?,
            Err(e) => self.release(&format!("no cache: {e}"))?,
        }
        done
    }

    fn mounted(&self, repo: &str, runner: &str, unpack: bool) -> Result<()> {
        ensure!(plain_name(repo) && plain_name(runner), "bad arguments");
        let (disk, cache) = (self.text(DISK), self.text("/mnt/ci-cache"));
        for i in 0.. {
            if Path::new(&disk).exists() {
                break;
            }
            ensure!(i < 100, "the cache disk did not appear");
            self.host.sys.sleep(Duration::from_millis(200));
        }
        if !self.host.ok(&cmd!["blkid", &disk]) {
            let new = cmd!["mkfs.ext4", "-q", "-L", "ci-cache", "-m", "0", &disk];
            self.host
                .must(&new, "the new cache disk could not be formatted")?;
        }
        fs::create_dir_all(&cache)?;
        // discard: blocks of deleted files go back to the host's thin pool, so a volume stays as large as its
        // contents rather than everything ever written to it.
        let mount = cmd!["mount", "-o", "noatime,discard", &disk, &cache];
        self.host.must(&mount, "the cache disk does not mount")?;
        if unpack {
            let mut zstd = cmd!["zstd", "-dc", "-q"];
            zstd.stdin = Input::Ours;
            let tar = cmd!["tar", "-C", &cache, "-xpf", "-", "--numeric-owner"]
                .fed_by(zstd)
                .limit(2 * HOUR);
            self.host.must(&tar, "the shared cache did not unpack")?;
        }
        let home = self.text("/home/runner");
        let (target, work) = (
            format!("{cache}/ci-target"),
            format!("{cache}/workspace/{repo}"),
        );
        // What a new volume lacks starts as the base image's own copy.
        for name in ["cargo", "rustup"] {
            if !Path::new(&cache).join(name).is_dir() {
                let copy = cmd![
                    "cp",
                    "-a",
                    format!("{home}/.{name}"),
                    format!("{cache}/{name}")
                ];
                self.host
                    .must(&copy, &format!("{name} could not be copied to the cache"))?;
            }
        }
        for dir in [target.clone(), format!("{cache}/workspace"), work.clone()] {
            if !Path::new(&dir).is_dir() {
                self.host.must(
                    &cmd!["install", "-d", "-o", "runner", "-g", "runner", dir],
                    "a folder could not be made",
                )?;
            }
        }
        // Workflows build in ~/ci-target/$RUNNER_NAME; the folder moves to whichever runner has the volume.
        let target_dir = Path::new(&target);
        let label = target_dir.join(".runner-name");
        let old = read_text(&label).trim().to_owned();
        if plain_name(&old)
            && old != runner
            && target_dir.join(&old).is_dir()
            && !target_dir.join(runner).exists()
        {
            fs::rename(target_dir.join(&old), target_dir.join(runner))?;
        }
        // (A job could have left a link here that leads out of the volume.)
        match fs::remove_file(&label) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                bail!("the cache's label can't be replaced: {e}")
            }
            _ => fs::write(&label, format!("{runner}\n"))?,
        }
        let checkout = format!("{home}/actions-runner/_work/{repo}/{repo}");
        self.host.must(
            &cmd!["runuser", "-u", "runner", "--", "mkdir", "-p", &checkout],
            "the checkout's folder could not be made",
        )?;
        let places = [
            (target, format!("{home}/ci-target")),
            (format!("{cache}/cargo"), format!("{home}/.cargo")),
            (format!("{cache}/rustup"), format!("{home}/.rustup")),
            (work, checkout),
        ];
        for (from, to) in places {
            self.host.must(
                &cmd!["mount", "--bind", from, to],
                "the cache's folders could not be put in place",
            )?;
        }
        Ok(())
    }

    /// Sets an agent VM up to be logged in to: its name, an identity of its own when it is `new` (two copies
    /// of one VM would ask for the same address), and SSH as root with this key and no password. One that
    /// returns keeps the identity it had. Says its address and host key.
    pub fn login(&self, name: &str, key: &str, new: bool) -> Result<Value> {
        let must = |cmd: &Cmd, or: &str| {
            self.host.must(
                &cmd.clone()
                    .env("DEBIAN_FRONTEND", "noninteractive")
                    .env("NEEDRESTART_SUSPEND", "1"),
                or,
            )
        };
        ensure!(plain_name(name) && !key.contains('\n'), "bad arguments");
        if new {
            must(
                &cmd!["hostnamectl", "set-hostname", name],
                "its name could not be set",
            )?;
            let hosts = read_text(&self.at("/etc/hosts"));
            let others: String = hosts
                .lines()
                .filter(|l| !l.starts_with("127.0.1.1"))
                .map(|l| format!("{l}\n"))
                .collect();
            fs::write(self.at("/etc/hosts"), format!("{others}127.0.1.1 {name}\n"))?;
            for entry in fs::read_dir(self.at("/etc/ssh"))
                .into_iter()
                .flatten()
                .flatten()
            {
                if entry.file_name().to_string_lossy().starts_with("ssh_host_") {
                    fs::remove_file(entry.path())?;
                }
            }
            let mark = self.at("/etc/agent-vm");
            if mark.exists() {
                // A copy of another one, which has another VM's identity.
                for file in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
                    crate::host::remove(&self.at(file));
                }
                must(
                    &cmd!["systemd-machine-id-setup"],
                    "it could not get an identity of its own",
                )?;
                self.host.run(&cmd![
                    "systemctl",
                    "stop",
                    "systemd-networkd.socket",
                    "systemd-networkd"
                ]);
                self.host
                    .run(&cmd!["ip", "addr", "flush", "scope", "global"]);
                must(
                    &cmd!["systemctl", "start", "systemd-networkd"],
                    "its network did not start again",
                )?;
            }
            fs::write(mark, "")?;
        }
        let address = (0..30).find_map(|i| {
            if i > 0 {
                self.host.sleep(1);
            }
            self.address()
        });
        ensure!(address.is_some(), "no address from the network's DHCP");
        let has = |program: &str| self.at(program).exists();
        for attempt in 1.. {
            if has("/usr/sbin/sshd") && has("/usr/sbin/avahi-daemon") {
                break;
            }
            ensure!(attempt <= 3, "SSH could not be installed");
            let env = |cmd: Cmd| {
                cmd.env("DEBIAN_FRONTEND", "noninteractive")
                    .env("NEEDRESTART_SUSPEND", "1")
            };
            if self
                .host
                .ok(&env(cmd!["apt-get", "update", "-qq"].limit(120)))
            {
                self.host.run(&env(cmd![
                    "apt-get",
                    "install",
                    "-y",
                    "-qq",
                    "openssh-server",
                    "avahi-daemon",
                    "libnss-mdns"
                ]));
            }
        }
        // The base image has rustup for the runner's user; its commands work for root too.
        for entry in fs::read_dir(self.at("/home/runner/.cargo/bin"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let link = self.at("/usr/local/bin").join(entry.file_name());
            if !link.exists() {
                std::os::unix::fs::symlink(entry.path(), link)?;
            }
        }
        let sshd = "PasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin prohibit-password\n";
        fs::write(self.at("/etc/ssh/sshd_config.d/00-agent.conf"), sshd)?;
        // Run at every login: the host looks at it to see whether the VM is used.
        fs::write(self.at("/etc/ssh/sshrc"), "touch /run/ssh-used\n")?;
        must(&cmd!["ssh-keygen", "-A"], "it could not make its host keys")?;
        crate::host::write(&self.at("/root/.ssh/authorized_keys"), format!("{key}\n"))?;
        must(
            &cmd!["systemctl", "enable", "-q", "ssh", "avahi-daemon"],
            "SSH could not be enabled",
        )?;
        must(
            &cmd!["systemctl", "restart", "ssh", "avahi-daemon"],
            "SSH did not start",
        )?;
        let host_key = read_text(&self.at("/etc/ssh/ssh_host_ed25519_key.pub"));
        let host_key = host_key
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        ensure!(host_key.starts_with("ssh-ed25519 "), "it has no host key");
        Ok(json!({ "ip": self.address().or(address), "host_key": host_key }))
    }
    /// The VM's own address, not one of a Docker network in it.
    fn address(&self) -> Option<String> {
        let all = self
            .host
            .run(&cmd!["ip", "-4", "-o", "addr", "show", "scope", "global"])
            .text();
        all.lines().find_map(|line| {
            let words: Vec<_> = line.split_whitespace().collect();
            let other = ["docker", "br-", "veth"]
                .iter()
                .any(|p| words.get(1).is_some_and(|w| w.starts_with(p)));
            let address = words.get(3)?.split('/').next()?;
            (!other).then(|| address.to_owned())
        })
    }

    /// The volume as a zstd tar archive on this program's output, without these folders.
    pub fn pack(&self, without: &[String]) -> Result<()> {
        let cache = self.text("/mnt/ci-cache");
        self.host.must(
            &cmd!["mountpoint", "-q", &cache],
            "no cache volume is mounted",
        )?;
        self.host.run(&cmd!["sync"]);
        let left_out = without
            .iter()
            .filter(|d| folder(d))
            .map(|d| format!("--exclude=./{d}"));
        let tar = cmd![
            "tar",
            "-C",
            cache,
            "-cf",
            "-",
            "--numeric-owner",
            "--one-file-system"
        ]
        .args(left_out)
        .args(["."]);
        let mut zstd = cmd!["zstd", "-T0", "-3", "-q"]
            .fed_by(tar.limit(2 * HOUR))
            .limit(2 * HOUR);
        zstd.stdout = Output::Ours;
        self.host.must(&zstd, "it could not be packed")
    }
}

/// Such as rustup or lost+found.
fn folder(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Pretend, done, failed};

    struct Vm {
        host: Pretend,
        root: tempfile::TempDir,
    }
    impl Vm {
        fn new() -> Self {
            let root = tempfile::tempdir().expect("a folder");
            for dir in [
                "home/runner",
                "dev/disk/by-id",
                "mnt/ci-cache/ci-target/old",
                "proc",
            ] {
                fs::create_dir_all(root.path().join(dir)).expect("a folder");
            }
            fs::write(root.path().join(&DISK[1..]), "").expect("the disk");
            fs::write(
                root.path().join("mnt/ci-cache/ci-target/.runner-name"),
                "old\n",
            )
            .expect("a label");
            fs::write(
                root.path().join("proc/meminfo"),
                "MemTotal: 25165824 kB\nSwapTotal:   16777212 kB\n",
            )
            .expect("meminfo");
            Self {
                host: Pretend::new(&[]),
                root,
            }
        }
        fn inside(&self) -> Inside<'_> {
            Inside {
                host: &self.host,
                root: self.root.path().into(),
            }
        }
        fn ready(&self) -> String {
            read_text(&self.root.path().join("run/ci-cache/ready"))
        }
    }

    #[test]
    fn its_real_paths_are_whole() {
        let host = Host::real();
        assert_eq!(
            Inside::real(&host).at("/etc/hosts"),
            Path::new("/etc/hosts")
        );
        assert_eq!(host.paths.etc, Path::new("/etc/gh-runners"));
    }

    #[test]
    fn a_cache_is_mounted_and_then_the_job_goes_on() {
        let vm = Vm::new();
        vm.inside()
            .mount("app", "alpha", "cache app", false, false)
            .expect("mounted");
        assert_eq!(vm.ready(), "cache app\n");
        let target = vm.root.path().join("mnt/ci-cache/ci-target");
        assert!(target.join("alpha").is_dir() && !target.join("old").exists());
        assert_eq!(
            (
                vm.host.ran("mount --bind"),
                vm.host.ran("mkfs"),
                vm.host.ran("zstd")
            ),
            (4, 0, 0)
        );
    }

    #[test]
    fn a_new_disk_is_formatted_and_a_shared_one_held() {
        let vm = Vm::new();
        vm.host.on("blkid", |_, _, _| failed(2, ""));
        vm.inside()
            .mount("app", "alpha", "x", true, true)
            .expect("mounted");
        assert_eq!(
            (
                vm.host.ran("mkfs.ext4"),
                vm.host.ran("tar -C"),
                vm.ready().as_str()
            ),
            (1, 1, "")
        );
    }

    #[test]
    fn whatever_goes_wrong_the_job_goes_on_without_a_cache() {
        let vm = Vm::new();
        vm.host.world().fail.push("noatime".into());
        assert!(
            vm.inside()
                .mount("app", "alpha", "x", false, false)
                .is_err()
        );
        assert_eq!(vm.ready(), "no cache: the cache disk does not mount\n");
        assert!(
            vm.inside()
                .mount("../app", "alpha", "x", false, false)
                .is_err()
        );
        assert_eq!(vm.ready(), "no cache: bad arguments\n");
    }

    #[test]
    fn the_hook_tells_the_host_its_run_and_waits() {
        let vm = Vm::new();
        let env = |name: &str| match name {
            "GITHUB_REPOSITORY" => Some("o/r".to_owned()),
            "GITHUB_RUN_ID" => Some("12".to_owned()),
            _ => None,
        };
        assert!(
            vm.inside()
                .job_started(env)
                .expect("fine")
                .contains("did not answer in 120s")
        );
        assert_eq!(
            read_text(&vm.root.path().join(&REQUEST[1..])),
            "repo=o/r\nrun=12\nattempt=1\n"
        );
        vm.inside().release("cache x").expect("released");
        assert_eq!(
            vm.inside().job_started(env).expect("fine"),
            "ci-cache: cache x"
        );
    }

    #[test]
    fn a_process_killed_for_memory_is_named_on_the_run() {
        let vm = Vm::new();
        assert_eq!(vm.inside().job_completed(), "");
        vm.host.on("sudo", |_, _, _| done("2026-01-01T10:00:00 vm kernel: Out of memory: Killed process 77 (physics-1a2b3c) total-vm:9kB, anon-rss:20971520kB, file-rss:0kB"));
        let said = vm.inside().job_completed();
        assert!(said.starts_with("::error title=Out of memory: physics-1a2b3c was killed::The job VM (24 GB RAM + 15 GB swap)"), "{said}");
        assert!(said.contains("which held 20 GB") && said.contains("Kernel log:\n"));
    }

    #[test]
    fn a_login_is_set_up_and_a_copy_gets_its_own_identity() {
        let vm = Vm::new();
        for dir in ["etc/ssh/sshd_config.d", "usr/sbin", "usr/local/bin", "root"] {
            fs::create_dir_all(vm.root.path().join(dir)).expect("a folder");
        }
        let at = |path: &str| vm.root.path().join(path);
        fs::write(at("etc/hosts"), "127.0.0.1 localhost\n127.0.1.1 base\n").expect("hosts");
        vm.host.on("ip", |_, _, _| {
            done("2: docker0 inet 172.17.0.1/16 x\n3: eth0 inet 192.168.7.77/24 x")
        });
        let root = vm.root.path().to_path_buf();
        vm.host.on("apt-get", move |_, cmd, _| {
            if cmd.line().contains("install") {
                fs::write(root.join("usr/sbin/sshd"), "").expect("sshd");
                fs::write(root.join("usr/sbin/avahi-daemon"), "").expect("avahi");
            }
            done("")
        });
        let root = vm.root.path().to_path_buf();
        vm.host.on("ssh-keygen", move |_, _, _| {
            fs::write(
                root.join("etc/ssh/ssh_host_ed25519_key.pub"),
                "ssh-ed25519 AAAA root@x\n",
            )
            .expect("a key");
            done("")
        });
        let said = vm
            .inside()
            .login("agent-fix", "ssh-ed25519 MINE", true)
            .expect("set up");
        assert_eq!(
            said,
            json!({ "ip": "192.168.7.77", "host_key": "ssh-ed25519 AAAA" })
        );
        assert_eq!(
            read_text(&at("etc/hosts")),
            "127.0.0.1 localhost\n127.0.1.1 agent-fix\n"
        );
        assert_eq!(
            read_text(&at("root/.ssh/authorized_keys")),
            "ssh-ed25519 MINE\n"
        );
        assert!(
            read_text(&at("etc/ssh/sshd_config.d/00-agent.conf"))
                .contains("PasswordAuthentication no")
        );
        assert_eq!(vm.host.ran("machine-id-setup"), 0);
        vm.inside()
            .login("agent-fix", "ssh-ed25519 MINE", false)
            .expect("it returns");
        assert_eq!(
            (
                vm.host.ran("machine-id-setup"),
                vm.host.ran("apt-get install")
            ),
            (0, 1)
        );
        vm.inside()
            .login("agent-two", "ssh-ed25519 OTHER", true)
            .expect("a copy");
        assert_eq!(
            (
                vm.host.ran("machine-id-setup"),
                vm.host.ran("set-hostname agent-two")
            ),
            (1, 1)
        );
    }

    #[test]
    fn only_plain_folders_are_left_out_of_the_archive() {
        let vm = Vm::new();
        vm.inside()
            .pack(&["lost+found".into(), "-x --y".into()])
            .expect("packed");
        assert_eq!(
            (vm.host.ran("--exclude=./lost+found ."), vm.host.ran("--y")),
            (1, 0)
        );
    }
}
