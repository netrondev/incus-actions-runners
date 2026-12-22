//! Incus, systemd and this host's files, as every part of the program uses them.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::{
    cmd, inside,
    sys::{Cmd, Host, Input},
};

/// The Incus storage pool for everything.
pub const POOL: &str = "runners";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    Stopped,
    /// Frozen, or an error: there, and not usable.
    Other,
}

impl Host {
    // --- Incus ---

    /// The state of a VM; `None` when there is none of that name.
    pub fn vm(&self, name: &str) -> Option<State> {
        if let Some(known) = &*self.known.lock().unwrap_or_else(|e| e.into_inner()) {
            return known.get(name).copied();
        }
        let found = self
            .run(&cmd!["incus", "list", format!("^{name}$"), "-c", "s", "-f", "csv"].limit(60))
            .text();
        match found.lines().next()? {
            "RUNNING" => Some(State::Running),
            "STOPPED" => Some(State::Stopped),
            _ => Some(State::Other),
        }
    }
    pub fn vm_runs(&self, name: &str) -> bool {
        self.vm(name) == Some(State::Running)
    }
    /// A command in a VM, as root.
    pub fn in_vm<S: Into<String>>(&self, vm: &str, argv: impl IntoIterator<Item = S>) -> Cmd {
        cmd!["incus", "exec", vm, "-T", "--"].args(argv)
    }
    /// Waits until a VM's agent answers, for three minutes at most.
    pub fn vm_up(&self, vm: &str) -> bool {
        (0..90).any(|i| {
            if i > 0 {
                self.sleep(2);
            }
            self.ok(&self.in_vm(vm, ["true"]).limit(20))
        })
    }
    /// Stops a VM cleanly if it will, by force if not.
    pub fn vm_stop(&self, vm: &str, patience: u64) -> Result<()> {
        if self
            .ok(&cmd!["incus", "stop", vm, "--timeout", patience.to_string()].limit(patience + 60))
        {
            return Ok(());
        }
        self.must(
            &cmd!["incus", "stop", "-f", vm],
            &format!("{vm} did not stop"),
        )
    }
    /// Puts a file in a VM.
    pub fn push(
        &self,
        vm: &str,
        path: &str,
        content: Input,
        owner: (u32, u32),
        mode: &str,
    ) -> Result<()> {
        let (uid, gid) = (owner.0.to_string(), owner.1.to_string());
        let to = format!("{vm}{path}");
        let mut push = cmd![
            "incus", "file", "push", "-q", "-p", "--uid", uid, "--gid", gid, "--mode", mode, "-",
            to
        ];
        push.stdin = content;
        self.must(&push, &format!("could not write {path} in {vm}"))
    }
    /// Puts this very program in a VM, for the part that has to happen there (`inside.rs`). It is the one
    /// that runs, also when a newer one has been installed since.
    pub fn push_self(&self, vm: &str) -> Result<()> {
        self.push(
            vm,
            inside::PROGRAM,
            Input::File(self.paths.this.clone()),
            (0, 0),
            "755",
        )
    }
    /// An answer of Incus's API. It is slow to answer while a VM with a GPU starts.
    pub fn query(&self, path: &str, limit: u64) -> Result<Value> {
        let text = self.read(&cmd!["incus", "query", path].limit(limit))?;
        serde_json::from_str(&text).with_context(|| format!("Incus's answer to {path}"))
    }
    pub fn volume(&self, name: &str) -> bool {
        self.ok(&cmd!["incus", "storage", "volume", "show", POOL, name])
    }

    // --- systemd ---

    /// Whether a unit runs or is starting.
    pub fn active(&self, unit: &str) -> bool {
        self.run(&cmd!["systemctl", "is-active", unit])
            .text()
            .starts_with("activ")
    }
    /// Runs this program again, in a unit of its own: that outlives the connection that asked for it.
    pub fn spawn(&self, unit: &str, args: &[&str]) -> Result<()> {
        self.run(&cmd!["systemctl", "reset-failed", unit]);
        let this = self.paths.opt.join("runner-helper").display().to_string();
        let run = cmd![
            "systemd-run",
            "--quiet",
            format!("--unit={unit}"),
            "--collect",
            this
        ]
        .args(args.iter().copied());
        self.must(&run, &format!("could not start {unit}"))
    }
    pub fn stop_unit(&self, unit: &str) {
        self.run(&cmd!["systemctl", "stop", unit]);
    }

    // --- Settings ---

    /// A slot's settings as its supervisor has them: config.env and cache.env, then the slot's own file.
    pub fn settings(&self, slot: &str) -> Settings {
        let mut all = Settings::default();
        for file in ["config.env", "cache.env", &format!("{slot}.env")] {
            all.0
                .extend(Settings::parse(&read_text(&self.paths.etc.join(file))).0);
        }
        all
    }
}

/// `NAME=value` lines, in quotes or not, as a shell would read them; nothing is expanded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings(pub BTreeMap<String, String>);

impl Settings {
    pub fn parse(text: &str) -> Self {
        let line = |line: &str| {
            let (name, value) = line.trim().trim_start_matches("export ").split_once('=')?;
            let proper =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            proper.then(|| (name.to_owned(), unquote(value)))
        };
        Self(text.lines().filter_map(line).collect())
    }
    /// Empty when it isn't set.
    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
    pub fn or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        Some(self.get(name))
            .filter(|v| !v.is_empty())
            .unwrap_or(default)
    }
    /// The words of a list, such as CACHE_REPOS.
    pub fn words(&self, name: &str) -> Vec<&str> {
        self.get(name).split_whitespace().collect()
    }
}

/// A shell word: up to the first space or comment outside quotes.
fn unquote(text: &str) -> String {
    let (mut out, mut quote) = (String::new(), None);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, c) if c.is_whitespace() => break,
            (None | Some('"'), '\\') => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out
}

// --- Files ---

/// How far something is: a line of text, with when it was written.
pub struct Note {
    pub at: u64,
    pub text: String,
}

impl Host {
    pub fn note(&self, name: &str, text: &str) {
        println!("{text}");
        if let Err(e) = write(&self.paths.run.join(name), format!("{} {text}", self.now())) {
            eprintln!("{e:#}");
        }
    }
    pub fn noted(&self, name: &str) -> Option<Note> {
        let all = read_text(&self.paths.run.join(name));
        let (at, text) = all.split_once(' ')?;
        Some(Note {
            at: at.parse().ok()?,
            text: text.chars().take(300).collect(),
        })
    }
    pub fn forget_note(&self, name: &str) {
        remove(&self.paths.run.join(name));
    }
}

/// Nothing when it isn't there.
pub fn read_text(path: &Path) -> String {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Replaces a file in one step, so nobody reads half of it. Only root can read it.
pub fn write(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    let new = path.with_file_name(format!(
        ".{}.new",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let dir = path.parent().context("a file is in a folder")?;
    let done = private_dir(dir).and_then(|()| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(content.as_ref())?;
        Ok(fs::rename(&new, path)?)
    });
    done.with_context(|| format!("writing {}", path.display()))
}

/// Makes a folder only root can open; one that is there stays as it is.
pub fn private_dir(path: &Path) -> Result<()> {
    Ok(fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?)
}

/// Deletes a file; one that isn't there is fine.
pub fn remove(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Waits for the others that hold this lock. It is let go when the answer is dropped.
pub fn lock(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

/// Seconds since 1970 of a time such as 2026-01-02T03:04:05Z, as GitHub writes them.
pub fn epoch(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() != 20 || [b[4], b[7], b[10], b[13], b[16], b[19]] != *b"--T::Z" {
        return None;
    }
    let n = |at: std::ops::Range<usize>| text.get(at)?.parse::<u64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    if y < 1970 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Years that start in March, so that a leap day is a year's last.
    let (year, month) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days =
        year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + d - 1 - 719_468;
    Some(days * 86_400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?)
}

/// The other way around.
pub fn utc(time: u64) -> String {
    let days = time / 86_400 + 719_468;
    let era = days / 146_097;
    let day = days % 146_097;
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let (d, m) = (
        day - (153 * month + 2) / 5 + 1,
        if month < 10 { month + 3 } else { month - 9 },
    );
    let y = year + era * 400 + u64::from(m <= 2);
    let (h, min, s) = (time / 3600 % 24, time / 60 % 60, time % 60);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
}

/// A name that can be part of a path or a unit's name.
pub fn plain_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.len() <= 64
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// What came on this program's own input, up to `limit` bytes.
pub fn our_input(limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut all = Vec::new();
    std::io::stdin()
        .take(limit as u64 + 1)
        .read_to_end(&mut all)?;
    if all.len() > limit {
        bail!("that is too much at once (at most {limit} bytes)");
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_read_as_a_shell_would() {
        let s = Settings::parse(
            "# a comment\nA=plain  # why\nB=\"two words\" \nC='it''s $HOME'\nexport D=a\\ b\nnot a setting\nE=\n F=x=y\n",
        );
        let all: Vec<_> = ["A", "B", "C", "D", "E", "F", "G"]
            .iter()
            .map(|n| s.get(n))
            .collect();
        assert_eq!(
            all,
            ["plain", "two words", "its $HOME", "a b", "", "x=y", ""]
        );
        assert_eq!(s.or("E", "default"), "default");
        assert_eq!(s.words("B"), ["two", "words"]);
    }

    #[test]
    fn times_are_read_and_written() {
        for (text, time) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2024-02-29T12:30:01Z", 1_709_209_801),
            ("2026-12-18T00:00:00Z", 1_797_552_000),
        ] {
            assert_eq!((epoch(text), utc(time).as_str()), (Some(time), text));
        }
        assert!((0..40_000).all(|d| epoch(&utc(d * 86_399)) == Some(d * 86_399)));
        assert!(
            [
                "",
                "2026-12-18",
                "2026-13-18T00:00:00Z",
                "2026-12-18 00:00:00Z"
            ]
            .iter()
            .all(|t| epoch(t).is_none())
        );
    }

    #[test]
    fn a_file_is_replaced_whole_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a folder");
        let file = dir.path().join("in/a.json");
        write(&file, "1").expect("written");
        write(&file, "{\"a\":2}").expect("replaced");
        assert_eq!(read_json(&file).expect("read")["a"], 2);
        assert_eq!(
            fs::metadata(&file).expect("there").permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_dir(dir.path().join("in"))
                .expect("a folder")
                .count(),
            1
        );
    }
}
