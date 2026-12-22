//! The NAS: an rsync daemon with a module to read from and one to write to (cache.env, CACHE_SHARE_*).

use std::path::Path;

use anyhow::Result;

use crate::{
    cmd,
    host::{Settings, plain_name, private_dir, read_text},
    sys::{Cmd, Host},
};

#[derive(Clone, Copy, Debug)]
pub enum Way {
    Read,
    Write,
}

/// What must stay free on this machine's own disk when a file passes through it.
const SPARE: u64 = 20_000_000_000;

impl Host {
    fn nas(&self, way: Way, what: &str) -> String {
        let set = Settings::parse(&read_text(&self.paths.etc.join("cache.env")));
        let way = match way {
            Way::Read => "READ",
            Way::Write => "WRITE",
        };
        set.get(&format!("CACHE_SHARE_{way}{what}")).to_owned()
    }
    pub fn nas_can(&self, way: Way) -> bool {
        !self.nas(way, "").is_empty()
    }
    /// The address of something on the NAS.
    pub fn nas_at(&self, way: Way, path: &str) -> String {
        format!("{}/{path}", self.nas(way, "").trim_end_matches("/caches"))
    }
    pub fn rsync(&self, way: Way) -> Cmd {
        let secret = format!("--password-file={}", self.nas(way, "_SECRET"));
        cmd!["rsync", "--contimeout=10", "--timeout=120", secret].limit(6 * 3600)
    }
    /// The size of a file on the NAS; nothing when it isn't there, or the NAS isn't.
    pub fn nas_bytes(&self, path: &str) -> Option<u64> {
        let line = self
            .read(
                &self
                    .rsync(Way::Read)
                    .args(["--no-h".to_owned(), self.nas_at(Way::Read, path)]),
            )
            .ok()?;
        line.lines()
            .next()?
            .split_whitespace()
            .nth(1)?
            .replace(',', "")
            .parse()
            .ok()
    }
    /// A file from the NAS. `Ok(false)`: the NAS answers that it has no such file.
    pub fn nas_get(&self, path: &str, to: &Path) -> Result<bool> {
        let get = self.rsync(Way::Read).args([
            "--inplace".to_owned(),
            self.nas_at(Way::Read, path),
            to.display().to_string(),
        ]);
        if self.run(&get).code == Some(23) {
            return Ok(false);
        }
        self.read(&get).map(|_| true)
    }
    /// Adds what is in this folder to what is there.
    pub fn nas_add(&self, dir: &Path, to: &str) -> Result<()> {
        let places = [
            format!("{}/", dir.display()),
            self.nas_at(Way::Write, &format!("{to}/")),
        ];
        self.read(
            &self
                .rsync(Way::Write)
                .args(["-rt", "--omit-dir-times"])
                .args(places),
        )
        .map(drop)
    }
    /// Makes it hold what is in this folder and nothing else.
    pub fn nas_replace(&self, dir: &Path, to: &str) -> Result<()> {
        let places = [
            format!("{}/", dir.display()),
            self.nas_at(Way::Write, &format!("{to}/")),
        ];
        let replace = self.rsync(Way::Write).args([
            "-rt",
            "--omit-dir-times",
            "--delete-after",
            "--exclude=.*",
        ]);
        self.read(&replace.args(places)).map(drop)
    }
    /// Makes a folder, and those it is in: rsync makes one level itself, no more.
    pub fn nas_make(&self, dir: &str, name: &str) -> Result<()> {
        let root = self
            .paths
            .run
            .join(format!("folders-{}-{name}", std::process::id()));
        private_dir(&root.join(dir).join(name))?;
        let places = [format!("{}/", root.display()), self.nas_at(Way::Write, "")];
        let done = self.read(
            &self
                .rsync(Way::Write)
                .args(["-r", "--omit-dir-times"])
                .args(places),
        );
        std::fs::remove_dir_all(root)?;
        done.map(drop)
    }
    /// Deletes one folder, `name`, in `dir`.
    pub fn nas_drop(&self, dir: &str, name: &str) -> Result<()> {
        anyhow::ensure!(plain_name(name), "bad name");
        let empty = self.paths.run.join(format!("empty-{}", std::process::id()));
        private_dir(&empty)?;
        let only = [
            format!("--include=/{name}/"),
            format!("--include=/{name}/**"),
            "--exclude=*".into(),
        ];
        let places = [
            format!("{}/", empty.display()),
            self.nas_at(Way::Write, &format!("{dir}/")),
        ];
        let done = self.read(
            &self
                .rsync(Way::Write)
                .args(["-r", "--delete"])
                .args(only)
                .args(places),
        );
        std::fs::remove_dir(empty)?;
        done.map(drop)
    }
    /// Whether this much can pass through this machine's disk. Makes the folder for it.
    pub fn room_for(&self, bytes: u64) -> bool {
        let stage = &self.paths.stage;
        let free = private_dir(stage).and_then(|()| {
            self.read(&cmd![
                "df",
                "-B1",
                "--output=avail",
                stage.display().to_string()
            ])
        });
        let free = free
            .ok()
            .and_then(|text| text.lines().last()?.trim().parse::<u64>().ok());
        free.is_some_and(|free| free > bytes + SPARE)
    }
}
