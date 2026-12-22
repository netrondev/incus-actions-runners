//! What opens an agent VM, made here when it is asked for and given only to the session that asked: an SSH
//! key for its root, and a token for this service. Neither is kept: the VM has the public half of the key,
//! and the machines a hash of the token (`owner`), which opens nothing here.

use std::{fs, io::Read, os::unix::fs::DirBuilderExt, path::Path};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn token() -> Result<String> {
    let mut random = [0; 24];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(hex(&random))
}

/// What the machines know a token by.
pub fn owner(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

pub struct Key {
    pub private: String,
    pub public: String,
}

/// `dir` is one only this user can read; the key is there for a moment.
pub async fn key(dir: &Path, name: &str) -> Result<Key> {
    let dir = dir.join(format!("key-{}", token()?));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let made = make(&dir.join("key"), name).await;
    fs::remove_dir_all(&dir)?;
    made
}
async fn make(file: &Path, name: &str) -> Result<Key> {
    let comment = format!("agent-{name}");
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", &comment, "-f"])
        .arg(file)
        .output()
        .await;
    let made = made.context("starting ssh-keygen")?;
    if !made.status.success() {
        bail!(
            "ssh-keygen: {}",
            String::from_utf8_lossy(&made.stderr).trim()
        );
    }
    let public = fs::read_to_string(file.with_extension("pub"))?;
    let public = public
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Key {
        private: fs::read_to_string(file)?,
        public,
    })
}

/// How to log in to a VM that runs, with the key its session has.
pub fn ssh(vm: &Value) -> Value {
    let (Some(name), Some(ip), Some(key)) = (
        vm["name"].as_str(),
        vm["ip"].as_str(),
        vm["host_key"].as_str(),
    ) else {
        return json!("not set up yet");
    };
    let host = format!("agent-{name}.local");
    json!({
        "command": format!("ssh -i KEY_FILE -o IdentitiesOnly=yes root@{host}"),
        "known_hosts": format!("{host},{ip} {key}"),
        "ip": ip,
        "note": "KEY_FILE is where you keep the private key vm_create gave you. Add the known_hosts line to ~/.ssh/known_hosts.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_login_is_new_and_not_kept() {
        let dir = std::env::temp_dir().join(format!("runner-console-keys-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("a folder");
        let (one, two) = (
            key(&dir, "fix").await.expect("a key"),
            key(&dir, "fix").await.expect("a key"),
        );
        assert!(
            one.private
                .starts_with("-----BEGIN OPENSSH PRIVATE KEY-----\n")
                && one.public.starts_with("ssh-ed25519 ")
        );
        assert!(one.public != two.public && !one.public.contains("fix"));
        assert_eq!(fs::read_dir(&dir).expect("a folder").count(), 0);
        fs::remove_dir_all(dir).expect("removed");
        let (one, two) = (token().expect("a token"), token().expect("a token"));
        assert!(one != two && one.len() == 48 && owner(&one) != one && owner(&one).len() == 64);
        assert_eq!(
            owner("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_way_in_is_shown_once_it_is_there() {
        let vm = json!({ "name": "fix", "ip": "192.168.7.9", "host_key": "ssh-ed25519 AAAA" });
        assert_eq!(
            ssh(&vm)["known_hosts"],
            "agent-fix.local,192.168.7.9 ssh-ed25519 AAAA"
        );
        assert!(ssh(&json!({ "name": "fix" })).is_string());
    }
}
