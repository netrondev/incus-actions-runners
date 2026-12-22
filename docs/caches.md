# The build caches

## One volume per workflow job

A cache is an Incus block volume named `cache-<key>`, where the key is made from the repository,
the workflow file and the job's name: job `test` of `ci.yml` in `your-org/app` has
`cache-app-ci-test`. Renaming the job or the workflow file starts a new cache.

Inside a job VM the volume is mounted at `/mnt/ci-cache` and its folders are bind-mounted where
the job expects them ([helper/src/inside.rs](../helper/src/inside.rs)):

| On the volume | In the VM | Holds |
|---|---|---|
| `workspace/<repo>/` | `~/actions-runner/_work/<repo>/<repo>` | The checkout, and so `target/` inside it. |
| `cargo/` | `~/.cargo` | Registry, git checkouts, installed tools. |
| `rustup/` | `~/.rustup` | Toolchains. |
| `ci-target/` | `~/ci-target` | For workflows that set `CARGO_TARGET_DIR` outside the checkout. |

The checkout and the build folder stay together on purpose: what makes a build incremental is
the pair of them. Use `actions/checkout` with `clean: false`, or the checkout step deletes
`target/`.

A cache nobody has written yet starts as a copy of the volume named in `CACHE_SEED`, or blank.

## The life of a job's cache

1. The runner starts the job and runs the job-started hook (`job-started` in the same file), which
   writes which run this is and waits.
2. The host reads that as a hint only, and asks GitHub's API which job this runner is running.
   The runner's name cannot be forged there: this host registered it.
3. Under a lock for the key, the host makes a thin copy of `cache-<key>` as the job's own
   volume, attaches it to the VM and has it mounted. The hook returns and the job goes on.
4. After the runner exits, the host asks GitHub how the job ended. If it succeeded and the run
   is trusted, the VM is shut down cleanly and, under the same lock, the job's volume is renamed
   to `cache-<key>`; the one it replaces is kept as `cache-<key>-prev`. Otherwise the job's
   volume is deleted with the VM.

Nothing is ever written into a cache in place. A job works on its own copy, and a new cache
appears by a rename, so a job starting at the same moment gets the old cache or the new one,
whole. When two jobs of one key finish, the one from the newer run wins, whichever ends last.

## Who may write a cache

A cache is code that later jobs will run, so only trusted runs write one:

- the repository is in `CACHE_REPOS` and the run is not from a fork;
- the event is `merge_group` for a branch in `CACHE_BRANCHES`, or `push`, `schedule` or
  `workflow_dispatch` on such a branch;
- GitHub reports the job as succeeded, on this runner.

Every other job, a pull request's in particular, gets a copy to read and its changes are thrown
away. A pull request can therefore run anything it likes as root in its VM, and none of it
reaches the next job.

What the design does not protect against: code that is merged, or pushed to a cache branch, is
trusted. If that code poisons its own build folder, later jobs inherit it.

## Sharing between machines

With `CACHE_SHARE_READ` and `CACHE_SHARE_WRITE` set ([docs/nas.md](nas.md)), machines exchange
caches through an rsync daemon:

- **Sending.** After a cache is updated, the VM packs the volume's contents (`tar | zstd`, minus
  `CACHE_SHARE_EXCLUDE`) before it shuts down, and the host uploads the archive in the
  background: first the archive, under a name of its own, then a small `head` file that names
  it, then the archives it replaces are removed.
- **Receiving.** When a job starts, the host reads the key's `head`. If this machine has no
  cache for the key, or its own is older by more than `CACHE_SHARE_OLDER` seconds, it downloads
  the archive, has the VM unpack it into a new volume, and keeps a copy of that volume as its
  own cache for the key.

The host only moves archives. It never mounts a cache volume or unpacks an archive itself: both
were written by job VMs.

The threshold exists so that two busy machines do not download each other's cache before every
job: a machine whose cache is a few commits behind rebuilds those commits faster than it could
fetch and unpack an archive.

If an archive is missing or a download fails, the job uses the machine's own cache, or none.
The failure is a slower build.

Measured here, for a 14 GB cache (3.6 GB as an archive): packing 30 to 70 s, upload or download
13 s at 2.5 Gbit and 31 s at 1 Gbit, unpacking 25 to 70 s, depending on the machine.

## Settings

All in `/etc/gh-runners/cache.env`; see
[host/cache.env.example](../host/cache.env.example).
