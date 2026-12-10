#!/bin/bash
# Runs as root inside the base VM: system packages, the `runner` user, rustup and the GitHub
# Actions runner. Idempotent. The package list is one Rust/Bevy project's; change it to yours.
set -euo pipefail
RUNNER_VERSION="${RUNNER_VERSION:-2.338.2}"
export DEBIAN_FRONTEND=noninteractive

apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  ca-certificates curl wget git git-lfs jq unzip zip xz-utils zstd rsync file util-linux \
  build-essential g++ clang mold cmake pkg-config python3 python3-venv python3-pip \
  libasound2-dev libudev-dev libwayland-dev libxkbcommon-dev libssl-dev \
  libfontconfig1-dev libfreetype-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev libvulkan1 mesa-vulkan-drivers \
  gh \
  libglvnd0 libgl1 libglx0 libegl1 libgles2 libopengl0 vulkan-tools \
  linux-modules-nvidia-620-open-generic nvidia-headless-no-dkms-620-open libnvidia-gl-620 nvidia-utils-620
# ^ the NVIDIA driver for a passed-through GPU (drop that line on hosts without one); its Vulkan
#   driver loads through the libglvnd libraries.
# Nothing should listen inside a job VM; the host reaches it through the agent, not the network.
apt-get purge -y -qq openssh-server >/dev/null 2>&1 || true

id runner >/dev/null 2>&1 || useradd -m -u 1001 -s /bin/bash runner
usermod -aG render,video runner
# Jobs have root: the VM is theirs alone and is deleted after the one job.
echo 'runner ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/90-runner
chmod 440 /etc/sudoers.d/90-runner

# The runner and every job process run inside the Incus agent's service. With the default
# (OOMPolicy=stop) one process killed for memory stops the whole runner, and the job ends with
# only "The operation was canceled".
mkdir -p /etc/systemd/system/incus-agent.service.d
cat > /etc/systemd/system/incus-agent.service.d/oom.conf <<'P'
[Service]
OOMPolicy=continue
P
systemctl daemon-reload

# Where the host puts its scripts (hook.sh, mount.sh, job-completed.sh) in each job VM.
install -d -o root -g root -m 755 /opt/ci-cache

# Swap, so a memory spike in rustc slows a job down instead of killing it.
if [ ! -f /swapfile ]; then
  fallocate -l 16G /swapfile && chmod 600 /swapfile && mkswap -q /swapfile
  echo '/swapfile none swap sw 0 0' >> /etc/fstab
  swapon /swapfile
fi

su -l runner -c '
set -euo pipefail
if [ ! -x "$HOME/.cargo/bin/rustup" ]; then
  curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal >/dev/null
fi
mkdir -p "$HOME/ci-target" "$HOME/actions-runner"
touch "$HOME/.rustup/ci-install.lock"
cd "$HOME/actions-runner"
if [ ! -x ./run.sh ] || [ "$(cat .version 2>/dev/null)" != "'"$RUNNER_VERSION"'" ]; then
  curl -fsSL -o runner.tgz "https://github.com/actions/runner/releases/download/v'"$RUNNER_VERSION"'/actions-runner-linux-x64-'"$RUNNER_VERSION"'.tar.gz"
  tar xzf runner.tgz && rm runner.tgz && echo "'"$RUNNER_VERSION"'" > .version
fi
'
# The runner is started non-interactively, so cargo has to be on PATH without a login shell.
cat > /etc/profile.d/cargo.sh <<'P'
export PATH="$HOME/.cargo/bin:$PATH"
P
/home/runner/actions-runner/bin/installdependencies.sh >/dev/null

echo "provisioned: $(su -l runner -c 'rustup --version 2>/dev/null | head -1'); runner $(cat /home/runner/actions-runner/.version); mold $(mold --version | cut -d' ' -f2); clang $(clang --version | head -1 | grep -o '[0-9.]*' | head -1)"
