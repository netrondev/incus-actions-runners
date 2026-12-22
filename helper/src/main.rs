//! The program on each runner host, run as root: by systemd for the runner slots and for long work, and over
//! SSH, through sudo, by the console. The console reaches a machine in no other way. A copy of it also does
//! what has to happen inside the VMs.

mod agents;
#[cfg(test)]
mod fake;
mod github;
mod gpu;
mod host;
mod inside;
mod install;
mod nas;
mod net;
mod others;
mod publisher;
mod rules;
mod sandbox;
mod setup;
mod slots;
mod status;
mod store;
mod supervisor;
mod sys;

use std::{env, process::ExitCode, sync::Arc};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    host::our_input,
    inside::Inside,
    net::How,
    rules::Group,
    supervisor::Supervisor,
    sys::{Cmd, Host, Output},
};

const USAGE: &str = "usage: runner-helper <command>
  status | version | install <user>
  pause <slot> | resume <slot> | restart <slot> | logs <slot>|gpu|sandbox
  cap <MB/s> | cap-apply [bridge] | net <jobs|gpu|sandbox> | net-apply
  gpu-run | gpu-release | store
  sandbox-create | sandbox-start | sandbox-stop | sandbox-wipe | sandbox-delete | sandbox-shell | sandbox-put
  agent-create | agent-start|stop|delete|save|run <name> [owner]
  other-stop|delete <name>          a VM or container the console did not make
  setup-base [--nvidia] <vm>        installs the runners' base image in a VM
by systemd:
  slot <slot> | slot-clean <slot> | agent-idle | *-apply";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match command(Host::real(), &args) {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn command(host: Host, args: &[&str]) -> Result<String> {
    let silent = |done: Result<()>| done.map(|()| String::new());
    Ok(match *args {
        ["status"] => host.status().to_string(),
        ["version"] => format!("{} ({})", common::VERSION, common::CODE),
        ["install", user] => host.install(user)?,

        ["slot", slot] => Supervisor::new(Arc::new(host), slot)?.run(),
        ["slot-clean", slot] => {
            Supervisor::new(Arc::new(host), slot)?.clean();
            String::new()
        }
        ["pause" | "resume" | "restart" | "restart-apply", slot] => {
            host.need_slot(slot)?;
            match args[0] {
                "pause" => {
                    host.forget_plans(slot);
                    host.pause(slot)?
                }
                "resume" => {
                    let done = host.resume(slot)?;
                    host.forget_plans(slot);
                    done
                }
                "restart" => host.restart(slot)?,
                _ => host.restart_apply(slot)?,
            }
        }
        ["logs", what] => {
            let unit = match what {
                "gpu" => gpu::UNIT.to_owned(),
                "sandbox" => sandbox::UNIT.to_owned(),
                slot => {
                    host.need_slot(slot)?;
                    format!("gh-runner@{slot}")
                }
            };
            passed_on(
                &host,
                cmd![
                    "journalctl",
                    "-u",
                    unit,
                    "-n",
                    "200",
                    "-o",
                    "short-iso",
                    "--no-pager"
                ],
            )?
        }

        ["cap", cap] => host.cap_set(cap)?,
        ["cap-apply"] => silent(host.cap_all())?,
        ["cap-apply", bridge] => silent(host.cap_apply(bridge))?,
        ["net", group] => host.access_set(
            Group::named(group)?,
            &String::from_utf8_lossy(&our_input(65536)?),
        )?,
        ["net-apply"] => {
            let bad: Vec<_> = Group::ALL
                .into_iter()
                .filter_map(|g| host.access_apply(g, How::Reload).err())
                .collect();
            silent(bad.into_iter().next().map_or(Ok(()), Err))?
        }

        ["gpu-run"] => host.gpu_run(&our_input(65536)?)?,
        ["gpu-apply"] => silent(host.gpu_apply())?,
        ["gpu-release"] => host.gpu_release()?,
        ["store"] => host.store()?,
        ["store-apply"] => silent(host.store_apply())?,

        ["sandbox-create"] => host.sandbox_create(&our_input(4096)?)?,
        ["sandbox-apply"] => silent(host.sandbox_apply())?,
        ["sandbox-delete"] => host.sandbox_delete()?,
        ["sandbox-start" | "sandbox-stop" | "sandbox-wipe" | "sandbox-shell" | "sandbox-put"] => {
            host.need_sandbox()?;
            match args[0] {
                "sandbox-start" => host.sandbox_start()?,
                "sandbox-stop" => host.sandbox_stop()?,
                "sandbox-wipe" => host.sandbox_wipe()?,
                "sandbox-put" => {
                    passed_on(&host, host.sandbox_enter(true))?;
                    "copied to the home folder".into()
                }
                _ => passed_on(&host, host.sandbox_enter(false))?,
            }
        }

        ["agent-create"] => host.agent_create(&our_input(8192)?)?,
        ["agent-apply", name] => silent(host.agent_apply(name))?,
        ["agent-save-apply", name] => silent(host.agent_save_apply(name))?,
        ["agent-idle"] => silent(host.agent_idle())?,
        [
            "agent-start" | "agent-stop" | "agent-delete" | "agent-save" | "agent-run",
            name,
            ref owner @ ..,
        ] => {
            let owner = match *owner {
                [] => None,
                [owner] => Some(owner),
                _ => bail!(USAGE),
            };
            match args[0] {
                "agent-start" => host.agent_start(name, owner)?,
                "agent-stop" => host.agent_stop(name, owner)?,
                "agent-delete" => host.agent_delete(name, owner)?,
                "agent-save" => host.agent_save(name, owner)?,
                _ => host.agent_run(name, owner, &our_input(1_048_576)?)?,
            }
        }

        ["other-stop", name] => host.other_stop(name)?,
        ["other-delete", name] => host.other_delete(name)?,

        ["setup-base", ref rest @ ..] => {
            let (nvidia, vm) = match *rest {
                ["--nvidia", vm] => (true, vm),
                [vm] => (false, vm),
                _ => bail!(USAGE),
            };
            host.push_self(vm)?;
            let version = env::var("RUNNER_VERSION").unwrap_or_default();
            let setup = host.in_vm(
                vm,
                [
                    inside::PROGRAM,
                    "in-vm",
                    "setup-base",
                    if nvidia { "nvidia" } else { "plain" },
                    &version,
                ],
            );
            passed_on(&host, setup.limit(7200))?;
            format!("{vm} is ready: stop it and take a snapshot of it")
        }
        ["in-vm", ref rest @ ..] => in_vm(&host, rest)?,
        _ => bail!(USAGE),
    })
}

/// A command whose output is this one's.
fn passed_on(host: &Host, mut cmd: Cmd) -> Result<String> {
    cmd.stdout = Output::Ours;
    let done = host.run(&cmd);
    if done.ok() {
        Ok(String::new())
    } else {
        Err(anyhow!("{}", done.complaint()))
    }
}

fn in_vm(host: &Host, args: &[&str]) -> Result<String> {
    let inside = Inside::real(host);
    let done = match *args {
        ["job-started"] => return inside.job_started(|name| env::var(name).ok()),
        ["job-completed"] => return Ok(inside.job_completed().trim_end().to_owned()),
        ["none" | "ready", message] => inside.release(message),
        ["mount", "--unpack", "--hold", repo, runner, message] => {
            inside.mount(repo, runner, message, true, true)
        }
        ["mount", repo, runner, message] => inside.mount(repo, runner, message, false, false),
        ["pack", ref without @ ..] => {
            inside.pack(&without.iter().map(|d| (*d).to_owned()).collect::<Vec<_>>())
        }
        ["login", name, key, new @ ("new" | "returns")] => {
            return inside
                .login(name, key, new == "new")
                .map(|said| said.to_string());
        }
        ["setup-sandbox"] => host.setup_sandbox(),
        ["setup-gpu"] => host.setup_gpu(),
        ["setup-gpu-cgroups"] => host.setup_gpu_cgroups(),
        ["setup-base", nvidia, version] => host.setup_base(
            nvidia == "nvidia",
            Some(version.to_owned()).filter(|v| !v.is_empty()),
        ),
        _ => bail!("no such part: {args:?}"),
    };
    done.map(|()| String::new()).context("in the VM")
}
