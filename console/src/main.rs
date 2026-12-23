//! runner-console: a local web page that shows the lab's machines, pauses runner slots, shows the
//! merge queue and switches what the GPUs run.

mod config;
mod deploy;
mod github;
mod hosts;
mod logins;
mod mcp;
mod probe;
mod web;

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, RwLock};
use tracing_subscriber::fmt::writer::MakeWriterExt;

use config::{Config, Host, HostKind, Settings, SettingsFile};
use hosts::{Ask, Ssh};

const HOST_EVERY: Duration = Duration::from_secs(5);
const GITHUB_EVERY: Duration = Duration::from_secs(20);

pub struct App {
    pub config: Config,
    pub ssh: Ssh,
    pub settings_file: SettingsFile,
    pub settings: RwLock<Settings>,
    /// Last answer of each host and each repository, by name.
    pub hosts: RwLock<BTreeMap<String, Value>>,
    pub repos: RwLock<BTreeMap<String, Value>>,
    /// Slots paused from this page, (host, slot): asked again while they still listen for a job.
    pub pausing: Mutex<HashSet<(String, String)>>,
    /// Wakes the host pollers early, after an action.
    pub poke: Notify,
}

impl App {
    /// The configured hosts, then those added from the page.
    pub async fn all_hosts(&self) -> Vec<Host> {
        let settings = self.settings.read().await;
        let mut all = self.config.hosts.clone();
        for extra in &settings.extra_hosts {
            if !all.iter().any(|h| h.name == extra.name) {
                all.push(extra.clone());
            }
        }
        all
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The page has no use for whose VM is whose.
fn hide_owners(status: &mut Value) {
    for vm in status["agents"]["vms"].as_array_mut().into_iter().flatten() {
        vm.as_object_mut().map(|vm| vm.remove("owner"));
    }
}

async fn poll_host(app: &App, host: &Host) {
    let probe = app.ssh.probe(host);
    let status = async {
        match host.kind {
            HostKind::Runner => app.ssh.status(host).await.map(Some),
            HostKind::Server => Ok(None),
        }
    };
    let (probe, status) = tokio::join!(probe, status);

    if let Ok(Some(status)) = &status {
        pause_again(app, host, status).await;
    }
    let mut answer = json!({ "checked_at": now() });
    match probe {
        Ok(facts) => {
            answer["online"] = json!(true);
            answer["facts"] = facts;
            match status {
                Ok(Some(mut status)) => {
                    hide_owners(&mut status);
                    answer["runner"] = status;
                    answer["you"] = json!(hosts::own_address(&host.address).await);
                }
                Ok(None) => {}
                Err(e) => answer["error"] = json!(format!("{e:#}")),
            }
        }
        Err(e) => {
            answer["online"] = json!(false);
            answer["error"] = json!(format!("{e:#}"));
        }
    }
    let old = app.hosts.read().await.get(&host.name).cloned();
    let old = old.unwrap_or_default();
    if missed_once(&old, &answer) {
        let why = answer["error"].as_str().unwrap_or_default();
        tracing::info!(host = host.name, "missed one check: {why}");
        let mut kept = old;
        kept["missed"] = json!(true);
        app.hosts.write().await.insert(host.name.clone(), kept);
        return;
    }
    add_speeds(&old, &mut answer);
    add_usage(&old, &mut answer);
    add_vm_usage(&old, &mut answer);
    log_changes(&host.name, &old, &answer);
    app.hosts.write().await.insert(host.name.clone(), answer);
}

/// A machine that was fine and fails one check keeps its last answer; the second failure counts.
fn missed_once(old: &Value, new: &Value) -> bool {
    new["error"].is_string()
        && old["online"] == true
        && old["error"].is_null()
        && old["missed"].is_null()
}

/// Bytes a second since the last answer, by the machine's own clock.
fn speed(old: &Value, new: &Value, bytes: &str) -> Option<f64> {
    let grown = |key| Some(new[key].as_f64()? - old[key].as_f64()?);
    let (time, size) = (grown("clock")?, grown(bytes)?);
    (time >= 0.5 && size >= 0.0).then(|| size / time)
}

/// Samples of CPU and memory use kept for the page's graphs: five minutes.
const HISTORY: usize = 60;

/// Adds `cpu`: samples of [time, all cores, core 0, core 1, ...], in percent, and `mem`, taken at
/// the same times: [time, programs, shared, cache], in kB.
fn add_usage(old: &Value, new: &mut Value) {
    if new["facts"]["ticks"].as_array().is_none_or(Vec::is_empty) {
        return;
    }
    let kept = |key: &str| old["facts"][key].as_array().cloned().unwrap_or_default();
    let (mut history, mut memory) = (kept("cpu"), kept("mem"));
    let (was, is) = (&old["facts"], &new["facts"]);
    let time = |v: &Value| v["clock"].as_f64().unwrap_or(0.0);
    let passed = time(is) - time(was);
    if (0.0..1.0).contains(&passed) && !history.is_empty() {
        // Asked again right after an action: too short to measure, so measure from the older answer.
        let (clock, ticks) = (was["clock"].clone(), was["ticks"].clone());
        new["facts"]["clock"] = clock;
        new["facts"]["ticks"] = ticks;
        new["facts"]["cpu"] = json!(history);
        new["facts"]["mem"] = json!(memory);
        for key in ["net_rx", "net_tx", "net_rx_rate", "net_tx_rate"] {
            new["facts"][key] = was[key].clone();
        }
        return;
    }
    let (Some(before), Some(after)) = (was["ticks"].as_array(), is["ticks"].as_array()) else {
        return;
    };
    if before.len() != after.len() || passed < 0.0 {
        history.clear(); // restarted, or cores came or went
        memory.clear();
    } else {
        history.push(cpu_sample(before, after));
        let extra = history.len().saturating_sub(HISTORY);
        history.drain(..extra);
        memory.push(json!([
            now(),
            is["mem_used_kb"],
            is["mem_shared_kb"],
            is["mem_cache_kb"]
        ]));
        let extra = memory.len().saturating_sub(HISTORY);
        memory.drain(..extra);
    }
    new["facts"]["cpu"] = json!(history);
    new["facts"]["mem"] = json!(memory);
}

/// [now, all, each…] in percent, from two lists of `[busy, all]` ticks.
fn cpu_sample(before: &[Value], after: &[Value]) -> Value {
    let mut sample = vec![json!(now())];
    for (a, b) in before.iter().zip(after) {
        let grown = |i: usize| b[i].as_f64().unwrap_or(0.0) - a[i].as_f64().unwrap_or(0.0);
        let (busy, all) = (grown(0), grown(1));
        let percent = if all > 0.0 {
            (100.0 * busy / all).clamp(0.0, 100.0)
        } else {
            0.0
        };
        sample.push(json!(percent.round() as u8));
    }
    json!(sample)
}

/// Adds `cpu_history` to each VM the console did not make, as a machine's: from the ticks the helper read
/// (`cpu_use`), over the last five minutes.
fn add_vm_usage(old: &Value, new: &mut Value) {
    let before = old["runner"]["others"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for vm in new
        .pointer_mut("/runner/others")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let Some(after) = vm["cpu_use"]["ticks"].as_array().cloned() else {
            continue;
        };
        let was = before.iter().find(|b| b["name"] == vm["name"]);
        let was_use = was.map_or(&Value::Null, |w| &w["cpu_use"]);
        let mut history = was
            .and_then(|w| w["cpu_history"].as_array().cloned())
            .unwrap_or_default();
        let passed = vm["cpu_use"]["clock"].as_f64().unwrap_or(0.0)
            - was_use["clock"].as_f64().unwrap_or(f64::NAN);
        match was_use["ticks"].as_array() {
            // Asked again right after an action: measured from the older answer.
            Some(_) if (0.0..1.0).contains(&passed) && !history.is_empty() => {
                vm["cpu_use"] = was_use.clone();
            }
            Some(ticks) if ticks.len() == after.len() && passed >= 1.0 => {
                history.push(cpu_sample(ticks, &after));
                let extra = history.len().saturating_sub(HISTORY);
                history.drain(..extra);
            }
            _ => history.clear(), // new, started again, or its vCPUs came or went
        }
        vm["cpu_history"] = json!(history);
    }
}

fn add_speeds(old: &Value, new: &mut Value) {
    for (bytes, rate) in [("net_rx", "net_rx_rate"), ("net_tx", "net_tx_rate")] {
        if let Some(now) = speed(&old["facts"], &new["facts"], bytes) {
            new["facts"][rate] = json!(now);
        }
    }
    let (was, is) = (
        old["runner"]["net"].clone(),
        new["runner"]["net"]["clock"].clone(),
    );
    for vm in new
        .pointer_mut("/runner/net/vms")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        vm["clock"] = is.clone();
        let before = was["vms"].as_array().into_iter().flatten();
        let Some(before) = before
            .into_iter()
            .find(|b| b["name"] == vm["name"] && b["ip"] == vm["ip"])
        else {
            continue;
        };
        for (bytes, rate) in [("down", "down_rate"), ("up", "up_rate")] {
            if let Some(now) = speed(before, vm, bytes) {
                vm[rate] = json!(now);
            }
        }
    }
    for copy in ["download", "store"] {
        let was = &old["runner"]["gpu"][copy];
        let is = match new.pointer(&format!("/runner/gpu/{copy}")) {
            Some(is) if is["file"].is_string() && is["file"] == was["file"] => is.clone(),
            _ => continue,
        };
        if let Some(now) = speed(was, &is, "done") {
            // Files grow in bursts: lean on the last few readings.
            let rate = was["rate"].as_f64().map_or(now, |r| 0.6 * r + 0.4 * now);
            new["runner"]["gpu"][copy]["rate"] = json!(rate);
        }
    }
}

/// Problems the page shows as a state rather than as the answer to a click.
fn log_changes(host: &str, old: &Value, new: &Value) {
    if new["error"] != old["error"] {
        match new["error"].as_str() {
            Some(error) => tracing::error!(host, "{error}"),
            None => tracing::info!(host, "answers again"),
        }
    }
    let phase = |v: &Value| {
        v["runner"]["gpu"]["phase"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    let (was, is) = (phase(old), phase(new));
    if is != was && is.starts_with("failed") {
        tracing::error!(host, "GPU switch {is}");
    } else if is != was && !is.is_empty() {
        tracing::info!(host, "GPU switch: {is}");
    }
    let saved = |v: &Value| {
        v["runner"]["gpu"]["store"]["state"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    if saved(new) != saved(old) && saved(new).starts_with("failed") {
        tracing::error!(host, "saving the model to the NAS {}", saved(new));
    } else if saved(new) != saved(old) && !saved(new).is_empty() {
        tracing::info!(host, "model on the NAS: {}", saved(new));
    }
    let lost = |v: &Value| v["runner"]["net"]["in_force"] == false;
    if lost(new) && !lost(old) {
        tracing::error!(host, "the VMs' internet cap is not in force");
    }
    let open = |v: &Value| -> Vec<String> {
        let groups = v["runner"]["access"].as_array().into_iter().flatten();
        let groups = groups.filter(|g| g["in_force"] == false);
        groups
            .filter_map(|g| Some(g["group"].as_str()?.to_owned()))
            .collect()
    };
    let was_open = open(old);
    for group in open(new).iter().filter(|g| !was_open.contains(g)) {
        tracing::error!(host, "the network rules for {group} are not in force");
    }
    let sandbox = |v: &Value| {
        v["runner"]["sandbox"]["phase"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    let (was, is) = (sandbox(old), sandbox(new));
    if is != was && is.starts_with("failed") {
        tracing::error!(host, "sandbox {is}");
    } else if is != was && !is.is_empty() {
        tracing::info!(host, "sandbox: {is}");
    }
    for (i, slot) in new["runner"]["slots"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let before = &old["runner"]["slots"][i]["activity"];
        if slot["activity"] == "error" && *before != slot["activity"] {
            tracing::error!(
                host,
                "runner {} keeps failing: {}",
                slot["name"],
                slot["detail"]
            );
        }
    }
}

/// A slot that was between jobs when it was paused registers once more and then listens. Asking
/// again takes it off GitHub before it gets a job.
async fn pause_again(app: &App, host: &Host, status: &Value) {
    for slot in status["slots"].as_array().into_iter().flatten() {
        let Some(name) = slot["name"].as_str() else {
            continue;
        };
        let key = (host.name.clone(), name.to_owned());
        if !app.pausing.lock().await.contains(&key) {
            continue;
        }
        if slot["drain"] != true || slot["activity"] == "drained" {
            app.pausing.lock().await.remove(&key);
        } else if slot["activity"] == "idle"
            && let Err(e) = app.ssh.helper(host, Ask::Pause(name)).await
        {
            tracing::warn!(host = host.name, slot = name, error = %e, "could not pause again");
        }
    }
}

/// One task a host, so a machine that is off never delays the others.
async fn poll_hosts(app: Arc<App>) {
    let mut running: BTreeMap<String, (Host, tokio::task::JoinHandle<()>)> = BTreeMap::new();
    loop {
        let wanted = app.all_hosts().await;
        let mut gone = Vec::new();
        running.retain(|name, (host, task)| {
            let keep = wanted.contains(host);
            if !keep {
                task.abort();
                gone.push(name.clone());
            }
            keep
        });
        for name in gone {
            app.hosts.write().await.remove(&name);
        }
        for host in wanted {
            let app = Arc::clone(&app);
            running.entry(host.name.clone()).or_insert_with(|| {
                let polled = host.clone();
                let task = tokio::spawn(async move {
                    loop {
                        poll_host(&app, &polled).await;
                        tokio::select! {
                            () = tokio::time::sleep(HOST_EVERY) => {}
                            () = app.poke.notified() => {}
                        }
                    }
                });
                (host, task)
            });
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn poll_github(app: Arc<App>) {
    loop {
        for name in &app.config.repos {
            let mut answer = match github::repo(name).await {
                Ok(v) => v,
                // Keep showing the last good answer, marked with what went wrong.
                Err(e) => {
                    let mut old = app
                        .repos
                        .read()
                        .await
                        .get(name)
                        .cloned()
                        .unwrap_or(json!({}));
                    let error = json!(format!("{e:#}"));
                    if old["error"] != error {
                        tracing::error!("GitHub, {name}: {e:#}");
                    }
                    old["error"] = error;
                    app.repos.write().await.insert(name.clone(), old);
                    continue;
                }
            };
            answer["checked_at"] = json!(now());
            app.repos.write().await.insert(name.clone(), answer);
        }
        tokio::time::sleep(GITHUB_EVERY).await;
    }
}

fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(dir).join("runner-console"));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".config/runner-console"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("deploy") => {
            let to = args.next().context(
                "usage: runner-console deploy <user>@<machine> [<the helper to put there>]",
            )?;
            return deploy::deploy(&to, args.next().map(PathBuf::from));
        }
        Some("version") => {
            println!("{} ({})", common::VERSION, common::CODE);
            return Ok(());
        }
        _ => {}
    }
    let path = match std::env::args_os().nth(1) {
        Some(path) => PathBuf::from(path),
        None => config_dir()?.join("config.toml"),
    };
    // To the terminal and to console.log beside the config file.
    let log = path.with_file_name("console.log");
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("opening {}", log.display()))?;
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::io::stdout.and(std::sync::Mutex::new(log)))
        .init();
    let config = Config::load(&path)?;
    // Beside the config file, so a second config has its own layout.
    let settings_file = SettingsFile(path.with_file_name("settings.json"));
    let settings = settings_file.load()?;
    let listen = config.listen;
    if !listen.ip().is_loopback() {
        tracing::warn!("listening on {listen}: anyone who can reach it can control the runners");
    }
    let app = Arc::new(App {
        config,
        ssh: Ssh::new()?,
        settings_file,
        settings: RwLock::new(settings),
        hosts: RwLock::default(),
        repos: RwLock::default(),
        pausing: Mutex::default(),
        poke: Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    tokio::spawn(poll_hosts(Arc::clone(&app)));
    tokio::spawn(poll_github(Arc::clone(&app)));
    tracing::info!("open http://{listen}");
    axum::serve(listener, web::router(app))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_use_comes_from_two_answers() {
        let answer =
            |clock: f64, ticks: Value| json!({ "facts": { "clock": clock, "ticks": ticks } });
        let mut first = answer(10.0, json!([[10, 100], [10, 50], [0, 50]]));
        add_usage(&Value::Null, &mut first);
        let mut second = answer(15.0, json!([[60, 200], [60, 100], [0, 100]]));
        add_usage(&first, &mut second);
        let sample = second["facts"]["cpu"][0].as_array().expect("numbers");
        assert_eq!(sample[1..], [json!(50), json!(100), json!(0)]);

        // Asked again at once: nothing new, and the next one measures from the older answer.
        let mut again = answer(15.2, json!([[61, 201], [61, 101], [0, 100]]));
        add_usage(&second, &mut again);
        assert_eq!(again["facts"]["cpu"], second["facts"]["cpu"]);
        assert_eq!(again["facts"]["clock"], 15.0);

        let mut restarted = answer(2.0, json!([[1, 2], [1, 1], [0, 1]]));
        add_usage(&again, &mut restarted);
        assert_eq!(restarted["facts"]["cpu"], json!([]));
    }

    #[test]
    fn a_vms_cpu_use_comes_from_two_answers_too() {
        let answer = |clock: f64, ticks: Value| {
            json!({ "runner": { "others": [{ "name": "perf", "cpu": 2, "cpu_use": { "clock": clock, "ticks": ticks } },
                { "name": "off", "status": "Stopped" }] } })
        };
        let history = |a: &Value| a["runner"]["others"][0]["cpu_history"].clone();
        let mut first = answer(10.0, json!([[0, 2000], [0, 1000], [0, 1000]]));
        add_vm_usage(&Value::Null, &mut first);
        assert_eq!(history(&first), json!([]));
        let mut second = answer(15.0, json!([[500, 3000], [500, 1500], [0, 1500]]));
        add_vm_usage(&first, &mut second);
        assert_eq!(
            history(&second)[0].as_array().expect("numbers")[1..],
            [json!(50), json!(100), json!(0)]
        );
        assert!(second["runner"]["others"][1]["cpu_history"].is_null());

        let mut again = answer(15.3, json!([[510, 3030], [510, 1515], [0, 1515]]));
        add_vm_usage(&second, &mut again);
        assert_eq!(history(&again), history(&second));
        assert_eq!(again["runner"]["others"][0]["cpu_use"]["clock"], 15.0);

        // One vCPU less: the old samples don't compare.
        let mut fewer = answer(20.0, json!([[600, 1000], [600, 1000]]));
        add_vm_usage(&again, &mut fewer);
        assert_eq!(history(&fewer), json!([]));
    }

    #[test]
    fn one_missed_check_is_no_alarm() {
        let fine = json!({ "online": true });
        let gone = json!({ "online": false, "error": "no route" });
        assert!(missed_once(&fine, &gone));
        assert!(!missed_once(
            &json!({ "online": true, "missed": true }),
            &gone
        ));
        assert!(!missed_once(&gone, &gone));
        assert!(!missed_once(&Value::Null, &gone)); // never seen: say so at once
        assert!(!missed_once(&fine, &fine));
    }

    #[test]
    fn speeds_come_from_two_answers() {
        let answer = |clock: f64, rx: u64, file: &str, done: u64| {
            json!({ "facts": { "clock": clock, "net_rx": rx, "net_tx": 0 },
                "runner": { "gpu": { "download": { "file": file, "done": done, "clock": clock } } } })
        };
        let old = answer(10.0, 1000, "a", 500);
        let mut new = answer(15.0, 6000, "a", 1500);
        add_speeds(&old, &mut new);
        assert_eq!(new["facts"]["net_rx_rate"], 1000.0);
        assert_eq!(new["runner"]["gpu"]["download"]["rate"], 200.0);

        let vm = |clock: f64, down: u64| json!({ "runner": { "net": { "clock": clock, "vms": [{ "name": "job-a", "ip": "10.0.0.2", "down": down, "up": 0 }] } } });
        let mut first = vm(10.0, 0);
        add_speeds(&Value::Null, &mut first);
        let mut second = vm(12.0, 10_000_000);
        add_speeds(&first, &mut second);
        assert_eq!(second["runner"]["net"]["vms"][0]["down_rate"], 5_000_000.0);

        // A restarted machine or another file has no speed yet.
        let mut new = answer(3.0, 10, "b", 9000);
        add_speeds(&old, &mut new);
        assert!(new["facts"]["net_rx_rate"].is_null());
        assert!(new["runner"]["gpu"]["download"]["rate"].is_null());
        // A machine that went away gains nothing.
        let mut new = json!({ "online": false });
        add_speeds(&old, &mut new);
        assert_eq!(new, json!({ "online": false }));
    }
}
