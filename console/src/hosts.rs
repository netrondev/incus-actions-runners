//! Talking to the machines, through the system's own `ssh` (your keys, agent and known hosts).

use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use crate::config::Host;

const HELPER: &str = include_str!("../host/console-helper.sh");
const PROBE: &str = include_str!("../host/server-probe.sh");
const HELPER_PATH: &str = "/opt/gh-runners/console-helper.sh";

/// What the helper can be asked. Only these words reach a host's command line.
pub enum Ask<'a> {
    Status,
    Logs(&'a str),
    Pause(&'a str),
    Resume(&'a str),
    GpuRun(Vec<u8>),
    GpuRelease,
    /// MB/s to and from the internet for each VM; 0 is no cap.
    Cap(u16),
    /// What a group of VMs may reach; the rules are checked by the helper.
    Net(&'a str, Vec<u8>),
    /// Makes the sandbox: its size.
    SandboxCreate(Vec<u8>),
    Sandbox(SandboxAct),
}

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxAct {
    Start,
    Stop,
    Wipe,
    Delete,
}

impl SandboxAct {
    fn word(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Wipe => "wipe",
            Self::Delete => "delete",
        }
    }
}

impl Ask<'_> {
    /// For the log: a workload's description stays out of it, its `env` may hold secrets.
    pub fn label(&self) -> String {
        match self {
            Self::Status => "status".into(),
            Self::Logs(slot) => format!("logs {slot}"),
            Self::Pause(slot) => format!("pause {slot}"),
            Self::Resume(slot) => format!("resume {slot}"),
            Self::GpuRun(_) => "gpu-run".into(),
            Self::GpuRelease => "gpu-release".into(),
            Self::Cap(rate) => format!("cap {rate}"),
            Self::Net(group, rules) => format!("net {group} {}", String::from_utf8_lossy(rules)),
            Self::SandboxCreate(_) => "sandbox-create".into(),
            Self::Sandbox(act) => format!("sandbox-{}", act.word()),
        }
    }
}

pub struct Ssh {
    control_dir: PathBuf,
}

impl Ssh {
    pub fn new() -> Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .context("XDG_RUNTIME_DIR is not set")?;
        let control_dir = base.join("runner-console");
        std::fs::create_dir_all(&control_dir)?;
        Ok(Self { control_dir })
    }

    async fn run(
        &self,
        host: &Host,
        command: &str,
        stdin: &[u8],
        limit: Duration,
    ) -> Result<String> {
        let mut child = Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
            // One connection a host, kept open between polls.
            .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
            .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"])
            .arg("-o")
            .arg(format!("ControlPath={}/%C", self.control_dir.display()))
            .args(["-l", &host.user, "--", &host.address, command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting ssh")?;
        let mut input = child.stdin.take().context("ssh has no stdin")?;
        let exchange = async {
            // The far side may finish without reading it all; its exit status says how it went.
            let write = async {
                let _ = input.write_all(stdin).await;
                drop(input);
            };
            let (_, output) = tokio::join!(write, child.wait_with_output());
            output
        };
        let output = timeout(limit, exchange)
            .await
            .with_context(|| format!("{} did not answer in {}s", host.name, limit.as_secs()))??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr.lines().rfind(|l| !l.trim().is_empty());
            bail!("{}", last.unwrap_or("the command failed without a message"));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Facts any Linux machine can give.
    pub async fn probe(&self, host: &Host) -> Result<Value> {
        let out = self
            .run(host, "sh -s", PROBE.as_bytes(), Duration::from_secs(15))
            .await?;
        Ok(parse_probe(&out))
    }

    pub async fn helper(&self, host: &Host, ask: Ask<'_>) -> Result<String> {
        let (args, input, changes) = match ask {
            Ask::Status => ("status".to_owned(), None, false),
            Ask::Logs(slot) => (format!("logs {}", word(slot)?), None, false),
            Ask::Pause(slot) => (format!("pause {}", word(slot)?), None, true),
            Ask::Resume(slot) => (format!("resume {}", word(slot)?), None, true),
            Ask::GpuRun(spec) => ("gpu-run".to_owned(), Some(spec), true),
            Ask::GpuRelease => ("gpu-release".to_owned(), None, true),
            Ask::Cap(rate) => (format!("cap {rate}"), None, true),
            Ask::Net(group, rules) => (format!("net {}", word(group)?), Some(rules), true),
            Ask::SandboxCreate(size) => ("sandbox-create".to_owned(), Some(size), true),
            Ask::Sandbox(act) => (format!("sandbox-{}", act.word()), None, true),
        };
        // Reading works before anything is installed, by sending the script along; changing
        // things needs the installed, root-owned copy.
        let command = if changes {
            format!(
                "[ -x {HELPER_PATH} ] || {{ echo 'the console helper is not installed on this host yet: run console/host/install.sh {}@{}' >&2; exit 1; }}; exec sudo -n {HELPER_PATH} {args}",
                host.user, host.address
            )
        } else {
            format!(
                "if [ -x {HELPER_PATH} ]; then exec sudo -n {HELPER_PATH} {args}; else exec sudo -n bash -s -- {args}; fi"
            )
        };
        let stdin = input
            .as_deref()
            .unwrap_or(if changes { b"" } else { HELPER.as_bytes() });
        let limit = Duration::from_secs(if changes { 120 } else { 25 });
        self.run(host, &command, stdin, limit).await
    }

    pub async fn status(&self, host: &Host) -> Result<Value> {
        let out = self.helper(host, Ask::Status).await?;
        serde_json::from_str(out.trim()).context("the host's status was not readable")
    }
}

/// This machine's address on the way to a host: what a VM there would call "your computer".
pub async fn own_address(host: &str) -> Option<String> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect((host, 22)).await.ok()?; // sends nothing
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

fn word(s: &str) -> Result<&str> {
    let ok = s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        bail!("not a slot name: {s:?}");
    }
    Ok(s)
}

/// `key=value` lines; `gpu` and `container` may repeat. Numbers become numbers.
fn parse_probe(out: &str) -> Value {
    let mut facts = Map::new();
    let (mut gpus, mut containers, mut ticks) = (Vec::new(), Vec::new(), Vec::new());
    for line in out.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "gpu" => gpus.push(json!(value)),
            "ticks" => {
                let pair: Vec<f64> = value.split(' ').filter_map(|n| n.parse().ok()).collect();
                ticks.push(json!(pair));
            }
            "container" => {
                let (name, status) = value.split_once('\t').unwrap_or((value, ""));
                containers.push(json!({ "name": name, "status": status }));
            }
            _ => {
                let value = value
                    .parse::<f64>()
                    .map_or_else(|_| json!(value), |n| json!(n));
                facts.insert(key.to_owned(), value);
            }
        }
    }
    facts.insert("gpus".into(), gpus.into());
    facts.insert("ticks".into(), ticks.into());
    facts.insert("containers".into(), containers.into());
    facts.into()
}

/// Machines on a /24 that accept SSH connections.
pub async fn discover(net: &str) -> Vec<Value> {
    let tries = (1..=254u8).map(|last| {
        let ip = format!("{net}.{last}");
        tokio::spawn(async move {
            let open = timeout(
                Duration::from_millis(800),
                tokio::net::TcpStream::connect((ip.as_str(), 22)),
            )
            .await;
            if !matches!(open, Ok(Ok(_))) {
                return None;
            }
            let found = timeout(
                Duration::from_secs(3),
                Command::new("getent").args(["hosts", &ip]).output(),
            )
            .await;
            let name = match found {
                Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned(),
                _ => String::new(),
            };
            Some(json!({ "address": ip, "name": name }))
        })
    });
    let mut found = Vec::new();
    for task in tries.collect::<Vec<_>>() {
        if let Ok(Some(machine)) = task.await {
            found.push(machine);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_lines_become_facts() {
        let v = parse_probe(
            "hostname=box\ncpus=8\nload=0.25\ngpu=A\ngpu=B\ncontainer=web\tUp 2 days\nticks=5 20\nnoise\n",
        );
        assert_eq!(v["hostname"], "box");
        assert_eq!(v["cpus"], 8.0);
        assert_eq!(v["ticks"], json!([[5.0, 20.0]]));
        assert_eq!(v["gpus"].as_array().map(Vec::len), Some(2));
        assert_eq!(v["containers"][0]["status"], "Up 2 days");
    }

    #[test]
    fn slot_names_cannot_carry_shell() {
        assert!(word("alpha-2").is_ok());
        for bad in ["", "a b", "a;reboot", "$(x)", "-n", "a\nb"] {
            assert!(word(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
