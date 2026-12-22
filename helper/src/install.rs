//! Puts this program on the machine it runs on, with its units and the right to run it. `runner-console
//! deploy user@machine` copies it there and runs this. Nothing of yours is replaced: not the settings in
//! /etc/gh-runners, and no slot is restarted or started.

use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::{Context, Result, ensure};

use crate::{cmd, host::private_dir, rules::Group, sys::Host};

const UNITS: [(&str, &str); 5] = [
    (
        "gh-runner@.service",
        include_str!("../host/gh-runner@.service"),
    ),
    (
        "gh-console-cap@.service",
        include_str!("../host/gh-console-cap@.service"),
    ),
    (
        "gh-console-proxy.service",
        include_str!("../host/gh-console-proxy.service"),
    ),
    (
        "gh-console-agents.service",
        include_str!("../host/gh-console-agents.service"),
    ),
    (
        "gh-console-agents.timer",
        include_str!("../host/gh-console-agents.timer"),
    ),
];
const SETTINGS: [(&str, &str); 2] = [
    ("config.env", include_str!("../host/config.env.example")),
    ("cache.env", include_str!("../host/cache.env.example")),
];

/// In one step, and only when it differs: programs that run keep the file they were started from.
fn put(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    if fs::read(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let new = path.with_extension("new");
    let done = fs::write(&new, content)
        .and_then(|()| fs::set_permissions(&new, fs::Permissions::from_mode(mode)))
        .and_then(|()| fs::rename(&new, path));
    done.with_context(|| format!("writing {}", path.display()))
}

impl Host {
    /// `user` may run it, and only it, as root without a password: that is how the console does.
    pub fn install(&self, user: &str) -> Result<String> {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
        ensure!(
            !user.is_empty() && !user.starts_with('-') && user.chars().all(plain),
            "{user:?} is no user name"
        );
        self.install_tools()?;
        fs::create_dir_all(&self.paths.opt)?;
        private_dir(&self.paths.etc)?;
        private_dir(&self.paths.cache)?;
        let program = self.paths.opt.join("runner-helper");
        put(&program, &fs::read(&self.paths.this)?, 0o755)?;
        let mut may = format!("{user} ALL=(root) NOPASSWD: {}\n", program.display());
        // A console of before this was one program calls it by its old name. It understands that too.
        let old = self.paths.opt.join("console-helper.sh");
        if old.symlink_metadata().is_ok() {
            fs::remove_file(&old)?;
            std::os::unix::fs::symlink("runner-helper", &old)?;
            may += &format!("{user} ALL=(root) NOPASSWD: {}\n", old.display());
        }
        for (name, text) in UNITS {
            put(&self.paths.units.join(name), text.as_bytes(), 0o644)?;
        }
        for (name, text) in SETTINGS {
            let path = self.paths.etc.join(name);
            if !path.exists() {
                put(&path, text.as_bytes(), 0o600)?;
            }
        }
        self.must(
            &cmd!["visudo", "-cqf", "-"].input(may.as_str()),
            "the rule for sudo is not right",
        )?;
        put(&self.paths.sudoers, may.as_bytes(), 0o440)?;
        self.must(
            &cmd!["systemctl", "daemon-reload"],
            "systemd did not take the units",
        )?;
        let caps = Group::ALL.map(|g| format!("gh-console-cap@{}.service", g.bridge()));
        self.must(
            &cmd!["systemctl", "enable", "-q"].args(caps),
            "could not enable the caps",
        )?;
        self.must(
            &cmd![
                "systemctl",
                "enable",
                "-q",
                "--now",
                "gh-console-agents.timer"
            ],
            "could not enable the timer",
        )?;
        if self.cap_status(&[])["in_force"] != true {
            self.cap_all()?;
        }
        Ok(format!("installed {} ({})", common::VERSION, common::CODE))
    }

    /// HAProxy for sites by name, conntrack to cut connections when rules get stricter. HAProxy's own service
    /// stays off.
    fn install_tools(&self) -> Result<()> {
        if self.ok(&cmd!["which", "haproxy", "conntrack"]) {
            return Ok(());
        }
        if !self.ok(&cmd!["systemctl", "cat", "haproxy.service"]) {
            self.run(&cmd!["systemctl", "mask", "-q", "haproxy.service"]);
        }
        self.must(&cmd!["apt-get", "update", "-q"], "apt-get update failed")?;
        // needrestart would restart Incus after this, which cuts off running jobs: not now.
        let install = cmd!["apt-get", "install", "-y", "-q", "haproxy", "conntrack"]
            .env("NEEDRESTART_SUSPEND", "1")
            .env("DEBIAN_FRONTEND", "noninteractive");
        self.must(&install, "could not install HAProxy and conntrack")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fake::Pretend, host::read_text};

    #[test]
    fn it_installs_itself_and_leaves_your_settings() {
        let host = Pretend::new(&["a"]);
        fs::create_dir_all(&host.paths.units).expect("a folder");
        fs::create_dir_all(host.paths.sudoers.parent().expect("a folder")).expect("a folder");
        let before = read_text(&host.paths.etc.join("config.env"));
        host.install("me").expect("installed");
        assert_eq!(
            read_text(&host.paths.opt.join("runner-helper")),
            "the program"
        );
        assert_eq!(read_text(&host.paths.etc.join("config.env")), before);
        assert!(read_text(&host.paths.etc.join("cache.env")).contains("CACHE_POOL=runners"));
        assert!(
            read_text(&host.paths.units.join("gh-runner@.service"))
                .contains("runner-helper slot %i")
        );
        assert!(
            read_text(&host.paths.sudoers).starts_with("me ALL=(root) NOPASSWD: ")
                && !read_text(&host.paths.sudoers).contains("console-helper")
        );
        assert_eq!(
            (host.ran("restart"), host.ran("gh-runner@a")),
            (0, 0),
            "no slot is touched"
        );
        fs::write(host.paths.opt.join("console-helper.sh"), "old").expect("an old one");
        host.install("me").expect("again");
        assert_eq!(
            read_text(&host.paths.opt.join("console-helper.sh")),
            "the program"
        );
        for odd in ["", "-x", "a b", "a\nb ALL"] {
            assert!(host.install(odd).is_err());
        }
    }
}
