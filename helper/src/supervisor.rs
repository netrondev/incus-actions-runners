//! One runner slot: forever, register a one-job (just-in-time) GitHub runner and run it inside a fresh VM
//! copied from the base image, which holds the OS, the tools and the runner but no build cache. When the
//! runner takes a job, the job's build cache (its own volume, one per workflow job: a "key") is copied and
//! attached to the VM. After a successful job on trusted code that copy becomes the key's new cache;
//! otherwise it is deleted with the VM.
//!
//! Who is trusted with what:
//!   - the VM tells the host only which run to look at (a hint). What the job is, and how it ended, comes
//!     from GitHub's API, where the runner name can't be forged: this host registered it.
//!   - every job may read a cache; only a successful job of a trusted event (the merge queue, or a push,
//!     schedule or manual run on one of CACHE_BRANCHES) of a repository in CACHE_REPOS writes one. A pull
//!     request's job never does.
//!
//! Hosts share caches through the NAS (cache.env, CACHE_SHARE_*): after a cache is updated its contents go
//! there as one archive, packed inside the VM; a host whose own copy of a key is missing or much older
//! unpacks the NAS's into a new volume, again inside the VM. The host only moves the archive: it never
//! mounts a volume or reads an archive itself.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{POOL, Settings, epoch, lock, plain_name, private_dir, read_text, utc, write},
    inside,
    sys::{Cmd, Host, Input, Output},
};

/// How long the job's hook waits for its cache, in seconds.
const CACHE_WAIT: u64 = 900;
const HOUR: u64 = 3600;

pub struct Supervisor {
    host: Arc<Host>,
    slot: String,
    vm: String,
    /// This job's copy of a cache volume.
    volume: String,
    set: Settings,
    pool: String,
}

/// The job a runner has, once its cache is attached.
#[derive(Clone, Debug, PartialEq)]
struct Job {
    repo: String,
    run: u64,
    id: u64,
    key: String,
}

/// The NAS's copy of a key, as its `head` file tells.
#[derive(Clone, Debug, Default, PartialEq)]
struct Shared {
    created: String,
    sha: String,
    run: String,
    host: String,
    file: String,
}

impl Shared {
    fn parse(head: &str) -> Option<Self> {
        let field = |name: &str| {
            head.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
                .to_owned()
        };
        let new = Self {
            created: field("created"),
            sha: field("sha"),
            run: field("run"),
            host: field("host"),
            file: field("file"),
        };
        let proper = epoch(&new.created).is_some()
            && plain_name(&new.file)
            && new.file.ends_with(".tar.zst");
        let plain = |text: &str| text.is_empty() || plain_name(text);
        (proper && plain(&new.sha) && plain(&new.run) && plain(&new.host)).then_some(new)
    }
    fn text(&self) -> String {
        format!(
            "created={}\nsha={}\nrun={}\nhost={}\nfile={}\n",
            self.created, self.sha, self.run, self.host, self.file
        )
    }
}

fn short(sha: &str) -> &str {
    sha.get(..9).unwrap_or(sha)
}

/// "My App: build (linux)" -> my-app-build-linux
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.truncate(60);
    out.trim_end_matches('-').to_owned()
}

/// 90, 90s, 5m, 6h or 1d, as `timeout` takes it.
fn duration(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match &text[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => HOUR,
        "d" => 24 * HOUR,
        _ => return None,
    };
    digits.parse::<u64>().ok().map(|n| n * unit)
}

/// Whether a run of this event on this branch may write caches.
fn trusted(event: &str, branch: &str, branches: &[&str]) -> bool {
    branches.iter().any(|b| match event {
        "merge_group" => branch
            .strip_prefix("gh-readonly-queue/")
            .and_then(|r| r.strip_prefix(b))
            .is_some_and(|r| r.starts_with('/')),
        "push" | "schedule" | "workflow_dispatch" => branch == *b,
        _ => false,
    })
}

/// A setting that names a repository or a GitHub scope.
fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

impl Supervisor {
    pub fn new(host: Arc<Host>, slot: &str) -> Result<Self> {
        ensure!(plain_name(slot), "bad slot name");
        let set = host.settings(slot);
        for name in ["GH_SCOPE", "GOLDEN", "LABELS", "VM_CPU", "VM_MEMORY"] {
            ensure!(
                !set.get(name).is_empty(),
                "{name} is not set in {}",
                host.paths.etc.display()
            );
        }
        let pool = set.or("CACHE_POOL", POOL).to_owned();
        Ok(Self {
            vm: format!("job-{slot}"),
            volume: format!("job-{slot}-cache"),
            slot: slot.into(),
            host,
            set,
            pool,
        })
    }

    fn log(&self, what: impl std::fmt::Display) {
        println!("[{}] {what}", self.slot);
    }

    /// For as long as the slot's unit runs.
    pub fn run(&self) -> ! {
        let mut told = false;
        loop {
            self.clean();
            // `touch /etc/gh-runners/drain` (every slot) or `drain-<slot>` pauses after the current job.
            if self.host.draining(&self.slot) {
                if !told {
                    self.log("draining: no new runner until the drain file is removed");
                }
                told = true;
                self.host.sleep(15);
                continue;
            }
            told = false;
            match self.one_job() {
                Ok(()) => self.host.sleep(2),
                Err(e) => {
                    self.log(format_args!("{e:#}; retrying in 60s"));
                    self.host.sleep(60);
                }
            }
        }
    }

    /// Removes what a job leaves. Also run when the unit stops, however that came about.
    pub fn clean(&self) {
        self.host.run(&cmd!["incus", "delete", "-f", &self.vm]);
        self.host.run(&self.vol("delete").args([&self.volume]));
    }

    fn one_job(&self) -> Result<()> {
        let scope = self.set.get("GH_SCOPE");
        // A runner of this name left registered (a VM that died before its job) blocks the name.
        for id in self
            .host
            .registered(scope, &self.slot)
            .context("GitHub API unreachable or token rejected")?
        {
            let _ = self
                .host
                .github("DELETE", &format!("{scope}/actions/runners/{id}"), None);
        }
        let labels: Vec<_> = [self.set.get("LABELS"), self.set.get("EXTRA_LABELS")]
            .into_iter()
            .flat_map(|l| l.split(','))
            .filter(|l| !l.is_empty())
            .collect();
        let group: u64 = self
            .set
            .or("RUNNER_GROUP_ID", "1")
            .parse()
            .context("RUNNER_GROUP_ID")?;
        let wanted = json!({ "name": self.slot, "runner_group_id": group, "labels": labels, "work_folder": "_work" });
        let runner = self
            .host
            .github(
                "POST",
                &format!("{scope}/actions/runners/generate-jitconfig"),
                Some(&wanted),
            )
            .context("could not register a runner")?;
        let jit = runner["encoded_jit_config"]
            .as_str()
            .filter(|j| !j.is_empty())
            .context("could not register a runner")?;

        self.host.must(
            &cmd![
                "incus",
                "copy",
                self.set.get("GOLDEN"),
                &self.vm,
                "--ephemeral"
            ],
            "VM copy failed",
        )?;
        let (cpu, memory) = (
            format!("limits.cpu={}", self.set.get("VM_CPU")),
            format!("limits.memory={}", self.set.get("VM_MEMORY")),
        );
        self.host.must(
            &cmd!["incus", "config", "set", &self.vm, cpu, memory],
            "VM setup failed",
        )?;
        let gpu = self.set.get("GPU_PCI");
        if !gpu.is_empty() {
            let add = cmd![
                "incus",
                "config",
                "device",
                "add",
                &self.vm,
                "gpu",
                "gpu",
                "gputype=physical",
                format!("pci={gpu}")
            ];
            self.host
                .must(&add, "the GPU could not be given to the VM")?;
        }
        self.host
            .must(&cmd!["incus", "start", &self.vm], "VM start failed")?;
        ensure!(self.host.vm_up(&self.vm), "VM agent did not come up");
        let id = |flag: &str| -> Result<u32> {
            let id = self
                .host
                .read(&self.host.in_vm(&self.vm, ["id", flag, "runner"]))?;
            id.parse()
                .map_err(|_| anyhow!("the base image has no user named runner"))
        };
        let owner = (id("-u")?, id("-g")?);
        // The VM's side of this comes from this host, not from the image.
        self.host.push_self(&self.vm)?;
        for (path, script) in inside::HOOKS {
            self.host
                .push(&self.vm, path, Input::Bytes(script.into()), (0, 0), "755")?;
        }
        self.host.push(
            &self.vm,
            "/home/runner/.jit",
            Input::Bytes(jit.into()),
            owner,
            "600",
        )?;

        self.log("listening for a job");
        let job = self.listen(owner)?;
        self.log("runner exited");
        // If the VM's kernel killed something for memory, note it here too: the VM is about to go.
        let kernel = self
            .host
            .run(
                &self
                    .host
                    .in_vm(&self.vm, ["journalctl", "-k", "--no-pager"])
                    .limit(60),
            )
            .text();
        for line in kernel
            .lines()
            .filter(|l| l.contains("Out of memory: Killed process"))
            .take(4)
        {
            self.log(format_args!(
                "VM kernel: {}",
                line.chars().take(300).collect::<String>()
            ));
        }
        if let Some(job) = job
            && let Err(e) = self.promote(&job)
        {
            self.log(format_args!("cache: {} kept as it was ({e:#})", job.key));
        }
        Ok(())
    }

    /// The runner, until its one job is done. Its output goes to the journal; its "Running job" line starts
    /// the search for the job's cache. Returns the job if it got one.
    fn listen(&self, owner: (u32, u32)) -> Result<Option<Job>> {
        let (uid, gid) = (owner.0.to_string(), owner.1.to_string());
        let env = [
            "HOME=/home/runner".to_owned(),
            "USER=runner".into(),
            "LANG=C.UTF-8".into(),
            "PATH=/home/runner/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            format!("ACTIONS_RUNNER_HOOK_JOB_STARTED={}", inside::HOOKS[0].0),
            format!("ACTIONS_RUNNER_HOOK_JOB_COMPLETED={}", inside::HOOKS[1].0),
            format!("CI_CACHE_WAIT={CACHE_WAIT}"),
        ];
        let max =
            duration(self.set.or("JOB_MAX", "6h")).context("JOB_MAX is a time, such as 6h")?;
        let run = cmd![
            "incus",
            "exec",
            &self.vm,
            "-T",
            "--cwd",
            "/home/runner/actions-runner",
            "--user",
            uid,
            "--group",
            gid
        ]
        .args(env.into_iter().flat_map(|e| ["--env".to_owned(), e]))
        .args([
            "--",
            "sh",
            "-c",
            "j=$(cat ~/.jit); rm -f ~/.jit; exec ./run.sh --jitconfig \"$j\"",
        ])
        .limit(max);
        let (running, started, job) = (
            AtomicBool::new(true),
            AtomicBool::new(false),
            Mutex::new(None),
        );
        thread::scope(|scope| {
            let ended = self.host.sys.follow(&run, &mut |line| {
                println!("{line}");
                if line.contains("Running job:") && !started.swap(true, SeqCst) {
                    scope.spawn(|| match self.attach(&running) {
                        Ok(found) => *job.lock().unwrap_or_else(|e| e.into_inner()) = Some(found),
                        Err(e) => {
                            self.log(format_args!("cache: {e:#}"));
                            if running.load(SeqCst) {
                                self.in_job(&["none", &format!("no cache: {e}")]);
                            }
                        }
                    });
                }
            });
            running.store(false, SeqCst); // nobody asks for a cache any more
            ended
        })
        .context("the runner could not be started")?;
        Ok(job.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    /// This program's part in the VM.
    fn inside(&self, args: &[&str]) -> Cmd {
        self.host
            .in_vm(&self.vm, [inside::PROGRAM, "in-vm"])
            .args(args.iter().copied())
    }
    fn in_job(&self, args: &[&str]) -> bool {
        self.host.ok(&self.inside(args))
    }

    // --- Cache volumes ---

    /// `incus storage volume <what> <pool>`
    fn vol(&self, what: &str) -> Cmd {
        cmd!["incus", "storage", "volume", what, &self.pool]
    }
    fn vol_exists(&self, name: &str) -> bool {
        self.host.ok(&self.vol("show").args([name]))
    }
    /// A note on a volume; empty when it has none, or isn't there.
    fn vol_note(&self, name: &str, note: &str) -> String {
        self.host.run(&self.vol("get").args([name, note])).text()
    }
    fn vol_copy(&self, from: &str, to: &str) -> Result<()> {
        let (from, to) = (
            format!("{}/{from}", self.pool),
            format!("{}/{to}", self.pool),
        );
        self.host.must(
            &cmd![
                "incus",
                "storage",
                "volume",
                "copy",
                from,
                to,
                "--volume-only"
            ]
            .limit(HOUR),
            "could not copy the cache volume",
        )
    }
    fn cache_lock(&self, key: &str) -> Result<fs::File> {
        lock(&self.host.paths.lock.join(format!("gh-cache-{key}.lock")))
    }
    /// The key's volume becomes its previous one, and the previous one goes.
    fn set_aside(&self, head: &str) -> Result<()> {
        let previous = format!("{head}-prev");
        self.host.run(&self.vol("delete").args([&previous]));
        self.host.must(
            &self.vol("rename").args([head, &previous]),
            "the older cache could not be set aside",
        )
    }
    fn label(&self, volume: &str, from: &Shared, event: &str) {
        let notes = [
            format!("user.run_created={}", from.created),
            format!("user.sha={}", from.sha),
            format!("user.run={}", from.run),
            format!("user.runner={}", from.host),
            format!("user.event={event}"),
            format!("user.promoted={}", utc(self.host.now())),
        ];
        self.host.run(&self.vol("set").args([volume]).args(notes));
    }

    /// Once the runner reports a job: find out from GitHub which job it is, copy that job's cache volume and
    /// attach it. The hook inside the VM holds the job's first step until then. An error is why there is none.
    fn attach(&self, running: &AtomicBool) -> Result<Job> {
        let (repo, run, attempt) = self.request(running)?;
        ensure!(
            self.set.words("CACHE_REPOS").contains(&repo.as_str()),
            "{repo} has no caches on this runner"
        );
        let path = format!("repos/{repo}/actions/runs/{run}");
        let mine = || -> Option<Value> {
            let all = self
                .host
                .github(
                    "GET",
                    &format!("{path}/attempts/{attempt}/jobs?per_page=100"),
                    None,
                )
                .ok()?;
            let jobs = all["jobs"].as_array()?;
            jobs.iter()
                .find(|j| j["runner_name"] == self.slot.as_str() && j["status"] == "in_progress")
                .cloned()
        };
        let found = (0..6).find_map(|i| {
            if i > 0 {
                self.host.sleep(2);
            }
            mine()
        });
        let job =
            found.with_context(|| format!("GitHub shows no job of run {run} on this runner"))?;
        let info = self
            .host
            .github("GET", &path, None)
            .context("GitHub API unreachable")?;
        let workflow = text(&info, "path")
            .split('@')
            .next()
            .and_then(|p| Path::new(p).file_stem())
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name = text(&job, "name");
        let short_repo = repo.rsplit('/').next().unwrap_or_default();
        let key = slug(&format!("{short_repo}-{workflow}-{name}"));
        let id = job["id"]
            .as_u64()
            .filter(|_| !key.is_empty())
            .context("no key for this job")?;

        let theirs = self.shared_newer(&key);
        let pull = theirs.as_ref().and_then(|head| {
            let file = self.shared_fetch(&key, &head.file);
            if let Err(e) = &file {
                self.log(format_args!(
                    "cache: {key}: the NAS's copy did not download ({e:#}); using this host's"
                ));
            }
            Some((head, file.ok()?))
        });
        let note = self.copy_for_job(&key, pull.as_ref().map(|(head, _)| *head))?;
        let add = cmd![
            "incus",
            "config",
            "device",
            "add",
            &self.vm,
            "cache",
            "disk",
            format!("pool={}", self.pool),
            format!("source={}", self.volume)
        ];
        self.host.must(&add, "could not attach the cache volume")?;
        let message = format!("cache {key}, {note}");
        if let Some((head, file)) = pull {
            // Unpacked in the VM, then kept as this host's own copy of the key before the job changes it.
            let unpack = self
                .inside(&[
                    "mount", "--unpack", "--hold", short_repo, &self.slot, &message,
                ])
                .input_file(file)
                .limit(2 * HOUR);
            ensure!(
                self.host.ok(&unpack),
                "the shared copy of {key} did not unpack"
            );
            if let Err(e) = self.keep_shared(&key, head) {
                self.log(format_args!(
                    "cache: {key}: could not keep the NAS's copy on this host ({e:#})"
                ));
            }
            ensure!(
                self.in_job(&["ready", &message]),
                "{key}: the VM does not answer"
            );
        } else {
            ensure!(
                self.in_job(&["mount", short_repo, &self.slot, &message]),
                "{key} did not mount in the VM"
            );
        }
        self.log(format_args!("cache: {key} attached, {note} ({name})"));
        Ok(Job { repo, run, id, key })
    }

    /// The repository, run and attempt the job's hook names. "Running job" comes before GitHub's "Set up
    /// job" step, which downloads the job's actions and can take minutes; the hook asks only after it, and
    /// then waits CACHE_WAIT. So this waits as long as it would.
    fn request(&self, running: &AtomicBool) -> Result<(String, u64, u64)> {
        let until = self.host.now() + CACHE_WAIT;
        let text = loop {
            ensure!(
                running.load(SeqCst),
                "the job ended before its hook asked for a cache"
            );
            let asked = self.host.run(
                &self
                    .host
                    .in_vm(&self.vm, ["head", "-c", "500", inside::REQUEST])
                    .limit(60),
            );
            if asked.ok() && !asked.stdout.is_empty() {
                break asked.text();
            }
            ensure!(
                self.host.now() < until,
                "the job's hook sent no request in {CACHE_WAIT}s"
            );
            self.host.sleep(1);
        };
        let field = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(name))
                .unwrap_or_default()
        };
        let number = |name: &str| field(name).parse::<u64>().context("unreadable request");
        let repo = field("repo=");
        ensure!(
            repo.split('/').count() == 2 && repo.split('/').all(plain_name),
            "unreadable request"
        );
        Ok((repo.to_owned(), number("run=")?, number("attempt=")?))
    }

    /// This job's own copy of the key's volume, under the key's lock, so a promote of the same key can't swap
    /// the volume mid-copy. A key seen for the first time starts as a copy of the seed volume, or empty; so
    /// does one that is about to be filled from the NAS.
    fn copy_for_job(&self, key: &str, pull: Option<&Shared>) -> Result<String> {
        let _lock = self.cache_lock(key)?;
        let seed = self.set.get("CACHE_SEED");
        let sources = [format!("cache-{key}"), seed.to_owned()];
        let source = sources
            .iter()
            .find(|s| pull.is_none() && !s.is_empty() && self.vol_exists(s));
        if let Some(source) = source {
            self.vol_copy(source, &self.volume)?;
            return Ok(format!(
                "from {source} ({})",
                short(&self.vol_note(source, "user.sha"))
            ));
        }
        let size = format!("size={}", self.set.or("CACHE_SIZE", "300GiB"));
        let create = self
            .vol("create")
            .args([self.volume.as_str(), "--type=block", &size]);
        self.host.must(&create, "could not make a cache volume")?;
        Ok(pull.map_or("new, empty".into(), |h| {
            format!("from {} through the NAS ({})", h.host, short(&h.sha))
        }))
    }

    /// What was just unpacked, as this host's own copy of the key.
    fn keep_shared(&self, key: &str, from: &Shared) -> Result<()> {
        let frozen = self
            .host
            .in_vm(&self.vm, ["fsfreeze", "-f", "/mnt/ci-cache"]);
        self.host.run(&self.host.in_vm(&self.vm, ["sync"]));
        self.host
            .must(&frozen, "its filesystem could not be held still")?;
        let kept = self.cache_lock(key).and_then(|_lock| {
            let head = format!("cache-{key}");
            if self.vol_exists(&head) {
                self.set_aside(&head)?;
            }
            self.vol_copy(&self.volume, &head)?;
            self.label(&head, from, "shared");
            Ok(())
        });
        let thaw = self
            .host
            .in_vm(&self.vm, ["fsfreeze", "-u", "/mnt/ci-cache"]);
        self.host
            .must(&thaw, "the VM's cache could not be let go again")?;
        kept
    }

    /// After the runner has exited: if GitHub says the job succeeded on trusted code, shut the VM down
    /// cleanly and make its cache volume the key's new one. An error is why the cache stays as it was.
    fn promote(&self, job: &Job) -> Result<()> {
        let Job { repo, run, id, key } = job;
        // The job's result can lag the runner's exit by a few seconds.
        let ended = (0..15).find_map(|i| {
            if i > 0 {
                self.host.sleep(3);
            }
            self.host
                .github("GET", &format!("repos/{repo}/actions/jobs/{id}"), None)
                .ok()
                .filter(|j| j["status"] == "completed")
        });
        let ended = ended.context("GitHub never showed the job as finished")?;
        ensure!(
            ended["runner_name"] == self.slot.as_str() && ended["run_id"] == *run,
            "the job is not this runner's"
        );
        ensure!(
            ended["conclusion"] == "success",
            "job ended {}",
            text(&ended, "conclusion")
        );
        let info = self
            .host
            .github("GET", &format!("repos/{repo}/actions/runs/{run}"), None)?;
        ensure!(
            info["head_repository"]["full_name"] == repo.as_str(),
            "run from a fork"
        );
        let (event, branch) = (text(&info, "event"), text(&info, "head_branch"));
        ensure!(
            trusted(event, branch, &self.set.words("CACHE_BRANCHES")),
            "{event} on {branch} does not write caches"
        );
        let (created, sha) = (text(&info, "created_at"), text(&info, "head_sha"));
        ensure!(
            epoch(created).is_some() && plain_name(sha),
            "GitHub's answer about the run is not readable"
        );
        let mut new = Shared {
            created: created.into(),
            sha: sha.into(),
            run: run.to_string(),
            host: self.slot.clone(),
            file: String::new(),
        };

        let archive = self.pack(key, &new);
        let promoted = self
            .shut_down()
            .and_then(|()| self.replace(key, &new, event));
        match (archive, promoted) {
            (Some(archive), Ok(())) => {
                new.file = archive
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let (host, set, slot, key) = (
                    Arc::clone(&self.host),
                    self.set.clone(),
                    self.slot.clone(),
                    key.clone(),
                );
                // In the background: the next runner need not wait for it.
                let publish = move || {
                    let what = match publish(&host, &set, &key, &archive, &new) {
                        Ok(size) => format!(
                            "shared with the other hosts ({} MB, {})",
                            size / 1_000_000,
                            short(&new.sha)
                        ),
                        Err(e) => format!("not shared ({e:#})"),
                    };
                    println!("[{slot}] cache: {key} {what}");
                };
                if cfg!(test) {
                    publish()
                } else {
                    drop(thread::spawn(publish))
                }
                Ok(())
            }
            (archive, promoted) => {
                if let Some(archive) = archive {
                    let _ = fs::remove_file(unfinished(&archive));
                }
                promoted
            }
        }
    }

    /// A clean shutdown, so the volume's filesystem is consistent. The VM is ephemeral: stopping deletes it,
    /// and the volume stays.
    fn shut_down(&self) -> Result<()> {
        self.host.must(
            &cmd!["incus", "stop", &self.vm, "--timeout", "120"],
            "the VM did not shut down cleanly",
        )?;
        for _ in 0..20 {
            if self.host.vm(&self.vm).is_none() {
                return Ok(());
            }
            self.host.sleep(1);
        }
        bail!("the VM did not go")
    }

    fn replace(&self, key: &str, new: &Shared, event: &str) -> Result<()> {
        let _lock = self.cache_lock(key)?;
        let head = format!("cache-{key}");
        if self.vol_exists(&head) {
            // The newest run wins, whichever finishes last: a slow old job doesn't replace a newer cache.
            let has = self.vol_note(&head, "user.run_created");
            ensure!(has <= new.created, "it is from a newer run, {has}");
            self.set_aside(&head)?;
        }
        self.host.must(
            &self.vol("rename").args([&self.volume, &head]),
            "its volume could not be renamed",
        )?;
        self.label(&head, new, event);
        self.log(format_args!(
            "cache: {key} updated from {event} run {} ({})",
            new.run,
            short(&new.sha)
        ));
        Ok(())
    }

    // --- Sharing caches between hosts ---

    /// For the other hosts: the volume's contents as an archive, packed by the VM while it is still up, at
    /// most every CACHE_SHARE_EVERY seconds a key. Its name; what is there ends in `.new` for now.
    fn pack(&self, key: &str, new: &Shared) -> Option<PathBuf> {
        if self.set.get("CACHE_SHARE_READ").is_empty()
            || self.set.get("CACHE_SHARE_WRITE").is_empty()
        {
            return None;
        }
        let dir = self.host.paths.cache.join(key);
        let last: u64 = read_text(&dir.join(".published"))
            .trim()
            .parse()
            .unwrap_or(0);
        let every: u64 = self.set.or("CACHE_SHARE_EVERY", "0").parse().unwrap_or(0);
        if self.host.now().saturating_sub(last) < every {
            return None;
        }
        let archive = dir.join(format!(
            "{}-{}.tar.zst",
            new.created.replace([':', '-'], ""),
            short(&new.sha)
        ));
        let mut pack = self
            .inside(&["pack"])
            .args(self.set.words("CACHE_SHARE_EXCLUDE"))
            .limit(1800);
        pack.stdout = Output::File(unfinished(&archive));
        match private_dir(&dir).and_then(|()| self.host.read(&pack)) {
            Ok(_) => Some(archive),
            Err(e) => {
                self.log(format_args!(
                    "cache: {key}: could not pack it for the other hosts ({e:#})"
                ));
                let _ = fs::remove_file(unfinished(&archive));
                None
            }
        }
    }

    /// Another host's cache, where this one has none of its own or a much older one.
    fn shared_newer(&self, key: &str) -> Option<Shared> {
        let theirs = shared_head(&self.host, &self.set, key)?;
        let ours = epoch(&self.vol_note(&format!("cache-{key}"), "user.run_created"));
        let older = duration(self.set.or("CACHE_SHARE_OLDER", "3600")).unwrap_or(HOUR);
        ours.is_none_or(|ours| epoch(&theirs.created) > Some(ours + older))
            .then_some(theirs)
    }

    /// Downloads a key's archive, unless it is here already, and drops the ones it replaces.
    fn shared_fetch(&self, key: &str, file: &str) -> Result<PathBuf> {
        let dir = self.host.paths.cache.join(key);
        private_dir(&dir)?;
        let _lock = share_lock(&self.host, key)?;
        let (path, part) = (dir.join(file), dir.join(format!("{file}.part")));
        if !fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            let from = format!("{}/{key}/{file}", self.set.get("CACHE_SHARE_READ"));
            self.host.read(
                &rsync(&self.set, "READ", 120)
                    .args(["-a", "--partial"])
                    .args([from, part.display().to_string()]),
            )?;
            fs::rename(part, &path)?;
        }
        tidy(&dir, |name, _| name == file);
        Ok(path)
    }
}

fn unfinished(archive: &Path) -> PathBuf {
    let name = archive
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    archive.with_file_name(format!("{name}.new"))
}

fn share_lock(host: &Host, key: &str) -> Result<fs::File> {
    lock(&host.paths.lock.join(format!("gh-share-{key}.lock")))
}

/// Deletes the files of a key's folder but those that start with a dot and those to keep, by name and age.
fn tidy(dir: &Path, keep: impl Fn(&str, Duration) -> bool) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .unwrap_or_default();
        if !name.starts_with('.') && !keep(&name, age) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn rsync(set: &Settings, mode: &str, timeout: u64) -> Cmd {
    let secret = set.get(&format!("CACHE_SHARE_{mode}_SECRET"));
    cmd![
        "rsync",
        format!("--timeout={timeout}"),
        format!("--password-file={secret}")
    ]
    .limit(4 * HOUR)
}

/// Nothing when the NAS has none, doesn't answer, or isn't used.
fn shared_head(host: &Host, set: &Settings, key: &str) -> Option<Shared> {
    let from = Some(set.get("CACHE_SHARE_READ")).filter(|r| !r.is_empty())?;
    private_dir(&host.paths.run).ok()?;
    let copy = host.paths.run.join(format!(
        "head-{key}-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let got = host.ok(&rsync(set, "READ", 60).args([
        "-a".to_owned(),
        format!("{from}/{key}/head"),
        copy.display().to_string(),
    ]));
    let text = read_text(&copy);
    let _ = fs::remove_file(copy);
    got.then(|| Shared::parse(&text))?
}

/// Sends a key's new archive to the NAS: the archive, then the head that names it, then the archives it
/// replaces go. The newest run wins there too. Returns its size.
fn publish(host: &Host, set: &Settings, key: &str, archive: &Path, new: &Shared) -> Result<u64> {
    let dir = host.paths.cache.join(key);
    let _lock = share_lock(host, key)?;
    if let Some(theirs) = shared_head(host, set, key).filter(|t| t.created > new.created) {
        let _ = fs::remove_file(unfinished(archive));
        bail!("the NAS has a newer run's, {}", theirs.created);
    }
    // Others that are being packed stay, but not ones that were left.
    tidy(&dir, |name, age| {
        name.ends_with(".new")
            && (unfinished(archive).ends_with(name) || age < Duration::from_secs(2 * HOUR))
    });
    fs::rename(unfinished(archive), archive)?;
    // (No permissions or folder times: the NAS's share refuses to set them on a folder it has just made.)
    let send = || rsync(set, "WRITE", 120).args(["-rt", "--omit-dir-times"]);
    let to = format!("{}/{key}/", set.get("CACHE_SHARE_WRITE"));
    host.read(&send().args([archive.display().to_string(), to.clone()]))
        .context("the NAS did not take it")?;
    write(&dir.join("head"), new.text())?;
    let all = send()
        .args(["--delete-after", "--exclude=.*", "--exclude=*.new"])
        .args([format!("{}/", dir.display()), to]);
    host.read(&all).context("the NAS did not take it")?;
    write(&dir.join(".published"), host.now().to_string())?;
    Ok(fs::metadata(archive)?.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{Files, Pretend, World, done, failed},
        sys::Done,
    };

    const RUN: &str = "2026-12-01T10:00:00Z";

    /// A host with one slot, `alpha`, for which GitHub has one job, and a VM in which the runner takes it.
    struct Ci {
        host: Arc<Pretend>,
        job: Arc<Mutex<Value>>,
        run: Arc<Mutex<Value>>,
    }

    impl Ci {
        fn new(host: Pretend) -> Self {
            let cache = read_text(&host.paths.etc.join("cache.env"));
            fs::write(
                host.paths.etc.join("cache.env"),
                cache
                    + "CACHE_REPOS=\"o/other o/app\"\nCACHE_BRANCHES='main dev'\nCACHE_SIZE=9GiB\n",
            )
            .expect("settings");
            let job = Arc::new(Mutex::new(
                json!({ "id": 5, "run_id": 12, "name": "Build (linux)", "runner_name": "alpha", "status": "in_progress", "conclusion": "success" }),
            ));
            let run = Arc::new(Mutex::new(
                json!({ "path": ".github/workflows/ci.yml@refs/heads/main", "event": "push", "head_branch": "main",
                "created_at": RUN, "head_sha": "abcdef0123456789", "head_repository": { "full_name": "o/app" } }),
            ));
            let (j, r) = (Arc::clone(&job), Arc::clone(&run));
            host.on("curl", move |_, cmd, _| {
                let url = cmd.argv.last().expect("a url").trim_start_matches("https://api.github.com/").to_owned();
                let job = j.lock().expect("the job").clone();
                let answer = match url.split('?').next().expect("a path") {
                    "orgs/x/actions/runners" => json!({ "runners": [{ "name": "alpha", "id": 3 }] }),
                    "orgs/x/actions/runners/generate-jitconfig" => json!({ "encoded_jit_config": "JIT" }),
                    "repos/o/app/actions/runs/12/attempts/1/jobs" => json!({ "jobs": [{ "runner_name": "other", "status": "in_progress" }, job] }),
                    "repos/o/app/actions/runs/12" => r.lock().expect("the run").clone(),
                    "repos/o/app/actions/jobs/5" => { let mut job = job; job["status"] = json!("completed"); job }
                    _ => json!(null),
                };
                done(answer.to_string())
            });
            host.on("incus exec", in_vm);
            Self {
                host: Arc::new(host),
                job,
                run,
            }
        }
        fn supervisor(&self) -> Supervisor {
            // The same pretend machine, under the type the program has.
            let host = Host {
                sys: self.host.sys_again(),
                paths: self.host.paths.clone(),
                known: Mutex::default(),
            };
            Supervisor::new(Arc::new(host), "alpha").expect("settings")
        }
        fn one_job(&self) {
            let supervisor = self.supervisor();
            supervisor.clean();
            supervisor.one_job().expect("a job");
            supervisor.clean();
        }
        fn note(&self, volume: &str, note: &str) -> Option<String> {
            self.host.world().volumes.get(volume)?.get(note).cloned()
        }
    }

    fn in_vm(world: &mut World, cmd: &Cmd, input: &[u8]) -> Done {
        let line = cmd.line();
        world.released |= ["none", "ready", "mount"]
            .iter()
            .any(|w| line.contains(&format!("in-vm {w}")))
            && !line.contains("--hold");
        if !world
            .vms
            .get("job-alpha")
            .is_some_and(|vm| vm.state == "RUNNING")
        {
            return failed(1, "Error: Instance is not running");
        }
        if line.contains("id -u runner") || line.contains("id -g runner") {
            done("1001")
        } else if line.contains("run.sh --jitconfig") {
            assert_eq!(world.vms["job-alpha"].files["/home/runner/.jit"], b"JIT");
            done("Listening for Jobs\n2026: Running job: Build (linux)\nJob completed")
        } else if line.contains(inside::REQUEST) {
            done("repo=o/app\nrun=12\nattempt=1\n")
        } else if line.contains("in-vm pack") {
            done("an archive")
        } else if line.contains("--unpack") {
            assert_eq!(input, b"an archive");
            done("")
        } else {
            done("")
        }
    }

    #[test]
    fn a_job_runs_in_a_fresh_vm_and_its_cache_is_kept() {
        let ci = Ci::new(Pretend::new(&["alpha"]));
        ci.one_job();
        assert_eq!(
            ci.host.ran("incus copy base/golden job-alpha --ephemeral"),
            1
        );
        assert_eq!(ci.host.ran("limits.cpu=8 limits.memory=24GiB"), 1);
        assert_eq!(
            ci.host.ran("-X DELETE"),
            1,
            "the name left registered is freed"
        );
        assert_eq!(
            ci.host
                .ran("in-vm mount app alpha cache app-ci-build-linux, new, empty"),
            1
        );
        assert_eq!(
            ci.note("cache-app-ci-build-linux", "user.sha").as_deref(),
            Some("abcdef0123456789")
        );
        assert_eq!(
            ci.note("cache-app-ci-build-linux", "user.run_created")
                .as_deref(),
            Some(RUN)
        );
        let world = ci.host.world();
        assert!(
            !world.vms.contains_key("job-alpha") && !world.volumes.contains_key("job-alpha-cache")
        );
    }

    #[test]
    fn the_next_job_starts_from_it_and_the_older_is_set_aside() {
        let ci = Ci::new(Pretend::new(&["alpha"]));
        ci.one_job();
        ci.run.lock().expect("the run")["created_at"] = json!("2026-12-01T11:00:00Z");
        ci.one_job();
        assert_eq!(
            ci.host
                .ran("cache app-ci-build-linux, from cache-app-ci-build-linux (abcdef012)"),
            1
        );
        assert_eq!(
            ci.note("cache-app-ci-build-linux-prev", "user.run_created")
                .as_deref(),
            Some(RUN)
        );
        assert_eq!(
            ci.note("cache-app-ci-build-linux", "user.run_created")
                .as_deref(),
            Some("2026-12-01T11:00:00Z")
        );
    }

    #[test]
    fn only_a_successful_job_on_trusted_code_writes_a_cache() {
        type Change = fn(&Ci);
        let cases: [(&str, Change); 7] = [
            ("a failed job", |ci| {
                ci.job.lock().expect("the job")["conclusion"] = json!("failure")
            }),
            ("a job of another runner", |ci| {
                ci.job.lock().expect("the job")["run_id"] = json!(13)
            }),
            ("a pull request", |ci| {
                ci.run.lock().expect("the run")["event"] = json!("pull_request")
            }),
            ("another branch", |ci| {
                ci.run.lock().expect("the run")["head_branch"] = json!("feature")
            }),
            ("a fork", |ci| {
                ci.run.lock().expect("the run")["head_repository"]["full_name"] = json!("evil/app")
            }),
            ("a repository without caches", |ci| {
                fs::write(ci.host.paths.etc.join("alpha.env"), "CACHE_REPOS=o/other\n")
                    .expect("settings")
            }),
            ("a VM that does not stop", |ci| {
                ci.host.world().fail.push("incus stop job-alpha".into())
            }),
        ];
        for (what, change) in cases {
            let ci = Ci::new(Pretend::new(&["alpha"]));
            change(&ci);
            ci.one_job();
            assert!(ci.host.world().volumes.is_empty(), "{what} wrote a cache");
        }
    }

    #[test]
    fn a_slow_old_job_does_not_replace_a_newer_cache() {
        let ci = Ci::new(Pretend::new(&["alpha"]));
        ci.one_job();
        ci.run.lock().expect("the run")["created_at"] = json!("2026-11-30T10:00:00Z");
        ci.one_job();
        assert_eq!(
            ci.note("cache-app-ci-build-linux", "user.run_created")
                .as_deref(),
            Some(RUN)
        );
    }

    #[test]
    fn whatever_is_wrong_with_the_cache_the_job_is_let_go() {
        for broken in [
            "config device add job-alpha cache",
            "storage volume create",
            "in-vm mount",
            "actions/runs/12/attempts",
        ] {
            let ci = Ci::new(Pretend::new(&["alpha"]));
            ci.host.world().fail.push(broken.into());
            ci.one_job();
            assert_eq!(ci.host.ran("in-vm none no cache: "), 1, "{broken}");
        }
    }

    #[test]
    fn another_host_starts_from_what_one_shared() {
        let one = Ci::new(Pretend::new(&["alpha"]).with_nas());
        one.one_job();
        let nas: Files = one.host.world().nas.clone();
        let file = "caches/app-ci-build-linux/20261201T100000Z-abcdef012.tar.zst";
        assert_eq!(
            nas.keys().collect::<Vec<_>>(),
            [file, "caches/app-ci-build-linux/head"]
        );
        let two = Ci::new(Pretend::new(&["alpha"]).with_nas().nas_of(&one.host));
        two.job.lock().expect("the job")["conclusion"] = json!("failure");
        two.one_job();
        assert_eq!(two.host.ran("mount --unpack --hold app alpha cache app-ci-build-linux, from alpha through the NAS (abcdef012)"), 1);
        assert_eq!(
            (
                two.host.ran("fsfreeze -f"),
                two.host.ran("fsfreeze -u"),
                two.host.ran("in-vm ready")
            ),
            (1, 1, 1)
        );
        assert_eq!(
            two.note("cache-app-ci-build-linux", "user.event")
                .as_deref(),
            Some("shared"),
            "kept, though the job failed"
        );
        two.one_job();
        assert_eq!(two.host.ran("--unpack"), 1, "its own copy is as new now");
    }

    #[test]
    fn the_newest_run_wins_on_the_nas_too() {
        let ci = Ci::new(Pretend::new(&["alpha"]).with_nas());
        let newer = Shared {
            created: "2026-12-02T00:00:00Z".into(),
            file: "x.tar.zst".into(),
            ..Shared::default()
        };
        ci.host
            .world()
            .nas
            .insert("caches/app-ci-build-linux/head".into(), newer.text().into());
        ci.one_job(); // (the archive it names is not there, so the job starts cold)
        assert!(ci.note("cache-app-ci-build-linux", "user.sha").is_some());
        assert_eq!(ci.host.world().nas.len(), 1);
    }

    #[test]
    fn without_github_or_a_vm_it_says_so_and_tries_again() {
        for (broken, says) in [
            ("curl", "GitHub API unreachable"),
            ("incus copy", "VM copy failed"),
            ("incus start", "VM start failed"),
            ("-- true", "did not come up"),
        ] {
            let ci = Ci::new(Pretend::new(&["alpha"]));
            ci.host.world().fail.push(broken.into());
            let error = ci.supervisor().one_job().expect_err("fails");
            assert!(format!("{error:#}").contains(says), "{error:#}");
        }
    }

    #[test]
    fn keys_times_and_heads() {
        assert_eq!(
            slug("app-ci-Build & Test (linux, x86)"),
            "app-ci-build-test-linux-x86"
        );
        assert!(slug(&"ab ".repeat(40)).len() <= 60 && !slug(&"ab ".repeat(40)).ends_with('-'));
        assert_eq!(
            [
                duration("90"),
                duration("6h"),
                duration("5m"),
                duration("x")
            ],
            [Some(90), Some(21600), Some(300), None]
        );
        assert!(
            trusted("merge_group", "gh-readonly-queue/main/pr-1-abc", &["main"])
                && !trusted("merge_group", "gh-readonly-queue/mainly/x", &["main"])
        );
        assert!(!trusted("pull_request_target", "main", &["main"]));
        assert!(Shared::parse("created=2026-12-01T10:00:00Z\nfile=../../x.tar.zst\n").is_none());
        assert!(
            Shared::parse("created=2026-12-01T10:00:00Z\nfile=x.tar.zst\nhost=alpha\n").is_some()
        );
    }
}
