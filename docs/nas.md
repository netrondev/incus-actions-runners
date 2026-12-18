# The storage box

Sharing caches (and copying base images between machines) needs one place every runner machine
can reach and no job VM can. Here that is an rsync daemon in a container on a NAS. Anything that
runs `rsync --daemon` will do.

## The daemon

[nas/Dockerfile](../nas/Dockerfile) is alpine with rsync.
[nas/rsyncd.conf.example](../nas/rsyncd.conf.example) defines two modules on the same folder:

| Module | Access | User | Allowed from |
|---|---|---|---|
| `ci` | read-only | `runner` | every runner machine |
| `ci-publish` | read-write | `publish` | the machines that send caches |

```bash
# On the NAS, in a folder holding Dockerfile and conf/:
cp rsyncd.conf.example conf/rsyncd.conf        # put the runner machines' addresses in "hosts allow"
printf 'runner:%s\npublish:%s\n' "$(openssl rand -hex 16)" "$(openssl rand -hex 16)" > conf/rsyncd.secrets
chmod 600 conf/rsyncd.secrets
docker build -t ci-rsync .
docker run -d --name ci-rsync --restart unless-stopped --network host \
  -v /path/to/share:/data -v "$PWD/conf":/etc/rsyncd:ro ci-rsync
mkdir -p /path/to/share/caches /path/to/share/golden
```

The folders must be writable by the `uid`/`gid` in `rsyncd.conf`.

On each runner machine, put the passwords (just the password, one line) in root-only files and
name them in `cache.env`:

```bash
install -m 600 /dev/stdin /etc/gh-runners/nas-runner.secret
install -m 600 /dev/stdin /etc/gh-runners/nas-publish.secret    # only on machines that send
```

```
CACHE_SHARE_READ=rsync://runner@NAS_IP/ci/caches
CACHE_SHARE_READ_SECRET=/etc/gh-runners/nas-runner.secret
CACHE_SHARE_WRITE=rsync://publish@NAS_IP/ci-publish/caches
CACHE_SHARE_WRITE_SECRET=/etc/gh-runners/nas-publish.secret
```

Check from a runner machine:

```bash
rsync --password-file=/etc/gh-runners/nas-runner.secret rsync://runner@NAS_IP/ci/
```

## Why job VMs cannot reach it

- The bridge's ACL rejects traffic from job VMs to private address ranges, which is where the
  NAS is. Test it from inside a job VM.
- The daemon allows connections by address, and only from the runner machines. If a machine's
  address changes, update `hosts allow` and restart the container.
- The passwords are in root-only files on the hosts and are never copied into a VM.
- The share is not exported over SMB or NFS.

## Notes from Unraid

- A share is a top-level folder plus `/boot/config/shares/<name>.cfg`; set its export to "No".
- The daemon cannot set permissions or times on a folder it has just created on a user share.
  The supervisor uploads with `rsync -rt --omit-dir-times` for that reason.
- `uid = 99`, `gid = 100` (nobody/users) is what the rest of Unraid expects.

## What is on it

```
caches/<key>/head                 which archive is current, from which run and machine
caches/<key>/<run time>-<sha>.tar.zst
golden/                           base images, when you copy one between machines by hand
models/                           AI models the runner console saved (console/README.md)
images/<registry>/<repository>/  the GPU workloads' Docker images, sha256-<digest>.tar.zst (console/README.md)
```
