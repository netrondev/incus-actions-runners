//! Talking to the machines, through the system's own `ssh` (your keys, agent and known hosts).

use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

use crate::{config::Host, probe};

/// What this console would put on a machine, to tell which machines have something else.
pub fn release() -> Value {
    json!({ "version": common::VERSION, "code": common::CODE })
}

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
    /// Makes a VM for an AI session; the helper checks the description.
    AgentCreate(Vec<u8>),
    /// The name, and the owner the one who asks claims to be (`logins::owner`); none for the page.
    Agent(AgentAct, &'a str, Option<&'a str>),
    /// A VM or container the console did not make; the helper refuses its own and the runners' base.
    Other(OtherAct, &'a str),
}

#[derive(Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OtherAct {
    Stop,
    Delete,
}

impl OtherAct {
    fn word(self) -> &'static str {
        match self {
            Self::Stop => "other-stop",
            Self::Delete => "other-delete",
        }
    }
}

#[derive(Clone, Copy, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentAct {
    Start,
    Stop,
    /// The whole VM to the NAS.
    Save,
    /// The VM and what was saved of it.
    Delete,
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

impl AgentAct {
    fn word(self) -> &'static str {
        match self {
            Self::Start => "agent-start",
            Self::Stop => "agent-stop",
            Self::Save => "agent-save",
            Self::Delete => "agent-delete",
        }
    }
}

fn owned(command: &str, name: &str, owner: Option<&str>) -> Result<String> {
    let owner = owner.map(word).transpose()?.unwrap_or_default();
    Ok(format!("{command} {} {owner}", word(name)?)
        .trim_end()
        .to_owned())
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
            Self::AgentCreate(_) => "agent-create".into(),
            Self::Agent(act, name, _) => format!("{} {name}", act.word()),
            Self::Other(act, name) => format!("{} {name}", act.word()),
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

    /// A folder nobody else can read, gone when you log out.
    pub fn private_dir(&self) -> &std::path::Path {
        &self.control_dir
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
            .run(host, probe::COMMAND, b"", Duration::from_secs(15))
            .await?;
        Ok(probe::facts(&out))
    }

    pub async fn helper(&self, host: &Host, ask: Ask<'_>) -> Result<String> {
        let (args, input, reads) = match ask {
            Ask::Status => ("status".to_owned(), None, true),
            Ask::Logs(slot) => (format!("logs {}", word(slot)?), None, true),
            Ask::Pause(slot) => (format!("pause {}", word(slot)?), None, false),
            Ask::Resume(slot) => (format!("resume {}", word(slot)?), None, false),
            Ask::GpuRun(spec) => ("gpu-run".to_owned(), Some(spec), false),
            Ask::GpuRelease => ("gpu-release".to_owned(), None, false),
            Ask::Cap(rate) => (format!("cap {rate}"), None, false),
            Ask::Net(group, rules) => (format!("net {}", word(group)?), Some(rules), false),
            Ask::SandboxCreate(size) => ("sandbox-create".to_owned(), Some(size), false),
            Ask::Sandbox(act) => (format!("sandbox-{}", act.word()), None, false),
            Ask::AgentCreate(spec) => ("agent-create".to_owned(), Some(spec), false),
            Ask::Agent(act, name, owner) => (owned(act.word(), name, owner)?, None, false),
            Ask::Other(act, name) => (format!("{} {}", act.word(), word(name)?), None, false),
        };
        let limit = Duration::from_secs(if reads { 25 } else { 120 });
        let input = input.unwrap_or_default();
        self.run(host, &installed(host, &args), &input, limit).await
    }

    /// A command in an agent VM: what came out of it, and its exit code. `limit` is the command's own.
    pub async fn agent_run(
        &self,
        host: &Host,
        name: &str,
        owner: &str,
        spec: &[u8],
        limit: Duration,
    ) -> Result<Value> {
        let command = installed(host, &owned("agent-run", name, Some(owner))?);
        let out = self
            .run(host, &command, spec, limit + Duration::from_secs(45))
            .await?;
        serde_json::from_str(out.trim()).context("the command's result was not readable")
    }

    pub async fn status(&self, host: &Host) -> Result<Value> {
        let out = self.helper(host, Ask::Status).await?;
        serde_json::from_str(out.trim()).context("the host's status was not readable")
    }
}

/// Only this program may be run as root there.
fn installed(host: &Host, args: &str) -> String {
    let helper = common::HELPER;
    format!(
        "[ -x {helper} ] || {{ echo 'the helper is not installed on this machine yet: run runner-console deploy {}@{}' >&2; exit 1; }}; exec sudo -n {helper} {args}",
        host.user, host.address
    )
}

/// This machine's address on the way to a host: what a VM there would call "your computer".
pub async fn own_address(host: &str) -> Option<String> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect((host, 22)).await.ok()?; // sends nothing
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

pub fn word(s: &str) -> Result<&str> {
    let ok = s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        bail!("not a proper name: {s:?}");
    }
    Ok(s)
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
    fn agent_names_and_owners_cannot_carry_shell() {
        assert_eq!(
            owned("agent-stop", "fix", Some("ab12")).expect("fine"),
            "agent-stop fix ab12"
        );
        assert_eq!(
            owned("agent-stop", "fix", None).expect("fine"),
            "agent-stop fix"
        );
        assert!(
            owned("agent-stop", "fix ab12", None).is_err()
                && owned("agent-stop", "fix", Some("a;b")).is_err()
        );
        assert!(
            owned("agent-stop", "fix", Some("")).is_err(),
            "an empty owner is not the page"
        );
    }

    #[test]
    fn slot_names_cannot_carry_shell() {
        assert!(word("alpha-2").is_ok());
        for bad in ["", "a b", "a;reboot", "$(x)", "-n", "a\nb"] {
            assert!(word(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
