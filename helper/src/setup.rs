//! What is installed in VMs when they are first made: the runners' base image, the GPU VM and the sandbox.
//! Run inside them, as root.

use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::{Context, Result, ensure};

use crate::{
    cmd,
    host::read_text,
    sys::{Cmd, Host},
};

/// The GitHub Actions runner that goes in a new base image, unless RUNNER_VERSION says otherwise.
const RUNNER: &str = "2.338.2";

/// One Rust/Bevy project's packages; change the list to yours.
const BASE: &str = "ca-certificates curl wget git git-lfs jq unzip zip xz-utils zstd rsync file util-linux \
    build-essential g++ clang mold cmake pkg-config python3 python3-venv python3-pip \
    libasound2-dev libudev-dev libwayland-dev libxkbcommon-dev libssl-dev \
    libfontconfig1-dev libfreetype-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev libvulkan1 mesa-vulkan-drivers \
    gh libglvnd0 libgl1 libglx0 libegl1 libgles2 libopengl0 vulkan-tools";
/// For a passed-through GPU; its Vulkan driver loads through the libglvnd libraries.
const NVIDIA: &str = "linux-modules-nvidia-620-open-generic nvidia-headless-no-dkms-620-open libnvidia-gl-620 nvidia-utils-620";
const SANDBOX: &str = "build-essential ca-certificates curl docker.io git jq netcat-openbsd nodejs npm python3-pip \
    python3-venv ripgrep tmux unzip wget";

impl Host {
    fn step(&self, cmd: Cmd) -> Result<()> {
        let what = cmd
            .argv
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        self.must(
            &cmd.env("DEBIAN_FRONTEND", "noninteractive")
                .env("NEEDRESTART_SUSPEND", "1")
                .limit(3600),
            &format!("{what} failed"),
        )
    }
    fn apt(&self, packages: &str) -> Result<()> {
        self.step(cmd!["apt-get", "update", "-q"])?;
        self.step(
            cmd!["apt-get", "install", "-y", "-q", "--no-install-recommends"]
                .args(packages.split_whitespace()),
        )
    }
    /// Waits for the network: names have to be found.
    fn online(&self, name: &str) {
        for _ in 0..60 {
            if self.ok(&cmd!["getent", "hosts", name]) {
                break;
            }
            self.sleep(2);
        }
    }
    fn user(&self, name: &str, uid: Option<u32>) -> Result<()> {
        if !self.ok(&cmd!["id", name]) {
            let uid = uid
                .map(|uid| vec!["-u".to_owned(), uid.to_string()])
                .unwrap_or_default();
            self.step(
                cmd!["useradd", "-m", "-s", "/bin/bash"]
                    .args(uid)
                    .args([name]),
            )?;
        }
        // Root in a VM that is theirs alone.
        put(
            &format!("/etc/sudoers.d/90-{name}"),
            &format!("{name} ALL=(ALL) NOPASSWD:ALL\n"),
            0o440,
        )
    }

    pub fn setup_sandbox(&self) -> Result<()> {
        self.run(&cmd!["cloud-init", "status", "--wait"]);
        self.online("archive.ubuntu.com");
        self.run(&cmd![
            "systemctl",
            "disable",
            "-q",
            "--now",
            "apt-daily.timer",
            "apt-daily-upgrade.timer",
            "unattended-upgrades"
        ]);
        self.user("ubuntu", None)?;
        self.apt(SANDBOX)?;
        self.step(cmd!["usermod", "-aG", "docker", "ubuntu"])?;
        self.step(cmd!["apt-get", "clean"])
    }

    pub fn setup_gpu(&self) -> Result<()> {
        self.online("nvidia.github.io");
        let disk = "/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_incus_data";
        if !self.ok(&cmd!["blkid", disk]) {
            self.step(cmd!["mkfs.ext4", "-q", "-L", "gpu-data", "-m", "0", disk])?;
        }
        fs::create_dir_all("/data")?;
        let fstab = read_text(Path::new("/etc/fstab"));
        if !fstab.contains(" /data ") {
            fs::write(
                "/etc/fstab",
                fstab + "LABEL=gpu-data /data ext4 noatime,discard 0 2\n",
            )?;
        }
        self.step(cmd!["systemctl", "daemon-reload"])?;
        if !self.ok(&cmd!["mountpoint", "-q", "/data"]) {
            self.step(cmd!["mount", "/data"])?;
        }
        let key = "/usr/share/keyrings/nvidia-container-toolkit.gpg";
        let fetch = cmd![
            "curl",
            "-fsSL",
            "https://nvidia.github.io/libnvidia-container/gpgkey"
        ];
        self.step(cmd!["gpg", "--batch", "--yes", "--dearmor", "-o", key].fed_by(fetch))?;
        let list = format!(
            "deb [signed-by={key}] https://nvidia.github.io/libnvidia-container/stable/deb/amd64 /\n"
        );
        put(
            "/etc/apt/sources.list.d/nvidia-container-toolkit.list",
            &list,
            0o644,
        )?;
        self.step(cmd!["apt-get", "update", "-q"])?;
        self.step(cmd![
            "apt-get",
            "install",
            "-y",
            "-q",
            "docker.io",
            "nvidia-container-toolkit"
        ])?;
        self.step(cmd![
            "nvidia-ctk",
            "runtime",
            "configure",
            "--runtime=docker"
        ])?;
        self.step(cmd!["systemctl", "enable", "docker"])?;
        self.step(cmd!["systemctl", "restart", "docker"])?;
        put("/opt/gpu-vm.ready", "", 0o644)
    }

    /// With systemd in charge of the containers' cgroups, any `systemctl daemon-reload` in the VM (its
    /// automatic updates do one) takes the GPU away from a running container, and Ollama goes on on the CPU.
    pub fn setup_gpu_cgroups(&self) -> Result<()> {
        let file = Path::new("/etc/docker/daemon.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&read_text(file)).context("/etc/docker/daemon.json")?;
        let wanted = serde_json::json!(["native.cgroupdriver=cgroupfs"]);
        if config["exec-opts"] != wanted {
            config["exec-opts"] = wanted;
            put(
                "/etc/docker/daemon.json",
                &serde_json::to_string_pretty(&config)?,
                0o644,
            )?;
            self.step(cmd!["systemctl", "restart", "docker"])?;
        }
        Ok(())
    }

    /// The VM every job's is copied from: system packages, the `runner` user, rustup and the GitHub Actions
    /// runner. Can be run again.
    pub fn setup_base(&self, nvidia: bool, version: Option<String>) -> Result<()> {
        let version = version.unwrap_or_else(|| RUNNER.into());
        ensure!(
            version.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
            "{version:?} is not a version"
        );
        self.apt(BASE)?;
        if nvidia {
            self.apt(NVIDIA)?;
        }
        // Nothing should listen inside a job VM; the host reaches it through the agent, not the network.
        self.run(&cmd!["apt-get", "purge", "-y", "-q", "openssh-server"]);
        self.user("runner", Some(1001))?;
        self.step(cmd!["usermod", "-aG", "render,video", "runner"])?;
        // The runner and every job process run inside the Incus agent's service. With the default
        // (OOMPolicy=stop) one process killed for memory stops the whole runner, and the job ends with only
        // "The operation was canceled".
        fs::create_dir_all("/etc/systemd/system/incus-agent.service.d")?;
        put(
            "/etc/systemd/system/incus-agent.service.d/oom.conf",
            "[Service]\nOOMPolicy=continue\n",
            0o644,
        )?;
        self.step(cmd!["systemctl", "daemon-reload"])?;
        // Swap, so a memory spike in rustc slows a job down instead of killing it.
        if !Path::new("/swapfile").exists() {
            self.step(cmd!["fallocate", "-l", "16G", "/swapfile"])?;
            fs::set_permissions("/swapfile", fs::Permissions::from_mode(0o600))?;
            self.step(cmd!["mkswap", "-q", "/swapfile"])?;
            fs::write(
                "/etc/fstab",
                read_text(Path::new("/etc/fstab")) + "/swapfile none swap sw 0 0\n",
            )?;
            self.step(cmd!["swapon", "/swapfile"])?;
        }
        let runner = |argv: &[&str]| {
            cmd!["runuser", "-u", "runner", "--", "env", "HOME=/home/runner"]
                .args(argv.iter().copied())
        };
        let home = Path::new("/home/runner");
        if !home.join(".cargo/bin/rustup").exists() {
            let installer = cmd![
                "curl",
                "--proto",
                "=https",
                "--tlsv1.2",
                "-sSf",
                "https://sh.rustup.rs"
            ];
            self.step(
                runner(&[
                    "sh",
                    "-s",
                    "--",
                    "-y",
                    "--default-toolchain",
                    "none",
                    "--profile",
                    "minimal",
                ])
                .fed_by(installer),
            )?;
        }
        self.step(runner(&[
            "mkdir",
            "-p",
            "/home/runner/ci-target",
            "/home/runner/actions-runner",
        ]))?;
        self.step(runner(&["touch", "/home/runner/.rustup/ci-install.lock"]))?;
        let here = home.join("actions-runner");
        if !here.join("run.sh").exists() || read_text(&here.join(".version")).trim() != version {
            let url = format!(
                "https://github.com/actions/runner/releases/download/v{version}/actions-runner-linux-x64-{version}.tar.gz"
            );
            self.step(
                runner(&["tar", "-C", "/home/runner/actions-runner", "-xzf", "-"])
                    .fed_by(cmd!["curl", "-fsSL", url]),
            )?;
            fs::write(here.join(".version"), format!("{version}\n"))?;
        }
        // The runner is started non-interactively, so cargo has to be on PATH without a login shell.
        put(
            "/etc/profile.d/cargo.sh",
            "export PATH=\"$HOME/.cargo/bin:$PATH\"\n",
            0o644,
        )?;
        self.step(cmd![
            "/home/runner/actions-runner/bin/installdependencies.sh"
        ])
    }
}

fn put(path: &str, content: &str, mode: u32) -> Result<()> {
    fs::write(path, content).with_context(|| format!("writing {path}"))?;
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))?)
}
