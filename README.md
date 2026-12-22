# incus-actions-runners

Self-hosted GitHub Actions runners for a home lab: every job runs in its own throwaway
[Incus](https://linuxcontainers.org/incus/) virtual machine, with a build cache that survives
from job to job and is shared between runner machines.

It is one Rust workspace that builds two programs: `runner-helper`, which runs on each runner machine
(one systemd unit per runner) and inside its VMs, and `runner-console`, an optional web page on your own
computer to watch and steer them, which also gives AI sessions VMs of their own over MCP. There is no
controller and no Kubernetes.

[![Timelapse of three runner machines working through a night of jobs](timelapse/timelapse.gif)](timelapse/timelapse.mp4)

Three runner machines over one night, about eight hours at a frame a minute
([full-resolution video](timelapse/timelapse.mp4), 15 seconds). The web console on screen is not
part of this repository.

## How a job runs

1. A systemd service per runner "slot" asks GitHub for a one-job (just-in-time) runner and
   starts it inside a fresh VM copied from a base image. The copy is a thin snapshot and takes
   about a second.
2. When the runner takes a job, the host asks GitHub which job it is, copies that job's cache
   volume (again a thin snapshot) and attaches it to the VM. A hook holds the job's first step
   until the cache is mounted, typically 7 seconds.
3. The job runs as user `runner`, with root through `sudo`. The VM cannot reach your LAN.
4. When the job ends the VM is deleted. If the job succeeded on trusted code (the merge queue,
   or a push to a branch you name), its cache volume becomes the new cache for that job;
   otherwise it is deleted too. A pull request's job reads a cache and never writes one.
5. With several machines, each updated cache is also sent to a storage box as one archive, and
   a machine whose own copy is missing or old starts from that.

## What you need

- One or more Linux machines with hardware virtualisation and a spare LVM volume group (or free
  space in one). Tested on Ubuntu 26.04 with Incus 6.0.5.
- A GitHub token that may manage self-hosted runners for your organisation or repository.
- Optional: an NVIDIA GPU to pass through to one slot per machine.
- Optional: any box that can run an rsync daemon (a NAS), to share caches between machines.

## Quick start

On a new runner machine, as root:

```bash
git clone https://github.com/netrondev/incus-actions-runners && cd incus-actions-runners
# 1. Packages, storage pool, network and base image: docs/host-setup.md
# 2. The program, its units and example configuration. Build it here, or on another computer:
rustup target add x86_64-unknown-linux-musl
cargo build --release -p runner-helper --target x86_64-unknown-linux-musl
./target/x86_64-unknown-linux-musl/release/runner-helper install <your user>
# 3. Settings and the token:
editor /etc/gh-runners/config.env /etc/gh-runners/cache.env
install -m 600 /dev/stdin /etc/gh-runners/token      # paste the token, then Ctrl-D
# 4. One service per slot; the slot name is the runner's name on GitHub.
systemctl enable --now gh-runner@myhost
journalctl -fu gh-runner@myhost                      # expect "[myhost] listening for a job"
```

Then point a workflow at it: [examples/ci.yml](examples/ci.yml).

## What is where

| Path | What it is |
|---|---|
| [helper/](helper/) | `runner-helper`, everything that happens on a runner machine. |
| [helper/src/supervisor.rs](helper/src/supervisor.rs) | The slot loop: runner registration, VM, cache attach, cache update, sharing. |
| [helper/src/inside.rs](helper/src/inside.rs) | What happens inside a VM: the job hooks, mounting the cache, reporting out-of-memory kills, SSH. The host copies its own program into each VM for this. |
| [helper/src/setup.rs](helper/src/setup.rs) | What is installed in the base image and the other VMs. |
| [helper/src/install.rs](helper/src/install.rs) | Puts everything in place on a host. |
| [helper/host/](helper/host/) | The systemd units, and `config.env`, `cache.env` and per-slot settings, commented. |
| [common/](common/) | What both programs share: one version for the whole repository, and a fingerprint of the helper's code. |
| [nas/](nas/) | The rsync daemon container that serves shared caches and images. |
| [console/](console/) | Optional: a local web page to watch and pause the runners, lend a GPU to Ollama or ComfyUI, cap the VMs' internet, set what they may reach, and run untrusted code in a sandbox VM; and VMs for AI sessions over MCP. |
| [docs/host-setup.md](docs/host-setup.md) | Setting up a machine from nothing. |
| [docs/caches.md](docs/caches.md) | How the caches work, who may write them, and how they are shared. |
| [docs/nas.md](docs/nas.md) | The storage box. |
| [docs/operations.md](docs/operations.md) | Pausing, changing the base image, adding slots, and the problems we hit. |

## What to know before relying on it

- **Jobs are trusted with a VM, not with your network.** A job has root in its VM and the VM is
  destroyed afterwards. Egress to private address ranges is rejected at the bridge. Read
  [docs/caches.md](docs/caches.md) for what a malicious pull request can and cannot do.
- **The cache layout is built around Rust** (`~/.cargo`, `~/.rustup`, and the checkout with its
  `target/`). `mounted` in [helper/src/inside.rs](helper/src/inside.rs) is where to change that.
- **The package list in [setup.rs](helper/src/setup.rs) is one project's.** Replace it with what your builds
  need.
- It runs three machines here; it has not been tried anywhere else.

## Licence

MIT or Apache-2.0, at your choice ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)).
