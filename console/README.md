# Runner console

One local web page for the runner hosts: what each machine and slot is doing, pausing a slot with
one click, the merge queue, workflow runs and pull requests, and switching a host's GPU between
CI jobs and something else (Ollama, ComfyUI, any Docker image).

```bash
mkdir -p ~/.config/runner-console
cp config.example.toml ~/.config/runner-console/config.toml   # then fill in your machines
cargo run --release                                           # open http://127.0.0.1:7070
./host/install.sh you@alpha.local                             # once per runner host, to control it
```

It needs `ssh` access to the machines with a key, and the GitHub CLI (`gh`) logged in. Without the
helper installed it only watches, and that needs passwordless sudo on the runner hosts; the helper's
installer sets up sudo for that one script instead.

A machine's panel also lists every other Incus VM and container on it, such as ones you made by hand:
its size, how long it has been up and what it uses. These are only to look at. Stopped ones, such as
the base images, share one line.

**Customize** moves, resizes, renames and hides panels, and sets the theme, spacing, columns and
notes. The default theme, Mono, is grey with color for state: green for
fine, blue for paused, amber for under way or filling up, red for wrong. Original and Modern are more colorful. The layout is saved in `settings.json` beside the config file. Every action and error is logged to `console.log` there.

## Pausing

Pausing writes the supervisor's `drain-<slot>` file. A slot that is already listening would still
take one more job, so the helper first deletes its runner on GitHub, which GitHub refuses when the
runner has a job. Only after that succeeds does it remove the idle VM. A running job is never cut off.

A pause is kept until you resume the slot: nothing the console or the helper does by itself resumes it.
`console-helper.sh restart <slot>` loads a new supervisor between jobs and leaves the slot paused or
taking jobs, as it was. The same goes for the GPU: `Back to runner` resumes the slot only if the switch
paused it.

## GPUs

`Use for AI` pauses the slot that has `GPU_PCI`, waits for its job to end, and starts `gpu-vm`: a
lasting VM copied from the slot's base image (which has the NVIDIA driver), with the slot's CPU and
memory. The workload is one Docker container in it. Models are kept on the `gpu-data` volume, so
switching back to something used before downloads nothing. `Back to runner` stops the VM and resumes
the slot, unless you had paused the slot yourself.

The switch runs on the host as the unit `gh-console-gpu`; closing the console does not stop it.

Where the hosts share build caches through a NAS ([docs/nas.md](../docs/nas.md)), big model files go
there too, once the workload is up, and the next machine that wants one copies it over the LAN. The
host does the copying, so the VM still can't reach the NAS, and checks every file against its
publisher's checksum both ways. This covers Ollama models and files from Hugging Face.

The workload's Docker image goes there too, as `images/<registry>/<repository>/sha256-<digest>.tar.zst`,
under the digest the registry gives for its tag at the time. A machine that wants the image takes it from
the NAS before it would download it, and keeps it only if `docker load` makes the publisher's image: its ID
must be that digest, the linux/amd64 manifest's digest in it, or that manifest's config. A VM that already
has the publisher's image downloads nothing. When the registry doesn't answer, `docker pull` decides, as
before. A tag such as `latest` that moves leaves its older images on the NAS; delete them there by hand.

Each VM may use 5 MB/s of the internet line each way. **Change**, on a machine's panel, sets another
cap or none. It is set on the host's side of the VMs' bridges and again after a reboot; traffic with
private addresses and the build caches' way to the NAS are not slowed.

The workload's port is open to the LAN **without a password**. The VM itself can't open connections
to the LAN, like the job VMs. Workloads are defined in the config file.

## What VMs can reach

The "Network access" panel shows, for each machine, what its runner jobs, its GPU VM and its sandbox
can reach, and changes it at once:

- **The internet**: all of it, and nothing on your own network but the addresses you list.
- **Only what I list**: addresses with ports (`192.168.1.20:8080`, `10.1.0.0/16:53/udp`) and sites by
  name (`github.com`, `*.github.com`). An empty list is no network at all. Sites the VM asked for and
  didn't get are shown, with a button to allow them.

Incus enforces it as the bridge's ACL, outside the VM. Sites go through HAProxy on the host
(`gh-console-proxy`), which reads the name a connection asks for, looks it up itself and passes the
connection on without decrypting it; every DNS name leads there, so no query leaves the host. Sites
work on ports 80 and 443. A site allowed here is allowed whole: code can send data to it too.

## Sandbox

A VM for code you don't trust, one a machine: a plain Ubuntu with common tools, without your build
caches, on a bridge of its own (`sandbr0`) that reaches nothing until you allow something. "Use" shows the
commands for a terminal in it and for copying a folder in. "Wipe" puts it back to new in seconds. It
only starts if its rules are in force and the memory your runners need is left to them.

## What it changes on a runner host

`host/install.sh` does this once, and again for an update. It changes no runner slot, and what VMs
may reach stays as it was:

| What | Where |
|---|---|
| Packages `haproxy` and `conntrack`; HAProxy's own `haproxy.service` is masked | |
| The helper and its rule engine | `/opt/gh-runners/console-helper.sh`, `console-net.py` |
| Your user may run the helper, and only it, as root without a password | `/etc/sudoers.d/60-runner-console` |
| Internet cap of 5 MB/s per VM, set again after a reboot | `gh-console-cap@.service`, enabled for `incusbr0`, `gpubr0`, `sandbr0` |
| The proxy for sites by name, off until a rule needs it | `gh-console-proxy.service` |

The page's buttons make the rest, when you first use them:

| Button | Makes |
|---|---|
| Pause | `/etc/gh-runners/drain-<slot>` |
| Use for AI | Bridge `gpubr0` (10.78.0.0/24), VM `gpu-vm` copied from the slot's base image, with Docker and NVIDIA's container toolkit installed in it, and volume `gpu-data` (300 GiB, thin) |
| Make one (sandbox) | Bridge `sandbr0` (10.79.0.0/24), VM `sandbox` (60 GiB, thin) from `images:ubuntu/resolute/cloud`, its snapshot `clean` |
| Change (network access) | Incus ACLs `console-<group>-a` and `-b`, `/etc/gh-console/proxy.cfg`, addresses 198.18.0.1 to .3 on `lo`. `runner-egress` is never edited |
| Saving a model or image | `models/` and `images/` on the NAS share, through the rsync daemon that is already there |

What you chose is kept in `/var/lib/gh-console`. Long work runs as the units `gh-console-gpu`,
`gh-console-store` and `gh-console-box`; `journalctl -u` shows how it went.

Docker in `gpu-vm` uses the `cgroupfs` driver. With the default, any `systemctl daemon-reload` in the VM
takes the GPU away from running containers, and Ollama silently goes on with the CPU.

To see whether a host runs what is in this repository:

```bash
for f in console-helper.sh console-net.py; do ssh you@alpha.local cat /opt/gh-runners/$f | cmp - host/$f && echo "$f is the same"; done
for f in gh-console-cap@.service gh-console-proxy.service; do ssh you@alpha.local cat /etc/systemd/system/$f | cmp - host/$f && echo "$f is the same"; done
```

## Safety

The page listens on localhost only, checks the `Host` header, and needs a custom header for every
change, so other web pages can't use it. There is no login: don't set `listen` to a LAN address
unless everyone there may control the runners.

## The page

`web/` is React with [EVA-UI](https://www.ff.bio/ui/evangelion) (MIT), whose source is copied into
`web/src/evangelion`, and [Lucide](https://lucide.dev) icons (ISC). The built page in `web/dist` is checked in and embedded in the binary, so
Node.js is only needed to change it: `cd web && npm ci --ignore-scripts && npm run build`, then
build the binary again. `npm run dev` serves it with live reload against a running console.

## Tests

`cargo test`, and `tests/helper.sh` runs the host helper against a pretend host.

## Licence

As the rest of the repository. What others made is listed in [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES).
