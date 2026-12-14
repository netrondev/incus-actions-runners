//! The configuration file (what exists: hosts, repositories, workloads) and the settings the UI
//! saves (how it is shown, machines added by hand).

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Extra names the page may be opened under, e.g. `console.lan:7070`.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    /// `owner/name` repositories whose queue, runs and pull requests are shown.
    #[serde(default)]
    pub repos: Vec<String>,
    /// IPv4 /24 networks "Find machines" looks through, as their first three numbers: `192.168.1`.
    #[serde(default)]
    pub discover: Vec<String>,
    #[serde(default, rename = "host")]
    pub hosts: Vec<Host>,
    #[serde(default, rename = "workload")]
    pub workloads: Vec<Workload>,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 7070))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HostKind {
    /// Has runner slots (gh-runner@ units).
    Runner,
    /// Any other Linux machine: shown, not controlled.
    Server,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub name: String,
    pub address: String,
    pub user: String,
    pub kind: HostKind,
    /// Memory of the passed-through GPU, to warn about workloads that need more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_gb: Option<u32>,
}

impl Host {
    /// Both end up on an ssh command line and in URLs, so only plain names get through.
    pub fn validate(&self) -> Result<()> {
        let plain = |s: &str| {
            s.starts_with(|c: char| c.is_ascii_alphanumeric())
                && s.len() <= 253
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        };
        for (what, value) in [
            ("name", &self.name),
            ("address", &self.address),
            ("user", &self.user),
        ] {
            if !plain(value) {
                bail!("host {what} {value:?}: use letters, digits, dots and dashes");
            }
        }
        Ok(())
    }
}

/// A container for the GPU VM. The host helper checks it again before running it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub image: String,
    /// The port on the host's LAN address.
    pub port: u16,
    pub container_port: u16,
    /// Folder on the models volume -> path in the container.
    #[serde(default)]
    pub volumes: BTreeMap<String, String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Downloaded to the models volume before the container starts, once.
    #[serde(default)]
    pub files: Vec<Download>,
    /// Pulled with `ollama pull` once the container answers.
    #[serde(default)]
    pub ollama_models: Vec<String>,
    /// Made from the pulled models, through Ollama's own /api/create.
    #[serde(default)]
    pub ollama_create: Vec<OllamaModel>,
    #[serde(default)]
    pub min_vram_gb: u32,
}

/// A pulled model under another name, with the chat format its publisher left out.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OllamaModel {
    pub model: String,
    pub from: String,
    /// Built into Ollama, like "qwen4": how messages become a prompt, and the reply thinking,
    /// text and tool calls.
    pub renderer: String,
    pub parser: String,
    #[serde(default)]
    pub parameters: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub url: String,
    pub path: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "reading {} (start from config.example.toml)",
                path.display()
            )
        })?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        let mut names = std::collections::HashSet::new();
        for host in &config.hosts {
            host.validate()?;
            if !names.insert(&host.name) {
                bail!("two hosts are named {}", host.name);
            }
        }
        for repo in &config.repos {
            if repo.split('/').filter(|part| !part.is_empty()).count() != 2 {
                bail!("repository {repo:?}: write it as owner/name");
            }
        }
        for net in &config.discover {
            let parts: Vec<_> = net.split('.').map(str::parse::<u8>).collect();
            if parts.len() != 3 || parts.iter().any(Result::is_err) {
                bail!("discover {net:?}: write the first three numbers, like \"192.168.1\"");
            }
        }
        Ok(config)
    }
}

/// What the UI saves. `ui` is the page's own business.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Settings {
    #[serde(default)]
    pub ui: Value,
    #[serde(default)]
    pub extra_hosts: Vec<Host>,
}

pub struct SettingsFile(pub PathBuf);

impl SettingsFile {
    pub fn load(&self) -> Result<Settings> {
        match std::fs::read_to_string(&self.0) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("reading {}", self.0.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.0.display())),
        }
    }

    /// Writes beside the file and renames, so a crash can't leave half a file.
    pub fn save(&self, settings: &Settings) -> Result<()> {
        if let Some(dir) = self.0.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let new = self.0.with_extension("json.new");
        std::fs::write(&new, serde_json::to_vec_pretty(settings)?)?;
        std::fs::rename(&new, &self.0).with_context(|| format!("saving {}", self.0.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_is_valid() {
        let config = Config::parse(include_str!("../config.example.toml")).expect("example parses");
        assert!(config.hosts.iter().any(|h| h.kind == HostKind::Runner));
        assert!(!config.workloads.is_empty());
        assert!(config.listen.ip().is_loopback());
    }

    #[test]
    fn a_host_cannot_smuggle_an_ssh_option() {
        for address in ["-oProxyCommand=x", "a b", "", "a;b", "$(x)"] {
            let host = Host {
                name: "x".into(),
                address: address.into(),
                user: "me".into(),
                kind: HostKind::Server,
                vram_gb: None,
            };
            assert!(host.validate().is_err(), "{address:?} was accepted");
        }
    }
}
