//! `runner-console deploy user@machine`: puts this version's helper on a runner host. It asks for your sudo
//! password there if it needs one.

use std::{path::PathBuf, process::Command};

use anyhow::{Context, Result, bail, ensure};

use crate::hosts::word;

/// The helper built along with this console. It is linked statically, as it also runs inside the VMs.
fn built() -> Result<PathBuf> {
    let here = std::env::current_exe()?;
    let dir = here.parent().context("this program is in a folder")?;
    let places = [
        dir.join("../x86_64-unknown-linux-musl/release/runner-helper"),
        dir.join("runner-helper"),
    ];
    places.into_iter().find(|p| p.exists()).context("build the helper first: cargo build --release -p runner-helper --target x86_64-unknown-linux-musl")
}

pub fn deploy(to: &str, helper: Option<PathBuf>) -> Result<()> {
    let (user, host) = to.split_once('@').context("write it as user@machine")?;
    word(user)?;
    word(host)?;
    let helper = helper.map_or_else(built, Ok)?;
    let says = Command::new(&helper)
        .arg("version")
        .output()
        .with_context(|| format!("starting {}", helper.display()))?;
    let (says, ours) = (
        String::from_utf8_lossy(&says.stdout).trim().to_owned(),
        format!("{} ({})", common::VERSION, common::CODE),
    );
    ensure!(
        says == ours,
        "{} is {says}, and this console is {ours}: build both",
        helper.display()
    );
    let run = |command: &mut Command| {
        let status = command.status().context("starting ssh")?;
        if status.success() {
            Ok(())
        } else {
            bail!("{to}: that did not work")
        }
    };
    let there = format!("/tmp/runner-helper-{}", std::process::id());
    run(Command::new("scp")
        .arg("-q")
        .arg(&helper)
        .arg(format!("{to}:{there}")))?;
    run(Command::new("ssh").args([
        "-t",
        to,
        &format!("sudo {there} install {user}; done=$?; rm -f {there}; exit $done"),
    ]))
}
