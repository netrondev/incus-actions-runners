# Running it

## Day to day

| To do this | Do this |
|---|---|
| See what a slot is doing | `journalctl -fu gh-runner@<slot>` (lines starting `[<slot>]` are the supervisor's) |
| Pause every slot after its current job | `touch /etc/gh-runners/drain` |
| Pause one slot | `touch /etc/gh-runners/drain-<slot>` |
| Resume | remove the file |
| Stop a slot now, job or not | `systemctl stop gh-runner@<slot>` |
| List the caches | `incus storage volume list runners` |
| See where a cache came from | `incus storage volume get runners cache-<key> user.sha` (also `user.run`, `user.runner`, `user.event`, `user.run_created`) |
| Go back one version of a cache | delete `cache-<key>`, rename `cache-<key>-prev` to it |
| Throw a cache away | `incus storage volume delete runners cache-<key>` (the next job starts from the seed or blank) |

A slot that is already listening has registered its runner: a drain file takes effect after its
next job. To pause it at once, create the file and `systemctl restart gh-runner@<slot>`.

## Changing the base image

```bash
touch /etc/gh-runners/drain && systemctl restart 'gh-runner@*'
incus start base && incus exec base -- bash      # make the change
incus exec base -- truncate -s 0 /etc/machine-id # each job VM makes its own (see below)
incus stop base
incus snapshot delete base golden && incus snapshot create base golden
rm /etc/gh-runners/drain
```

What runs inside a job VM besides the job (hooks, cache mount) is not part of the image: the host copies
its own program into every one, so changing it needs only an update of the helper and a restart of the slots.

### Giving the new image to another host

Export and import as in [host-setup.md](host-setup.md), step 4, but under a new name (`base2`), so the
image in use stays as the way back. This can be done while a job runs; the import took 40 minutes
beside one here. Then:

```bash
incus snapshot create base2 golden
touch /etc/gh-runners/drain                                         # and wait for the job to end
sed -i 's|^GOLDEN=.*|GOLDEN=base2/golden|' /etc/gh-runners/config.env
systemctl restart 'gh-runner@*' && rm /etc/gh-runners/drain           # the supervisor reads it at its start
```

## Updating

```bash
cargo build --release -p runner-helper --target x86_64-unknown-linux-musl && cargo build --release -p runner-console
./target/release/runner-console deploy <user>@<machine>
ssh <user>@<machine> sudo /opt/gh-runners/runner-helper restart <slot>       # each slot
```

A deploy touches no slot: a running one keeps the program it was started with, and the console says
which do. `restart` waits for the slot's job to end, restarts it, and leaves it paused if it was paused:
don't follow a restart with a resume by hand, or a slot someone paused starts taking jobs again.
(`systemctl restart` during a job kills the job's VM.)

### From the bash version

The repository was bash until 0.3. The settings in `/etc/gh-runners`, the caches and the base image stay
as they are. After the deploy, remove a drop-in of your own that sets another `ExecStart`
(`systemctl cat gh-runner@<slot>` shows them), restart the slots as above, and delete `/opt/gh-runners/*.sh`,
`console-net.py` and `vm/` but not `console-helper.sh`, which is now another name of the program, for
consoles that are still the old version.

## Installing packages on a host

Ubuntu's `needrestart` restarts services after a package is installed, Incus among them. That cuts
off every running job, and can take five minutes. Hold it back:

```bash
NEEDRESTART_SUSPEND=1 apt-get install -y <package>
```

Automatic updates (`unattended-upgrades`) do the same, at a time of their own: they install in batches,
and `needrestart` restarts Incus after each one. One morning that was four restarts in seven minutes, two
jobs lost, and a GPU switch that failed halfway. Our hosts have automatic installs turned off (the package
lists are still refreshed, which installs nothing):

```bash
sed -i 's/^APT::Periodic::Unattended-Upgrade "1";/APT::Periodic::Unattended-Upgrade "0";/' /etc/apt/apt.conf.d/20auto-upgrades
apt-config dump APT::Periodic::Unattended-Upgrade    # should say "0"
```

Then update a host yourself now and then, with its slots paused and their jobs finished:

```bash
apt-get update && apt-get upgrade -y    # needrestart may restart Incus here, which is fine now
```

To keep automatic updates instead, keep `needrestart` away from Incus (not tried on our machines):

```bash
echo '$nrconf{override_rc}{qr(^incus)} = 0;' > /etc/needrestart/conf.d/incus.conf
```

and restart Incus yourself after its updates, with the slots paused.

## What we ran into

**A job's steps all say "The operation was canceled".** A process in the VM was killed for
memory, and systemd then stopped the whole Incus agent service, runner included. Fixed in the
base image with `OOMPolicy=continue`. The job-completed hook now adds an
error annotation naming the killed process, and the supervisor logs it on the host.

**A job hangs in "Set up runner" (the job-started hook).** The hook is waiting for the host to
mount the cache. Look at the slot's journal. The one time it happened here, an `incus storage
volume create` was waiting on stdin: `incus` commands in scripts need `</dev/null`. (The helper always
gives them one.)

**A hook fails the job though it "does nothing".** The runner starts hooks with
`bash -e -o pipefail`. A `grep` that finds nothing is then fatal. The hooks here only start the
helper's copy in the VM.

**`could not register a runner` with HTTP 422 and 409 in the journal.** GitHub still has a
runner of this name marked busy, after its VM was destroyed mid-job (a restart of the slot, a
crash). Cancel the run; if it stays "in progress", force it:
`gh api -X POST repos/<owner>/<repo>/actions/runs/<id>/force-cancel`. The slot retries every
minute.

**Uploads stall, DNS lookups and `git fetch` time out, on a host with two slots.** Both job VMs
have the same address (`incus list` shows it twice; `incus network list-leases incusbr0` shows
one lease). The snapshot was taken from an image with a machine-id in it: the DHCP client ID
comes from the machine-id, so every copy gets the same lease, and the two VMs take each other's
packets. Here a 95 MB artifact upload stalled every time, while the same upload from the host
went through. Empty `/etc/machine-id` in `base` and take the snapshot again (above). A VM that
is already listening keeps its address until its next job; `incus delete -f job-<slot>` on an
idle one makes the slot start a fresh VM at once.

**`Create instance from copy: LVM volume already exists "job-<slot>"`.** A thin volume left
behind without an Incus record. Stop the slot, then:

```bash
umount /var/lib/incus/devices/job-<slot>/config.mount
lvremove -y <vg>/virtual-machines_job--<slot>        # dashes in the name are doubled
rmdir /var/lib/incus/devices/job-<slot>/config.mount /var/lib/incus/devices/job-<slot>
```

**A runner drops out with `websocket: close 1006 (abnormal closure)`.** Incus was restarted under it,
here by `needrestart` (above). The slot starts a new VM by itself; a job that was running is lost.

**A job says "ci-cache: the host did not answer in 900s" and builds without a cache.** Fixed: the host
gave up after a minute when GitHub's "Set up job" step (which downloads the job's actions) was slow,
and the hook then waited its whole 15 minutes for nothing.

**A VM does not start: `-spice ... Perhaps you want to install qemu-...`.** Install
`qemu-system-modules-spice` (and the other qemu packages in the setup guide).

**The thin pool's metadata fills up.** The pool Incus creates has about 92 MB of it. Create the
pool yourself with `--poolmetadatasize 2G` (setup guide, step 2).

**`<host>.local` stops resolving.** avahi announced the host on the VM bridge too, saw a
"conflict" with itself and renamed the host `<host>-2`. Set `allow-interfaces=<lan-if>` in
`/etc/avahi/avahi-daemon.conf`.

**The host shows nearly all memory used while idle.** A VM with a passed-through GPU has its
whole `VM_MEMORY` reserved from the start. It is not a leak.

**Cache uploads fail with `failed to set permissions on ".../."`.** See the Unraid notes in
[nas.md](nas.md).
