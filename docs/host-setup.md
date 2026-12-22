# Setting up a runner machine

Everything here needs root. Replace `<lan-if>` with the machine's LAN interface and `<vg>` with
your volume group (`ubuntu-vg` on a stock Ubuntu server install).

## 1. Packages

```bash
apt-get install -y incus qemu-system-x86 qemu-system-modules-spice qemu-system-modules-opengl \
  qemu-block-extra qemu-utils ovmf lvm2 thin-provisioning-tools jq curl rsync zstd
usermod -aG incus-admin <your user>
```

The qemu module packages are required: without `qemu-system-modules-spice` a VM fails to start
with `-spice ... Perhaps you want to install qemu-...`.

Optional, for `<host>.local` names on the LAN:

```bash
apt-get install -y avahi-daemon libnss-mdns
# Keep avahi off the VM bridge, or it sees its own name there and renames the host <host>-2.
sed -i -E 's/^#?allow-interfaces=.*/allow-interfaces=<lan-if>/' /etc/avahi/avahi-daemon.conf
systemctl restart avahi-daemon
```

## 2. Storage

An LVM thin pool is the Incus storage pool. VM copies and cache copies are thin snapshots: near
instant, and they take no space until written to.

```bash
# Create the thin pool yourself, with 2G of metadata: the one Incus creates has about 92M,
# which fills up.
lvcreate --type thin-pool -l 100%FREE --poolmetadatasize 2G -n runners <vg>
incus storage create runners lvm source=<vg> lvm.vg.force_reuse=true lvm.thinpool_name=runners </dev/null
```

Leave the root filesystem enough room for cache archives in transit (`/var/cache/gh-runners`,
a few GB per cached job).

## 3. Network

A NAT bridge that job VMs cannot use to reach private networks, yours included:

```bash
incus network acl create runner-egress </dev/null
incus network acl rule add runner-egress egress action=reject \
  destination=10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,100.64.0.0/10 \
  description="no private or link-local networks"
incus network create incusbr0 ipv4.address=10.77.0.1/24 ipv4.nat=true ipv6.address=none \
  security.acls=runner-egress security.acls.default.egress.action=allow \
  security.acls.default.ingress.action=reject </dev/null
incus profile device add default eth0 nic name=eth0 network=incusbr0 security.port_isolation=true
incus profile device add default root disk path=/ pool=runners size=200GiB
```

`security.port_isolation` stops the VMs of two slots talking to each other.

Over non-interactive SSH, give `incus ... create` commands an empty stdin (`</dev/null`): they
read YAML from it and otherwise appear to hang.

## 4. Base image

The image every job VM is copied from: the OS, your build tools and the GitHub runner. It holds
no build cache.

```bash
incus launch images:ubuntu/resolute/cloud base --vm \
  -c security.secureboot=false -c limits.cpu=8 -c limits.memory=8GiB </dev/null
./target/x86_64-unknown-linux-musl/release/runner-helper setup-base base    # --nvidia base: with a GPU's driver
incus exec base -- truncate -s 0 /etc/machine-id
incus stop base
incus snapshot create base golden
```

The `truncate` matters on a host with more than one slot. A booted image has a machine-id, the
VM's DHCP client ID is made from it, and every copy of the snapshot would ask the bridge for the
same address. With the file empty, each job VM makes its own ID on its first boot. Empty it
again every time `base` has been started (see [operations.md](operations.md)).

`setup-base` ([helper/src/setup.rs](../helper/src/setup.rs)) installs packages, creates the `runner` user
(uid 1001, with sudo), a 16 GB swap file, rustup and the runner. Edit its package list first.
Three things in it matter to the rest of the setup:

- `/opt/ci-cache/` must exist: the host copies its program and the job hooks there for each job.
- The Incus agent's service gets `OOMPolicy=continue`. The runner and all job processes run
  inside that service; with the default, one out-of-memory kill stops the whole runner and
  GitHub shows only "The operation was canceled".
- `openssh-server` is removed. The host reaches a VM through the agent, never over the network.

To copy an existing machine's image instead of building one:

```bash
# On the machine that has it:
incus copy base/golden base-export
incus export base-export base-export.tar.zst --instance-only --compression zstd
incus delete base-export
# On the new one, after copying the file over:
incus import base-export.tar.zst base
incus snapshot create base golden
```

The import writes the whole root volume and takes a while (20 minutes for 200 GiB here).

## 5. The program and its configuration

```bash
./target/x86_64-unknown-linux-musl/release/runner-helper install <your user>
```

From another computer, where you built both programs: `runner-console deploy <user>@<machine>`.

Then edit, in `/etc/gh-runners/` (directory 0700, files 0600, all root):

| File | Contents |
|---|---|
| `token` | The GitHub token, on one line. |
| `config.env` | Where runners register, the labels, and the size of a job VM. |
| `cache.env` | Which repositories and branches get caches, and cache sharing. |
| `<slot>.env` | Optional, per slot: extra labels and a GPU. |

**The token** must be allowed to create and delete self-hosted runners at `GH_SCOPE`, and to
read Actions runs of the repositories in `CACHE_REPOS`. For an organisation that is a
fine-grained token with the organisation permission "Self-hosted runners: read and write" plus
repository permission "Actions: read", or a classic token with `admin:org` (and `repo` for
private repositories).

**`RUNNER_GROUP_ID`** is `1` for the organisation's default group. List the others with
`gh api orgs/<org>/actions/runner-groups`.

## 6. Start

```bash
systemctl enable --now gh-runner@<slot>
journalctl -fu gh-runner@<slot>
```

The slot name is the runner's name on GitHub; its VM is `job-<slot>`. Run several slots on one
machine by enabling more instances (`gh-runner@big`, `gh-runner@big-2`). `VM_MEMORY` is reserved
per VM, so the slots' total must fit in the machine; `VM_CPU` may add up to more than its
threads.

## GPU passthrough (optional)

Give the card to `vfio-pci` instead of a host driver. In `/etc/modprobe.d/gpu-passthrough.conf`,
with the card's own IDs from `lspci -nn` (the GPU and its HDMI audio function):

```
options vfio-pci ids=10de:2786,10de:22bc
softdep nouveau pre: vfio-pci
softdep snd_hda_intel pre: vfio-pci
blacklist nouveau
```

Run `update-initramfs -u`, reboot, and put the card's PCI address in the slot's file:

```
# /etc/gh-runners/<slot>.env
EXTRA_LABELS=gpu
GPU_PCI=0000:01:00.0
```

No kernel command-line change was needed on the machines here (the IOMMU was on by default).
Two consequences: only one VM can hold a card, so only one slot per card; and a VM with a
passed-through device has all of its memory reserved from the moment it starts, so the host
shows `VM_MEMORY` as used even while the VM idles.
