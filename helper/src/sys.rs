//! The one way out of this program: every command it runs, the clock, and where its files are. Tests
//! put a pretend host in its place (`fake.rs`), so nothing else may use `std::process` or `SystemTime`.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};

use crate::host::State;

/// A command, its arguments never seen by a shell.
#[derive(Clone, Debug)]
pub struct Cmd {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Input,
    pub stdout: Output,
    /// After which it is killed, and counts as failed.
    pub limit: Duration,
    /// Of what it writes only this much is kept, from the end; `None` is all.
    pub keep: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum Input {
    Nothing,
    Bytes(Vec<u8>),
    File(PathBuf),
    /// What another command writes, as in a pipe. If that one fails, the whole does.
    From(Box<Cmd>),
    /// This program's own.
    Ours,
}

#[derive(Clone, Debug)]
pub enum Output {
    Keep,
    File(PathBuf),
    /// This program's own.
    Ours,
}

#[derive(Clone, Debug, Default)]
pub struct Done {
    /// The exit code; `None` when it was killed, by `limit` or otherwise.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// `cmd!["incus", "start", &vm]`
#[macro_export]
macro_rules! cmd {
    ($($arg:expr),+ $(,)?) => { $crate::sys::Cmd::new([$(::std::string::String::from($arg)),+]) };
}

impl Cmd {
    pub fn new(argv: impl IntoIterator<Item = String>) -> Self {
        Self {
            argv: argv.into_iter().collect(),
            env: Vec::new(),
            stdin: Input::Nothing,
            stdout: Output::Keep,
            limit: Duration::from_secs(600),
            keep: None,
        }
    }
    pub fn args<S: Into<String>>(mut self, more: impl IntoIterator<Item = S>) -> Self {
        self.argv.extend(more.into_iter().map(Into::into));
        self
    }
    pub fn env(mut self, name: &str, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Input::Bytes(bytes.into());
        self
    }
    pub fn fed_by(mut self, source: Cmd) -> Self {
        self.stdin = Input::From(Box::new(source));
        self
    }
    pub fn input_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.stdin = Input::File(path.into());
        self
    }
    pub fn output_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.stdout = Output::File(path.into());
        self
    }
    pub fn limit(mut self, seconds: u64) -> Self {
        self.limit = Duration::from_secs(seconds);
        self
    }
    pub fn keep(mut self, bytes: usize) -> Self {
        self.keep = Some(bytes);
        self
    }
    /// As one line.
    #[cfg(test)]
    pub fn line(&self) -> String {
        self.argv.join(" ")
    }
}

impl Done {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }
    /// The last line it complained with.
    pub fn complaint(&self) -> String {
        let all = String::from_utf8_lossy(&self.stderr);
        let last = all.lines().rev().find(|l| !l.trim().is_empty());
        last.unwrap_or_default().trim().chars().take(300).collect()
    }
}

pub trait Sys: Send + Sync {
    /// Runs it to its end. An error is only that it could not be started.
    fn run(&self, cmd: &Cmd) -> io::Result<Done>;
    /// Runs it and gives each line, of its output and its complaints, as it comes. Returns the exit code.
    fn follow(&self, cmd: &Cmd, line: &mut dyn FnMut(&str)) -> io::Result<Option<i32>>;
    /// Seconds since 1970.
    fn now(&self) -> u64;
    fn sleep(&self, time: Duration);
}

/// Where this program's files are; tests have them in a folder of their own.
#[derive(Clone, Debug)]
pub struct Paths {
    /// /opt/gh-runners: this program.
    pub opt: PathBuf,
    /// /etc/gh-runners: config.env, cache.env, <slot>.env, token, drain, drain-<slot>.
    pub etc: PathBuf,
    /// /var/lib/gh-console: what should be, over reboots.
    pub lib: PathBuf,
    /// /run/gh-console: how far things are.
    pub run: PathBuf,
    /// The program that runs, to put in a VM.
    pub this: PathBuf,
    /// /run/lock
    pub lock: PathBuf,
    /// /etc/gh-console: the site proxy's config.
    pub proxy: PathBuf,
    /// /var/cache/gh-runners: job caches on their way to and from the NAS.
    pub cache: PathBuf,
    /// /var/cache/gh-console: everything else on its way to and from the NAS.
    pub stage: PathBuf,
    /// /etc/systemd/system
    pub units: PathBuf,
    /// /etc/sudoers.d/60-runner-console
    pub sudoers: PathBuf,
    /// /var/lib/incus/networks: <bridge>/dnsmasq.leases.
    pub leases: PathBuf,
    /// /proc
    pub proc: PathBuf,
    /// /sys
    pub sys: PathBuf,
    /// /run/incus: <instance>/qemu.pid.
    pub incus: PathBuf,
}

impl Paths {
    pub fn under(root: &str) -> Self {
        let at = |path: &str| PathBuf::from(format!("{root}{path}"));
        Self {
            opt: at("/opt/gh-runners"),
            etc: at("/etc/gh-runners"),
            lib: at("/var/lib/gh-console"),
            run: at("/run/gh-console"),
            this: at("/proc/self/exe"),
            lock: at("/run/lock"),
            proxy: at("/etc/gh-console"),
            cache: at("/var/cache/gh-runners"),
            stage: at("/var/cache/gh-console"),
            units: at("/etc/systemd/system"),
            sudoers: at("/etc/sudoers.d/60-runner-console"),
            leases: at("/var/lib/incus/networks"),
            proc: at("/proc"),
            sys: at("/sys"),
            incus: at("/run/incus"),
        }
    }
}

/// The machine this runs on: what every part of the program is given.
pub struct Host {
    pub sys: Box<dyn Sys>,
    pub paths: Paths,
    /// The VMs and their states, while only what is known already may be used (`status`): Incus doesn't
    /// answer while a VM with a GPU starts, half a minute.
    pub known: Mutex<Option<BTreeMap<String, State>>>,
}

impl Host {
    pub fn real() -> Self {
        Self {
            sys: Box::new(Real),
            paths: Paths::under(""),
            known: Mutex::default(),
        }
    }
    /// Runs it whatever comes of it; one that can't be started is like one that failed.
    pub fn run(&self, cmd: &Cmd) -> Done {
        self.sys.run(cmd).unwrap_or_else(|e| Done {
            code: None,
            stdout: Vec::new(),
            stderr: format!("{}: {e}", cmd.argv[0]).into_bytes(),
        })
    }
    pub fn ok(&self, cmd: &Cmd) -> bool {
        self.run(cmd).ok()
    }
    /// What it printed; an error, with its own complaint, if it failed.
    pub fn read(&self, cmd: &Cmd) -> Result<String> {
        let done = self.run(cmd);
        if !done.ok() {
            let what = cmd
                .argv
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            bail!("{what}: {}", done.complaint());
        }
        Ok(done.text())
    }
    /// The same, when only its success matters.
    pub fn must(&self, cmd: &Cmd, or: &str) -> Result<()> {
        self.read(cmd).map(drop).with_context(|| or.to_owned())
    }
    pub fn now(&self) -> u64 {
        self.sys.now()
    }
    pub fn sleep(&self, seconds: u64) {
        self.sys.sleep(Duration::from_secs(seconds));
    }
}

pub struct Real;

struct Running {
    child: Child,
    source: Option<Box<Running>>,
    feed: Option<thread::JoinHandle<()>>,
}

impl Running {
    fn start(cmd: &Cmd, stdout: Stdio, stderr: Stdio) -> io::Result<Self> {
        let mut command = Command::new(&cmd.argv[0]);
        command
            .args(&cmd.argv[1..])
            .env("LC_ALL", "C")
            .stdout(stdout)
            .stderr(stderr);
        command.envs(cmd.env.iter().map(|(k, v)| (k, v)));
        let (mut source, mut feed) = (None, None);
        match &cmd.stdin {
            Input::Nothing => command.stdin(Stdio::null()),
            Input::Ours => command.stdin(Stdio::inherit()),
            Input::File(path) => command.stdin(File::open(path)?),
            Input::Bytes(_) => command.stdin(Stdio::piped()),
            Input::From(other) => {
                let mut other = Self::start(other, Stdio::piped(), Stdio::inherit())?;
                let out = other.child.stdout.take();
                source = Some(Box::new(other));
                command.stdin(out.map_or_else(Stdio::null, Stdio::from))
            }
        };
        let mut child = command.spawn()?;
        if let (Input::Bytes(bytes), Some(mut input)) = (&cmd.stdin, child.stdin.take()) {
            let bytes = bytes.clone();
            // It may end without reading it all; its exit code says how it went.
            feed = Some(thread::spawn(move || drop(input.write_all(&bytes))));
        }
        Ok(Self {
            child,
            source,
            feed,
        })
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
        if let Some(source) = &mut self.source {
            source.kill();
        }
    }
    /// Its exit code, or that of a failed command before it in the pipe.
    fn wait(&mut self, until: Instant) -> io::Result<Option<i32>> {
        let mut pause = Duration::from_millis(2);
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            if Instant::now() >= until {
                self.kill();
                self.child.wait()?;
                return Ok(None);
            }
            thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(100));
        };
        if let Some(feed) = self.feed.take() {
            let _ = feed.join();
        }
        let before = match &mut self.source {
            Some(source) => source.wait(until)?,
            None => Some(0),
        };
        Ok(if status.success() {
            before
        } else {
            status.code()
        })
    }
}

fn drain(
    from: Option<impl Read + Send + 'static>,
    keep: Option<usize>,
) -> thread::JoinHandle<Vec<u8>> {
    let keep = keep.unwrap_or(usize::MAX);
    thread::spawn(move || {
        let (mut all, mut part) = (Vec::new(), vec![0; 65536]);
        let Some(mut from) = from else { return all };
        while let Ok(n @ 1..) = from.read(&mut part) {
            all.extend_from_slice(&part[..n]);
            if all.len() > keep.saturating_mul(2) {
                all.drain(..all.len() - keep);
            }
        }
        all.drain(..all.len().saturating_sub(keep));
        all
    })
}

impl Sys for Real {
    fn run(&self, cmd: &Cmd) -> io::Result<Done> {
        let until = Instant::now() + cmd.limit;
        let stdout = match &cmd.stdout {
            Output::Keep => Stdio::piped(),
            Output::Ours => Stdio::inherit(),
            Output::File(path) => File::create(path)?.into(),
        };
        let mut running = Running::start(cmd, stdout, Stdio::piped())?;
        let out = drain(running.child.stdout.take(), cmd.keep);
        let err = drain(running.child.stderr.take(), cmd.keep);
        let code = running.wait(until)?;
        Ok(Done {
            code,
            stdout: out.join().unwrap_or_default(),
            stderr: err.join().unwrap_or_default(),
        })
    }

    fn follow(&self, cmd: &Cmd, line: &mut dyn FnMut(&str)) -> io::Result<Option<i32>> {
        let until = Instant::now() + cmd.limit;
        let (reader, writer) = io::pipe()?;
        let mut running = Running::start(cmd, writer.try_clone()?.into(), writer.into())?;
        let (send, lines) = std::sync::mpsc::channel();
        thread::spawn(move || {
            // A carriage return ends a line too, as of a progress that is written over and over.
            let (mut text, mut before) = (Vec::new(), 0);
            for byte in BufReader::new(reader).bytes().map_while(io::Result::ok) {
                if byte != b'\n' && byte != b'\r' {
                    text.push(byte);
                } else if (before, byte) != (b'\r', b'\n') {
                    let line = String::from_utf8_lossy(&text).into_owned();
                    if send.send(line).is_err() {
                        return;
                    }
                    text.clear();
                }
                before = byte;
            }
            if !text.is_empty() {
                let _ = send.send(String::from_utf8_lossy(&text).into_owned());
            }
        });
        loop {
            match lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(text) => line(&text),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return running.wait(until),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    running.kill();
                    running.child.wait()?;
                    return Ok(None);
                }
            }
        }
    }

    fn now(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |t| t.as_secs())
    }

    fn sleep(&self, time: Duration) {
        thread::sleep(time);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_get_their_input_and_give_their_output() {
        let host = Host::real();
        assert_eq!(
            host.read(&cmd!["cat"].input("a\nb\n")).expect("cat"),
            "a\nb"
        );
        let piped = cmd!["tr", "a-z", "A-Z"].fed_by(cmd!["echo", "it's $HOME"]);
        assert_eq!(host.read(&piped).expect("tr"), "IT'S $HOME");
        assert!(
            host.read(&cmd!["ls", "/nowhere"])
                .is_err_and(|e| e.to_string().contains("/nowhere"))
        );
    }

    #[test]
    fn a_pipe_fails_when_its_first_command_does() {
        assert!(!Host::real().ok(&cmd!["cat"].fed_by(cmd!["false"])));
    }

    #[test]
    fn a_command_that_takes_too_long_is_ended() {
        let start = Instant::now();
        assert_eq!(Host::real().run(&cmd!["sleep", "30"].limit(0)).code, None);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn of_long_output_the_end_is_kept() {
        let done = Host::real().run(&cmd!["seq", "100000"].keep(13));
        assert_eq!(
            (done.code, done.text().as_str()),
            (Some(0), "99999\n100000")
        );
    }

    #[test]
    fn progress_comes_line_by_line_too() {
        let mut seen = Vec::new();
        let code = Real.follow(&cmd!["printf", r"1%%\r2%%\r\nend"], &mut |l| {
            seen.push(l.to_owned())
        });
        assert_eq!(
            (code.expect("printf"), seen),
            (Some(0), vec!["1%".to_owned(), "2%".into(), "end".into()])
        );
    }

    #[test]
    fn lines_come_as_they_are_written() {
        let mut seen = Vec::new();
        let code = Real.follow(&cmd!["seq", "3"], &mut |l| seen.push(l.to_owned()));
        assert_eq!(
            (code.expect("seq"), seen.join(",")),
            (Some(0), "1,2,3".to_owned())
        );
    }
}
