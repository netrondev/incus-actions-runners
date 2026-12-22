//! A workload on the GPU: one Docker container in a VM of its own, which takes the card from the runner slot
//! that has it. The slot is paused for as long. Models live on their own volume, mounted at /data in the VM.

use std::{collections::BTreeMap, fs};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    cmd,
    host::{POOL, Settings, State, read_json, read_text, remove, write},
    inside,
    net::How,
    publisher::ImageIds,
    rules::Group,
    store,
    sys::{Cmd, Host},
};

pub const VM: &str = "gpu-vm";
pub const UNIT: &str = "gh-console-gpu";
pub const PHASE: &str = "gpu.phase";
const ADDRESS: &str = "10.78.0.10";
const VOLUME: &str = "gpu-data";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workload {
    pub name: String,
    pub image: String,
    pub port: u16,
    pub container_port: u16,
    /// Folder under /data: where the container sees it.
    pub volumes: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub files: Vec<Download>,
    pub ollama_models: Vec<String>,
    #[serde(default)]
    pub ollama_create: Vec<Recipe>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Download {
    pub url: String,
    /// Under /data.
    pub path: String,
}
/// An Ollama model made from another one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recipe {
    pub model: String,
    pub from: String,
    pub renderer: String,
    pub parser: String,
    pub parameters: serde_json::Map<String, Value>,
}

fn word(text: &str, more: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.len() <= 250
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || more.contains(c))
}
fn path(text: &str) -> bool {
    text.split('/').all(|part| word(part, "._-"))
}

impl Workload {
    pub fn check(&self) -> Result<()> {
        let name = (1..=60).contains(&self.name.len())
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:+ -".contains(c));
        let model = |text: &String| word(text, "._/:-");
        ensure!(name, "its name");
        ensure!(word(&self.image, "._/:@-"), "its image");
        ensure!(self.port > 1023 && self.container_port > 0, "its ports");
        ensure!(
            self.volumes
                .iter()
                .all(|(dir, to)| path(dir) && to.starts_with('/') && !to.contains([':', '\n'])),
            "its volumes"
        );
        let variable = |name: &String| {
            !name.starts_with(|c: char| c.is_ascii_digit())
                && !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        ensure!(
            self.env
                .iter()
                .all(|(name, value)| variable(name) && !value.contains(['\n', '\0'])),
            "its env"
        );
        let url = |url: &str| {
            url.starts_with("https://") && url.len() > 8 && !url.contains(char::is_whitespace)
        };
        ensure!(
            self.files.iter().all(|f| url(&f.url) && path(&f.path)),
            "its files"
        );
        ensure!(self.ollama_models.iter().all(model), "its models");
        ensure!(
            self.ollama_create
                .iter()
                .all(|r| [&r.model, &r.from, &r.renderer, &r.parser]
                    .into_iter()
                    .all(model)),
            "its ollama_create"
        );
        Ok(())
    }
    /// Where Ollama keeps its models' files in the VM.
    pub fn blobs(&self) -> Option<String> {
        self.volumes
            .iter()
            .find(|(_, to)| *to == "/root/.ollama")
            .map(|(dir, _)| format!("/data/{dir}/models/blobs"))
    }
}

/// The last line of what a program said, fit for a status.
fn last_line(text: &str) -> String {
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    line.chars()
        .skip(line.chars().count().saturating_sub(200))
        .collect()
}

impl Host {
    pub fn workload(&self) -> Option<Workload> {
        read_json(&self.paths.lib.join("workload.json"))
            .and_then(|w| serde_json::from_value(w).ok())
    }
    pub fn gpu<S: Into<String>>(&self, argv: impl IntoIterator<Item = S>) -> Cmd {
        self.in_vm(VM, argv)
    }

    pub fn gpu_run(&self, description: &[u8]) -> Result<String> {
        let slot = self
            .gpu_slot()
            .context("no slot on this host has a GPU (GPU_PCI)")?;
        ensure!(
            !self.paths.lib.join(format!("agent-paused-{slot}")).exists(),
            "agent VMs use the memory of {slot}; stop them first"
        );
        let workload: Workload =
            serde_json::from_slice(description).context("the workload description is not valid")?;
        workload
            .check()
            .map_err(|e| anyhow!("the workload description is not valid: {e}"))?;
        self.stop_unit(UNIT);
        self.store_stop();
        write(
            &self.paths.lib.join("workload.json"),
            serde_json::to_string(&workload)?,
        )?;
        self.note(PHASE, "starting");
        self.spawn(UNIT, &["gpu-apply"])?;
        Ok("starting".into())
    }

    /// In a unit of its own. Every step checks before it acts, so it can be run again at any time.
    pub fn gpu_apply(&self) -> Result<()> {
        remove(&self.paths.run.join("restore"));
        let done = self
            .workload()
            .context("no workload")
            .and_then(|w| self.gpu_bring_up(&w));
        match &done {
            Ok(()) => {
                self.note(PHASE, "ready");
                self.store_start()?;
            }
            Err(e) => self.note(PHASE, &format!("failed: {e:#}")),
        }
        done
    }

    fn gpu_bring_up(&self, workload: &Workload) -> Result<()> {
        let slot = self.gpu_slot().context("no slot with a GPU")?;
        let set = self.settings(&slot);
        self.gpu_take(&slot)?;
        self.gpu_vm(&set)?;
        self.gpu_docker()?;
        self.gpu_image(&workload.image)?;
        self.run(&self.gpu(["docker", "rm", "-f", "workload"]));
        for file in &workload.files {
            self.gpu_file(file)?;
        }
        self.gpu_container(workload)?;
        self.gpu_models(workload)
    }

    /// The card, from the slot's runner, after its job.
    fn gpu_take(&self, slot: &str) -> Result<()> {
        if !self.draining(slot) {
            write(&self.paths.lib.join("paused-slot"), slot)?;
        }
        for i in 0.. {
            if i % 6 == 0 {
                self.pause(slot)?; // again now and then: a slot that was starting up is idle later
            }
            if self.drained(slot) {
                break;
            }
            self.note(PHASE, &format!("waiting for {slot} to finish its job"));
            self.sleep(5);
        }
        Ok(())
    }

    fn gpu_vm(&self, set: &Settings) -> Result<()> {
        let bridge = Group::Gpu.bridge();
        if !self.ok(&cmd!["incus", "network", "show", bridge]) {
            self.note(PHASE, "creating the network");
            // Like the job VMs' network, the workload can't open connections to the LAN; unlike it, the LAN
            // can reach the workload (on the one published port).
            let create = cmd![
                "incus",
                "network",
                "create",
                bridge,
                "ipv4.address=10.78.0.1/24",
                "ipv4.nat=true",
                "ipv6.address=none",
                "security.acls=runner-egress",
                "security.acls.default.egress.action=allow",
                "security.acls.default.ingress.action=allow"
            ];
            self.must(&create, "could not create the GPU VM's network")?;
            self.access_apply(Group::Gpu, How::Reload)
                .context("the GPU VM's network rules")?;
            self.cap_ensure(Group::Gpu);
        }
        if !self.volume(VOLUME) {
            let create = cmd![
                "incus",
                "storage",
                "volume",
                "create",
                POOL,
                VOLUME,
                "--type=block",
                "size=300GiB"
            ];
            self.must(&create, "could not create the models volume")?;
        }
        if self.vm(VM).is_none() {
            self.note(PHASE, "creating the GPU VM");
            let golden = set.get("GOLDEN");
            self.must(
                &cmd!["incus", "copy", golden, VM],
                &format!("could not copy {golden}"),
            )?;
            let devices = [
                cmd![
                    "incus",
                    "config",
                    "device",
                    "override",
                    VM,
                    "eth0",
                    format!("network={bridge}"),
                    format!("ipv4.address={ADDRESS}")
                ],
                cmd![
                    "incus",
                    "config",
                    "device",
                    "add",
                    VM,
                    "data",
                    "disk",
                    format!("pool={POOL}"),
                    format!("source={VOLUME}")
                ],
                cmd![
                    "incus",
                    "config",
                    "device",
                    "add",
                    VM,
                    "gpu",
                    "gpu",
                    "gputype=physical",
                    format!("pci={}", set.get("GPU_PCI"))
                ],
            ];
            if let Err(e) = devices
                .iter()
                .try_for_each(|d| self.must(d, "could not configure the GPU VM"))
            {
                self.run(&cmd!["incus", "delete", "-f", VM]);
                return Err(e);
            }
        }
        if !self.vm_runs(VM) {
            self.note(PHASE, "starting the GPU VM");
            // It replaces the slot's job VM, so it gets the same share of the machine.
            let (cpu, memory) = (
                format!("limits.cpu={}", set.get("VM_CPU")),
                format!("limits.memory={}", set.get("VM_MEMORY")),
            );
            self.must(
                &cmd![
                    "incus",
                    "config",
                    "set",
                    VM,
                    cpu,
                    memory,
                    "boot.autostart=true"
                ],
                "could not configure the GPU VM",
            )?;
            self.must(&cmd!["incus", "start", VM], "the GPU VM did not start")?;
        }
        ensure!(self.vm_up(VM), "the GPU VM did not come up");
        Ok(())
    }

    fn gpu_docker(&self) -> Result<()> {
        self.push_self(VM)?;
        if !self.ok(&self.gpu(["test", "-e", "/opt/gpu-vm.ready"])) {
            self.note(PHASE, "installing Docker in the GPU VM (first time only)");
            let setup = self
                .gpu([inside::PROGRAM, "in-vm", "setup-gpu"])
                .limit(3600);
            self.must(&setup, "could not set up Docker in the GPU VM")?;
        }
        self.must(
            &self.gpu(["nvidia-smi", "-L"]),
            "the GPU VM does not see the GPU",
        )?;
        self.must(
            &self.gpu(["mountpoint", "-q", "/data"]),
            "the models volume is not mounted in the GPU VM",
        )?;
        self.must(
            &self.gpu([inside::PROGRAM, "in-vm", "setup-gpu-cgroups"]),
            "could not configure Docker in the GPU VM",
        )?;
        let up = (0..30).any(|_| {
            self.ok(&self.gpu(["docker", "info"])) || {
                self.sleep(2);
                false
            }
        });
        ensure!(up, "Docker does not run in the GPU VM");
        Ok(())
    }

    /// The publisher's image as it is now: kept if the VM has it, else from the NAS, else downloaded. Without
    /// an answer from the registry, `docker pull` decides.
    fn gpu_image(&self, image: &str) -> Result<()> {
        let ids = self.image_ids(image);
        let has = |ids: &ImageIds| self.gpu_has_image(image, ids) || self.image_restore(image, ids);
        if !ids.is_ok_and(|ids| has(&ids)) {
            self.note(PHASE, &format!("downloading {image}"));
            self.must(
                &self.gpu(["docker", "pull", "-q", image]).limit(6 * 3600),
                &format!("could not pull {image}"),
            )?;
        }
        Ok(())
    }
    /// Whether the VM has the image, and it is the publisher's.
    pub fn gpu_has_image(&self, image: &str, ids: &ImageIds) -> bool {
        let id = self.run(&self.gpu(["docker", "image", "inspect", "-f", "{{.Id}}", image]));
        id.ok() && ids.any(id.text().trim_start_matches("sha256:"))
    }

    fn gpu_file(&self, file: &Download) -> Result<()> {
        let path = format!("/data/{}", file.path);
        if self.ok(&self.gpu(["test", "-s", &path])) {
            return Ok(());
        }
        if self
            .url_blob(&file.url)
            .is_some_and(|blob| self.blob_restore(&blob, &path))
        {
            return Ok(());
        }
        let name = file.path.rsplit('/').next().unwrap_or_default();
        self.note(PHASE, &format!("downloading {name}"));
        let dir = path.rsplit_once('/').map_or("/data", |(dir, _)| dir);
        self.run(&self.gpu(["mkdir", "-p", dir]));
        let headers = self
            .run(&self.gpu(["curl", "-fsSIL", "--max-time", "20", &file.url]))
            .text()
            .to_lowercase();
        let size = headers
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("content-length:"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        write(&self.paths.run.join("gpu.total"), size)?;
        let part = format!("{path}.part");
        let get = self
            .gpu([
                "curl",
                "-fsSL",
                "--retry",
                "5",
                "--retry-delay",
                "5",
                "-C",
                "-",
                "-o",
                &part,
                &file.url,
            ])
            .limit(24 * 3600);
        self.must(&get, &format!("could not download {name}"))?;
        self.must(
            &self.gpu(["mv", &part, &path]),
            &format!("could not download {name}"),
        )
    }

    fn gpu_container(&self, workload: &Workload) -> Result<()> {
        let (name, port) = (&workload.name, workload.port);
        self.note(PHASE, &format!("starting {name}"));
        let volumes = workload
            .volumes
            .iter()
            .flat_map(|(dir, to)| ["-v".to_owned(), format!("/data/{dir}:{to}")]);
        let env = workload
            .env
            .iter()
            .flat_map(|(name, value)| ["-e".to_owned(), format!("{name}={value}")]);
        let run = self
            .gpu([
                "docker",
                "run",
                "-d",
                "--name",
                "workload",
                "--restart",
                "unless-stopped",
                "--gpus",
                "all",
                "-p",
            ])
            .args([format!("{port}:{}", workload.container_port)])
            .args(volumes.chain(env))
            .args([&workload.image]);
        self.must(&run, "the container did not start")?;
        let route = self
            .run(&cmd!["ip", "-4", "route", "get", "1.1.1.1"])
            .text();
        let lan = route
            .split_whitespace()
            .skip_while(|w| *w != "src")
            .nth(1)
            .context("this machine has no address")?
            .to_owned();
        self.run(&cmd!["incus", "config", "device", "remove", VM, "web"]);
        let publish = cmd![
            "incus",
            "config",
            "device",
            "add",
            VM,
            "web",
            "proxy",
            "nat=true",
            format!("listen=tcp:{lan}:{port}"),
            format!("connect=tcp:{ADDRESS}:{port}")
        ];
        self.must(&publish, &format!("could not publish port {port}"))?;
        for _ in 0..150 {
            if self.ok(&self.gpu([
                "curl",
                "-s",
                "-o",
                "/dev/null",
                "--max-time",
                "3",
                &format!("http://127.0.0.1:{port}/"),
            ])) {
                return Ok(());
            }
            let restarts = self
                .run(&self.gpu(["docker", "inspect", "-f", "{{.RestartCount}}", "workload"]))
                .text();
            ensure!(
                restarts.parse::<u32>().is_ok_and(|n| n < 3),
                "{name} keeps crashing (docker logs workload, in {VM})"
            );
            self.sleep(2);
        }
        bail!("{name} does not answer on port {port}")
    }

    fn gpu_models(&self, workload: &Workload) -> Result<()> {
        for model in &workload.ollama_models {
            if let Some(dir) = workload.blobs() {
                for blob in self.ollama_blobs(model) {
                    self.blob_restore(&blob, &format!("{dir}/sha256-{}", blob.sum));
                }
            }
            self.note(PHASE, &format!("downloading the model {model}"));
            let pull = self.run(
                &self
                    .gpu(["docker", "exec", "workload", "ollama", "pull", model])
                    .limit(24 * 3600),
            );
            let said = [pull.stdout.as_slice(), pull.stderr.as_slice()].concat();
            ensure!(
                pull.ok(),
                "could not pull the model {model}: {}",
                last_line(&String::from_utf8_lossy(&said))
            );
        }
        for recipe in &workload.ollama_create {
            self.note(PHASE, &format!("setting up the model {}", recipe.model));
            let mut body = json!(recipe);
            body["stream"] = json!(false);
            let url = format!("http://127.0.0.1:{}/api/create", workload.port);
            let body = body.to_string();
            let create = [
                "curl",
                "-sS",
                "--fail-with-body",
                "--max-time",
                "600",
                "-H",
                "Content-Type: application/json",
                "-d",
                &body,
                &url,
            ];
            let done = self.run(&self.gpu(create).limit(700));
            ensure!(
                done.ok(),
                "could not set up the model: {}",
                last_line(&format!("{}\n{}", done.complaint(), done.text()))
            );
        }
        Ok(())
    }

    /// The card back to the runner.
    pub fn gpu_release(&self) -> Result<String> {
        self.stop_unit(UNIT);
        self.store_stop();
        remove(&self.paths.lib.join("workload.json"));
        self.note(PHASE, "giving the GPU back");
        let stopped = match self.vm(VM) {
            None => Ok(()),
            Some(state) => {
                let stop = if state == State::Running {
                    self.vm_stop(VM, 60)
                } else {
                    Ok(())
                };
                self.run(&cmd!["incus", "config", "set", VM, "boot.autostart=false"]);
                stop
            }
        };
        if let Err(e) = stopped {
            self.note(PHASE, &format!("failed: {e:#}"));
            return Err(e);
        }
        self.forget_note(PHASE);
        // Only a slot this paused: one you had paused yourself stays paused.
        let paused = self.paths.lib.join("paused-slot");
        let slot = read_text(&paused).trim().to_owned();
        if slot.is_empty() {
            return Ok("GPU free; the runner slot was already paused and stays so".into());
        }
        remove(&paused);
        self.resume(&slot)
    }

    /// The file being downloaded in the GPU VM: how much is there, of how much. Ollama makes its file full
    /// size at once and fills it in, so what counts is the space it takes.
    fn gpu_download(&self) -> Option<Value> {
        let clock = self.uptime();
        if let Some((total, file)) = read_text(&self.paths.run.join("restore")).split_once(' ') {
            let here = fs::metadata(self.paths.stage.join("in").join(file)).map_or(0, |m| m.len());
            return Some(
                json!({ "file": file, "done": here, "total": total.parse::<u64>().ok()?, "clock": clock, "from_nas": true }),
            );
        }
        let find = [
            "find",
            "/data",
            "-xdev",
            "-maxdepth",
            "8",
            "-type",
            "f",
            "-mmin",
            "-2",
            "(",
            "-name",
            "sha256-*-partial",
            "-o",
            "-name",
            "*.part",
            ")",
            "-printf",
            "%T@ %b %s %f\n",
        ];
        let found = self.run(&self.gpu(find).limit(5)).text();
        let entry = |line: &str| {
            let words: Vec<_> = line.splitn(4, ' ').collect();
            let [at, blocks, size, file] = words[..] else {
                return None;
            };
            Some((
                at.parse::<f64>().ok()?,
                blocks.parse::<u64>().ok()?,
                size.parse::<u64>().ok()?,
                file.to_owned(),
            ))
        };
        let (_, blocks, size, file) = found
            .lines()
            .filter_map(entry)
            .max_by(|a, b| a.0.total_cmp(&b.0))?;
        let (here, total) = if file.ends_with(".part") {
            (
                size,
                read_text(&self.paths.run.join("gpu.total"))
                    .trim()
                    .parse()
                    .unwrap_or(0),
            )
        } else {
            ((blocks * 512).min(size), size)
        };
        Some(json!({ "file": file, "done": here, "total": total, "clock": clock }))
    }

    /// Null on a machine without one.
    pub fn gpu_status(&self) -> Value {
        let Some(slot) = self.gpu_slot() else {
            return Value::Null;
        };
        let state = self.vm(VM);
        let runs = state == Some(State::Running);
        let query = [
            "nvidia-smi",
            "--query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw",
            "--format=csv,noheader,nounits",
        ];
        let stats = runs.then(|| self.run(&self.gpu(query).limit(5)).text()).filter(|s| !s.is_empty()).map(|text| {
            let n: Vec<Option<f64>> = text.lines().next().unwrap_or_default().split(',').map(|v| v.trim().parse().ok()).collect();
            let at = |i: usize| n.get(i).copied().flatten();
            json!({ "util": at(0), "mem_used": at(1), "mem_total": at(2), "temp": at(3), "watts": at(4) })
        });
        let switching = self.active(UNIT);
        let phase = self.noted(PHASE);
        let vm = match state {
            Some(State::Running) => "RUNNING",
            Some(_) => "STOPPED",
            None => "",
        };
        json!({ "slot": slot, "vm": vm, "workload": read_json(&self.paths.lib.join("workload.json")), "phase_since": phase.as_ref().map_or(0, |p| p.at),
            "phase": phase.map_or(String::new(), |p| p.text), "switching": switching, "download": if runs && switching { self.gpu_download() } else { None },
            "store": store::status(self), "stats": stats })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        fake::{Pretend, World, done, failed},
        sys::Done,
    };

    pub fn spec() -> Value {
        json!({ "name": "Test", "image": "ollama/ollama:latest", "port": 11434, "container_port": 11434, "volumes": { "ollama": "/root/.ollama" },
            "env": { "A": "b c" }, "files": [{ "url": "https://example.com/m.bin", "path": "models/m.bin" }], "ollama_models": ["hf.co/u/M-GGUF:M.gguf"],
            "ollama_create": [{ "model": "m", "from": "hf.co/u/M-GGUF:M.gguf", "renderer": "qwen4", "parser": "qwen4", "parameters": { "stop": ["<x>"] } }] })
    }
    /// GitHub lets the runner go; nothing else on the internet answers.
    fn curl(_: &mut World, cmd: &Cmd, _: &[u8]) -> Done {
        match cmd.line() {
            line if !line.contains("api.github.com") => failed(22, "no answer"),
            line if line.contains("DELETE") => done(""),
            _ => done("{\"runners\":[{\"name\":\"a\",\"id\":1},{\"name\":\"b\",\"id\":2}]}"),
        }
    }
    pub fn machine() -> Pretend {
        let host = Pretend::new(&["a", "b"]);
        fs::write(
            host.paths.etc.join("a.env"),
            "EXTRA_LABELS=gpu\nGPU_PCI=0000:01:00.0\n",
        )
        .expect("settings");
        host.on("curl", curl);
        host.on("journalctl", |world, cmd, _| {
            let gone = cmd.line().contains("gh-runner@a") && !world.vms.contains_key("job-a");
            done(if gone {
                "9 h s: [a] draining"
            } else {
                "1 h s: [a] listening for a job"
            })
        });
        host.on("incus exec", |world, cmd, _| {
            let line = cmd.line();
            if world
                .vms
                .get(&cmd.argv[2])
                .is_none_or(|vm| vm.state != "RUNNING")
            {
                failed(1, "not running")
            } else if line.contains("test -s") || line.contains("image inspect") {
                failed(1, "")
            } else if line.contains("RestartCount") {
                done("0")
            } else {
                done("")
            }
        });
        host
    }
    pub fn run(host: &Pretend) -> Result<()> {
        host.gpu_run(spec().to_string().as_bytes())?;
        host.gpu_apply()
    }
    fn phase(host: &Pretend) -> String {
        host.noted(PHASE).map(|n| n.text).unwrap_or_default()
    }

    #[test]
    fn a_workload_takes_the_card_and_gives_it_back() {
        let host = machine();
        run(&host).expect("up");
        assert_eq!(host.world().spawned, ["gh-console-gpu gpu-apply"]);
        assert_eq!(phase(&host), "ready");
        let at = |what: &str| {
            host.world()
                .log
                .iter()
                .position(|l| l.contains(what))
                .unwrap_or_else(|| panic!("{what}"))
        };
        assert!(
            at("delete -f job-a") < at("incus start gpu-vm"),
            "the runner is off the card first"
        );
        assert!(host.draining("a") && !host.draining("b"));
        at(
            "docker run -d --name workload --restart unless-stopped --gpus all -p 11434:11434 -v /data/ollama:/root/.ollama -e A=b c ollama/ollama:latest",
        );
        assert!(at("ollama pull hf.co/u/M-GGUF:M.gguf") < at("\"renderer\":\"qwen4\""));
        assert!(host.resume("a").is_err(), "not while it is used");
        host.gpu_apply().expect("again");
        assert_eq!(host.ran("incus copy"), 1);
        host.gpu_release().expect("released");
        assert!(!host.vm_runs(VM) && !host.draining("a") && host.workload().is_none());
    }

    #[test]
    fn a_slot_you_paused_stays_paused() {
        let host = machine();
        host.pause("a").expect("paused");
        run(&host).expect("up");
        assert!(host.gpu_release().expect("released").contains("stays so") && host.draining("a"));
    }

    #[test]
    fn odd_descriptions_are_refused() {
        let cases: [(&str, Value); 14] = [
            ("/image", json!("-v /:/x")),
            ("/port", json!(80)),
            ("/port", json!(70000)),
            ("/env", json!({ "A": "x\ny" })),
            ("/env", json!({ "A-B": "" })),
            ("/volumes", json!({ "../etc": "/x" })),
            ("/volumes", json!({ "a": "/x:ro" })),
            ("/files/0/path", json!("../../x")),
            ("/files/0/url", json!("file:///etc/passwd")),
            ("/ollama_models", json!(["-x"])),
            ("/ollama_create/0/from", json!("--x")),
            ("/ollama_create/0/parameters", json!("x")),
            ("/name", json!("a\nb")),
            ("/container_port", json!(0)),
        ];
        for (at, value) in cases {
            let mut odd = spec();
            *odd.pointer_mut(at).expect("a field") = value.clone();
            assert!(
                machine().gpu_run(odd.to_string().as_bytes()).is_err(),
                "{at}: {value}"
            );
        }
        let mut plain = spec();
        plain
            .as_object_mut()
            .expect("an object")
            .remove("ollama_create");
        machine()
            .gpu_run(plain.to_string().as_bytes())
            .expect("fine");
        assert!(
            Pretend::new(&["b"])
                .gpu_run(spec().to_string().as_bytes())
                .is_err(),
            "no GPU here"
        );
    }

    #[test]
    fn what_goes_wrong_is_named() {
        for (broken, says) in [
            ("device add gpu-vm gpu", "could not configure the GPU VM"),
            (
                "ollama pull",
                "could not pull the model hf.co/u/M-GGUF:M.gguf",
            ),
            ("docker run", "the container did not start"),
            ("nvidia-smi", "does not see the GPU"),
            ("127.0.0.1:11434/", "does not answer on port 11434"),
        ] {
            let host = machine();
            host.world().fail.push(broken.into());
            assert!(run(&host).is_err());
            assert!(
                phase(&host).starts_with("failed: ") && phase(&host).contains(says),
                "{broken}: {}",
                phase(&host)
            );
            assert_eq!(
                host.vm(VM).is_none(),
                broken.starts_with("device"),
                "a half-made one is not kept"
            );
        }
    }

    #[test]
    fn a_download_shows_how_far_it_is() {
        let host = machine();
        run(&host).expect("up");
        host.world().units.insert(UNIT.into(), "activating".into());
        host.on("incus exec", |_, cmd, _| match cmd.line() {
            line if line.contains("find /data") => {
                done("5.0 2000 4096000 sha256-ab-partial\n4.0 1 1 old.part\n")
            }
            line if line.contains("nvidia-smi") => done("97, 10240, 24576, 61, [N/A]"),
            _ => done(""),
        });
        let now = host.gpu_status();
        assert_eq!(
            now["download"],
            json!({ "file": "sha256-ab-partial", "done": 1_024_000, "total": 4_096_000, "clock": 0.0 })
        );
        assert_eq!(
            (
                now["stats"]["util"].as_f64(),
                now["stats"]["watts"].is_null(),
                now["switching"].as_bool()
            ),
            (Some(97.0), true, Some(true))
        );
        host.on("incus exec", |_, _, _| done("5.0 8 700 m.bin.part"));
        write(&host.paths.run.join("gpu.total"), "1000").expect("written");
        assert_eq!(host.gpu_status()["download"]["total"], 1000);
    }
}
