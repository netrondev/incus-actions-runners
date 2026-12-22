//! VMs for AI sessions, over the Model Context Protocol: JSON-RPC on POST /mcp, a JSON answer to each
//! request, nothing kept between them. It stands behind the page's own guards (web.rs): only names this
//! server is known by, and only with the `x-console` header, which no other web page can send.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::{future::join_all, stream};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::{
    App,
    config::{Host, HostKind},
    hosts::{AgentAct, Ask},
    logins, now,
};

/// Newest first. The messages used here are the same in all of them.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Virtual machines to work in, on the lab's own machines: Ubuntu, root, with build \
tools, rustup (run `rustup default stable` before the first build), the GitHub CLI, the internet and the \
local network. vm_create gives you one, with two secrets that are shown this once and kept nowhere else: a \
private SSH key, to log in as root@agent-NAME.local, and a token, which every other call about that VM \
needs. Save both in files of your own (mode 600), with the VM's name, so you can come back to it. They open \
your VM and no other; never use or ask for another session's. The VM is yours to come back to, like any \
computer: vm_stop it when you stop working, and it is saved, its memory free for others; vm_start brings it \
back with everything in it, on the same name and with the same key, also when it has to move to another \
machine. After two hours without a command or an SSH connection it stops by itself. vm_run works without \
SSH. A VM cannot reach the machine it runs on over the network. vm_delete is for good.";

/// How long making or starting a VM is waited for, before the session is told to ask again.
const WAIT: Duration = Duration::from_secs(90);

pub async fn answer(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        return StatusCode::ACCEPTED.into_response(); // a notification
    };
    let params = message.get("params").cloned().unwrap_or_default();
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": version(params["protocolVersion"].as_str()),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "runner-console", "version": common::VERSION },
            "instructions": INSTRUCTIONS,
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let reply = async move {
                let result = tool_call(&app, &params).await;
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            };
            let accepts = headers.get(header::ACCEPT).and_then(|a| a.to_str().ok());
            if !accepts.is_some_and(|a| a.contains("text/event-stream")) {
                return Json(reply.await).into_response();
            }
            // A command may run for hours, and clients give up on a server that says nothing: as a
            // stream, the answer starts at once and a comment every few seconds keeps it open.
            let events = stream::once(async { Event::default().json_data(reply.await) });
            let alive = KeepAlive::new().interval(Duration::from_secs(10));
            return Sse::new(events).keep_alive(alive).into_response();
        }
        other => {
            let error = json!({ "code": -32601, "message": format!("no method {other:?}") });
            return Json(json!({ "jsonrpc": "2.0", "id": id, "error": error })).into_response();
        }
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

async fn tool_call(app: &App, params: &Value) -> Value {
    let tool = params["name"].as_str().unwrap_or_default();
    let args = match &params["arguments"] {
        Value::Null => json!({}),
        args => args.clone(),
    };
    // The command or file itself stays out of the log: it may hold secrets.
    let vm = args["name"].as_str().unwrap_or_default().to_owned();
    let (blocks, failed) = match call(app, tool, args).await {
        Ok(mut value) => {
            tracing::info!("mcp: {tool} {vm:?}");
            // On its own, so that its lines can be copied as they are.
            let key = value.as_object_mut().and_then(|v| v.remove("private_key"));
            let mut blocks = vec![format!("{value:#}")];
            blocks.extend(key.as_ref().and_then(Value::as_str).map(str::to_owned));
            (blocks, false)
        }
        Err(e) => {
            tracing::error!("mcp: {tool} {vm:?}: {e:#}");
            (vec![format!("{e:#}")], true)
        }
    };
    let blocks: Vec<_> = blocks
        .iter()
        .map(|text| json!({ "type": "text", "text": text }))
        .collect();
    json!({ "content": blocks, "isError": failed })
}

fn version(asked: Option<&str>) -> &'static str {
    VERSIONS
        .into_iter()
        .find(|known| Some(*known) == asked)
        .unwrap_or(VERSIONS[0])
}

fn tools() -> Value {
    let tool = |name: &str, about: &str, properties: Value, required: &[&str]| {
        json!({ "name": name, "description": about,
            "inputSchema": { "type": "object", "properties": properties, "required": required } })
    };
    let name = json!({ "type": "string", "description": "The VM's name" });
    let token = json!({ "type": "string", "description": "The token vm_create gave for it" });
    json!([
        tool(
            "machines",
            "The machines that can host a VM: free memory, what pausing their CI runners would add, and how many VMs it has.",
            json!({}),
            &[]
        ),
        tool(
            "vm_create",
            "Make a VM and wait until it is ready (about a minute; longer when a CI runner has to finish its job first, then follow it with vm_status). The answer has its token, and then its private SSH key: keep both.",
            json!({
                "name": { "type": "string", "description": "Lowercase letters, digits and dashes, at most 31" },
                "purpose": { "type": "string", "description": "What it is for, in a few words: shown to the person whose machines these are" },
                "from": { "type": "string", "description": "One of your own VMs that was saved, to copy with everything in it. Default: a fresh one" },
                "from_token": { "type": "string", "description": "The token of that one" },
                "cpu": { "type": "integer", "minimum": 1, "default": 4 },
                "memory_gb": { "type": "integer", "minimum": 2, "default": 8 },
                "machine": { "type": "string", "description": "Default: the one with most room" },
                "may_pause_runner": { "type": "boolean", "default": true, "description": "When no machine has room: pause a CI runner after its current job, until the VM stops" },
            }),
            &["name", "purpose"],
        ),
        tool(
            "vm_status",
            "Your VM: state, what it is waiting for, how its last save went, and how to log in over SSH.",
            json!({ "name": name, "token": token }),
            &["name", "token"]
        ),
        tool(
            "vm_run",
            "Run a shell command (bash) in a VM, as root, and wait for it. Returns the exit code and the end of its output. Start something that has to go on running with: nohup COMMAND > ~/log 2>&1 &",
            json!({
                "name": name,
                "token": token,
                "command": { "type": "string" },
                "cwd": { "type": "string", "default": "/root" },
                "timeout_s": { "type": "integer", "minimum": 1, "maximum": 14400, "default": 600 },
            }),
            &["name", "token", "command"],
        ),
        tool(
            "vm_write",
            "Write a text file in a VM, up to about 60 KB. For more, copy over SSH (see vm_status).",
            json!({ "name": name, "token": token, "path": { "type": "string", "description": "The whole path, like /root/app/src/main.rs" }, "content": { "type": "string" } }),
            &["name", "token", "path", "content"],
        ),
        tool(
            "vm_start",
            "Bring back a VM that was stopped, here or from the NAS, and wait until it is ready: seconds where it was, a few minutes on another machine.",
            json!({ "name": name, "token": token }),
            &["name", "token"]
        ),
        tool(
            "vm_stop",
            "Stop a VM and save all of it on the NAS. vm_start brings it back.",
            json!({ "name": name, "token": token }),
            &["name", "token"]
        ),
        tool(
            "vm_save",
            "Save all of a VM on the NAS as it is now, in the background; it goes on running. vm_stop does this too.",
            json!({ "name": name, "token": token }),
            &["name", "token"]
        ),
        tool(
            "vm_delete",
            "Delete a VM for good, with what was saved of it.",
            json!({ "name": name, "token": token }),
            &["name", "token"]
        ),
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    purpose: String,
    from: Option<String>,
    from_token: Option<String>,
    #[serde(default = "four")]
    cpu: u32,
    #[serde(default = "eight")]
    memory_gb: i64,
    machine: Option<String>,
    #[serde(default = "yes")]
    may_pause_runner: bool,
}
fn four() -> u32 {
    4
}
fn eight() -> i64 {
    8
}
fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
    token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    name: String,
    token: String,
    command: String,
    #[serde(default = "home")]
    cwd: String,
    #[serde(default = "ten_minutes")]
    timeout_s: u64,
}
fn home() -> String {
    "/root".into()
}
fn ten_minutes() -> u64 {
    600
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    name: String,
    token: String,
    path: String,
    content: String,
}

fn read<T: DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("the arguments are not right")
}

async fn call(app: &App, tool: &str, args: Value) -> Result<Value> {
    match tool {
        "machines" => Ok(json!(
            look(app)
                .await
                .iter()
                .map(Machine::shown)
                .collect::<Vec<_>>()
        )),
        "vm_create" => create(app, read(args)?).await,
        "vm_status" => {
            let mine = Mine::of(read(args)?);
            let machines = look(app).await;
            let (machine, vm) = find(&machines, &mine)?;
            Ok(machine.vm_shown(vm))
        }
        "vm_run" => {
            let run: Run = read(args)?;
            if !(1..=14400).contains(&run.timeout_s) {
                bail!("timeout_s is from 1 to 14400");
            }
            let mine = Mine::of(Named {
                name: run.name,
                token: run.token,
            });
            in_vm(app, &mine, &run.command, &run.cwd, run.timeout_s).await
        }
        "vm_write" => {
            let file: Write = read(args)?;
            let command = write_command(&file.path, &file.content)?;
            let mine = Mine::of(Named {
                name: file.name,
                token: file.token,
            });
            let done = in_vm(app, &mine, &command, "/", 60).await?;
            if done["exit"] != 0 {
                bail!(
                    "could not write it: {}",
                    done["stderr"].as_str().unwrap_or_default()
                );
            }
            Ok(json!({ "written": file.path, "bytes": file.content.len() }))
        }
        "vm_start" => start(app, &Mine::of(read(args)?)).await,
        "vm_stop" => at_home(app, AgentAct::Stop, &Mine::of(read(args)?)).await,
        "vm_save" => at_home(app, AgentAct::Save, &Mine::of(read(args)?)).await,
        "vm_delete" => delete(app, &Mine::of(read(args)?)).await,
        _ => bail!("there is no tool named {tool:?}"),
    }
}

/// A VM, and who says it is theirs. The machines check that again, with every request.
struct Mine {
    name: String,
    owner: String,
}

impl Mine {
    fn of(named: Named) -> Self {
        Self {
            owner: logins::owner(&named.token),
            name: named.name,
        }
    }
    fn is(&self, vm: &Value) -> bool {
        vm["name"] == self.name.as_str()
            && (vm["owner"] == self.owner.as_str() || vm["state"] == "failed")
    }
    fn ask(&self, act: AgentAct) -> Ask<'_> {
        Ask::Agent(act, &self.name, Some(&self.owner))
    }
}

/// A runner host as the last check found it.
struct Machine {
    host: Host,
    agents: Value,
}

impl Machine {
    fn number(&self, key: &str) -> i64 {
        self.agents[key].as_i64().unwrap_or(0)
    }
    fn vms(&self) -> &[Value] {
        self.agents["vms"].as_array().map_or(&[], Vec::as_slice)
    }
    fn shown(&self) -> Value {
        json!({
            "machine": self.host.name,
            "free_gb": self.number("room"),
            "more_by_pausing_runners_gb": self.number("pausable"),
            "vms": self.vms().len(),
        })
    }
    fn vm_shown(&self, vm: &Value) -> Value {
        let name = vm["name"].as_str().unwrap_or_default();
        let mut shown = json!({
            "name": name, "machine": self.host.name, "state": vm["state"], "phase": vm["phase"],
            "purpose": vm["made_by"], "cpu": vm["cpu"], "memory_gb": vm["memory"],
            "saved": saved_at(vm), "unsaved_work": vm["unsaved"], "last_save": vm["save"],
        });
        if let Some(used) = vm["used"].as_u64().filter(|u| *u > 0) {
            shown["idle_minutes"] = json!(now().saturating_sub(used) / 60);
        }
        if vm["state"] == "running" {
            shown["ssh"] = logins::ssh(vm);
        }
        shown
    }
}

async fn runner_hosts(app: &App) -> Vec<Host> {
    let mut hosts = app.all_hosts().await;
    hosts.retain(|h| h.kind == HostKind::Runner);
    hosts
}

/// Asks every runner host now; one that doesn't answer is left out.
async fn look(app: &App) -> Vec<Machine> {
    let asked = runner_hosts(app).await.into_iter().map(|host| async move {
        let status = app.ssh.status(&host).await.ok()?;
        let agents = status["agents"].clone();
        agents.is_object().then_some(Machine { host, agents })
    });
    let mut machines = Vec::new();
    for machine in join_all(asked).await {
        machines.extend(machine);
    }
    machines
}

/// Every copy of a VM, the one to use first: one that is in use, else the one saved last. (A machine
/// that was away may still have an older copy.)
fn copies<'a>(machines: &'a [Machine], mine: &Mine) -> Vec<(&'a Machine, &'a Value)> {
    let all = machines
        .iter()
        .flat_map(|m| m.vms().iter().map(move |vm| (m, vm)));
    let mut all: Vec<_> = all.filter(|(_, vm)| mine.is(vm)).collect();
    let used = |vm: &Value| vm["state"] == "running" || vm["state"] == "busy";
    all.sort_by_key(|(_, vm)| std::cmp::Reverse((used(vm), vm["saved"].as_u64())));
    all
}

fn find<'a>(machines: &'a [Machine], mine: &Mine) -> Result<(&'a Machine, &'a Value)> {
    let first = copies(machines, mine).into_iter().next();
    first.ok_or_else(|| anyhow!("no VM named {:?} that this token opens is on a machine that answers now; if it was stopped, vm_start brings it back", mine.name))
}

async fn host_of(app: &App, mine: &Mine) -> Result<Host> {
    // The page's last answers first: a command shouldn't wait for every machine.
    let known = {
        let hosts = app.hosts.read().await;
        let has = |v: &Value| {
            let vms = v["runner"]["agents"]["vms"].as_array();
            let running = |vm: &Value| vm["name"] == mine.name.as_str() && vm["state"] == "running";
            vms.is_some_and(|vms| vms.iter().any(running))
        };
        hosts
            .iter()
            .find(|(_, v)| v["online"] == true && has(v))
            .map(|(h, _)| h.clone())
    };
    if let Some(known) = known
        && let Some(host) = app.all_hosts().await.into_iter().find(|h| h.name == known)
    {
        return Ok(host);
    }
    let machines = look(app).await;
    find(&machines, mine).map(|(m, _)| m.host.clone())
}

async fn ask(app: &App, host: &Host, ask: Ask<'_>) -> Result<Value> {
    let result = app.ssh.helper(host, ask).await;
    app.poke.notify_waiters();
    let out = result?;
    Ok(json!({ "machine": host.name, "message": out.lines().last().unwrap_or("done") }))
}

/// Where it is, or else on any machine that has room: that brings it from the NAS.
async fn start(app: &App, mine: &Mine) -> Result<Value> {
    let machines = look(app).await;
    let copies = copies(&machines, mine);
    if let Some((at, vm)) = copies.first()
        && (vm["state"] == "running" || vm["state"] == "busy")
    {
        return ready(app, &at.host, mine).await;
    }
    let mut to_try: Vec<_> = copies.iter().map(|(m, _)| *m).collect();
    // Work that was never saved is only there.
    if !copies.iter().any(|(_, vm)| vm["unsaved"] == true) {
        let mut others: Vec<_> = machines
            .iter()
            .filter(|m| copies.iter().all(|(c, _)| c.host.name != m.host.name))
            .collect();
        others.sort_by_key(|m| std::cmp::Reverse((m.number("room"), m.number("pausable"))));
        to_try.extend(others);
    }
    let mut why = Vec::new();
    for machine in to_try {
        match ask(app, &machine.host, mine.ask(AgentAct::Start)).await {
            Ok(_) => return ready(app, &machine.host, mine).await,
            Err(e) => why.push(format!("{}: {e:#}", machine.host.name)),
        }
    }
    bail!("no machine can start {}: {}", mine.name, why.join("; "))
}

/// On the machine that has it.
async fn at_home(app: &App, act: AgentAct, mine: &Mine) -> Result<Value> {
    let host = host_of(app, mine).await?;
    ask(app, &host, mine.ask(act)).await
}

async fn delete(app: &App, mine: &Mine) -> Result<Value> {
    let machines = look(app).await;
    let mut hosts: Vec<_> = copies(&machines, mine)
        .into_iter()
        .map(|(m, _)| &m.host)
        .collect();
    if hosts.is_empty() {
        hosts.extend(machines.first().map(|m| &m.host)); // any can delete what is on the NAS
    }
    let mut done = Err(anyhow!("no runner host with the helper answers"));
    for host in hosts {
        done = Ok(ask(app, host, mine.ask(AgentAct::Delete)).await?);
    }
    done
}

async fn in_vm(app: &App, mine: &Mine, command: &str, cwd: &str, limit: u64) -> Result<Value> {
    let host = host_of(app, mine).await?;
    let spec = serde_json::to_vec(&json!({ "command": command, "cwd": cwd, "timeout": limit }))?;
    app.ssh
        .agent_run(
            &host,
            &mine.name,
            &mine.owner,
            &spec,
            Duration::from_secs(limit),
        )
        .await
}

fn write_command(path: &str, content: &str) -> Result<String> {
    if !path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\0')
        || content.contains('\0')
    {
        bail!("give the file's whole path, from /, and text without null bytes");
    }
    let quote = |text: &str| format!("'{}'", text.replace('\'', r"'\''"));
    let path = quote(path);
    let command = format!(
        "mkdir -p -- \"$(dirname -- {path})\" && printf %s {} > {path}",
        quote(content)
    );
    if command.len() > 100_000 {
        bail!("that is too long for vm_write; copy it over SSH (see vm_status)");
    }
    Ok(command)
}

fn saved_at(vm: &Value) -> Value {
    let ago = vm["saved"].as_u64().map(|t| now().saturating_sub(t) / 60);
    ago.map_or(json!("never"), |minutes| {
        json!(format!("{minutes} minutes ago"))
    })
}

/// Where a new VM goes: where it fits, best without pausing a runner.
fn choose<'a>(machines: &'a [Machine], wish: &Create) -> Result<&'a Machine> {
    for machine in machines {
        for vm in machine.vms().iter().filter(|vm| vm["state"] != "failed") {
            if vm["name"] == *wish.name {
                bail!(
                    "the name {} is taken: vm_start it if it is yours, or take another name",
                    wish.name
                );
            }
        }
    }
    if let Some(name) = &wish.machine {
        let names = || {
            machines
                .iter()
                .map(|m| m.host.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let named = machines.iter().find(|m| m.host.name == *name);
        return named.ok_or_else(|| anyhow!("no machine {name:?} answers; these do: {}", names()));
    }
    let best = |pausing: bool| {
        let more = |m: &Machine| if pausing { m.number("pausable") } else { 0 };
        let able = machines
            .iter()
            .filter(|m| m.number("room") + more(m) >= wish.memory_gb);
        able.max_by_key(|m| m.number("room"))
    };
    best(false)
        .or_else(|| best(wish.may_pause_runner))
        .ok_or_else(|| {
            let rooms = machines.iter().map(|m| {
                format!(
                    "{} has {} GB, and {} GB more with its runners paused",
                    m.host.name,
                    m.number("room"),
                    m.number("pausable")
                )
            });
            anyhow!(
                "no machine has {} GB free for it: {}",
                wish.memory_gb,
                rooms.collect::<Vec<_>>().join("; ")
            )
        })
}

async fn create(app: &App, wish: Create) -> Result<Value> {
    let machines = look(app).await;
    if machines.is_empty() {
        bail!("no runner host with the helper answers");
    }
    let host = choose(&machines, &wish)?.host.clone();
    let purpose: String = wish
        .purpose
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let token = logins::token()?;
    let key = logins::key(app.ssh.private_dir(), &wish.name).await?;
    let spec = json!({
        "name": wish.name, "cpu": wish.cpu, "memory": wish.memory_gb, "made_by": purpose, "ssh_key": key.public,
        "owner": logins::owner(&token), "from": wish.from, "from_owner": wish.from_token.as_deref().map(logins::owner),
        "may_pause": wish.may_pause_runner,
    });
    ask(app, &host, Ask::AgentCreate(serde_json::to_vec(&spec)?)).await?;
    let mine = Mine::of(Named {
        name: wish.name,
        token: token.clone(),
    });
    let mut made = ready(app, &host, &mine).await?;
    made["token"] = json!(token);
    made["private_key"] = json!(key.private);
    Ok(made)
}

/// Waits a while for a VM that is being made or started.
async fn ready(app: &App, host: &Host, mine: &Mine) -> Result<Value> {
    let until = Instant::now() + WAIT;
    loop {
        sleep(Duration::from_secs(3)).await;
        let status = app.ssh.status(host).await;
        let late = Instant::now() >= until;
        let status = match status {
            Ok(status) => status,
            Err(_) if !late => continue,
            // It is being made all the same, and whoever asked needs its key.
            Err(e) => {
                return Ok(
                    json!({ "name": mine.name, "machine": host.name, "note": format!("{} does not answer now ({e:#}); ask vm_status in a minute", host.name) }),
                );
            }
        };
        let machine = Machine {
            host: host.clone(),
            agents: status["agents"].clone(),
        };
        let machine = [machine];
        let (at, vm) = find(&machine, mine)?;
        let phase = vm["phase"].as_str().unwrap_or_default();
        if phase.starts_with("failed") {
            bail!("{} on {}: {phase}", mine.name, host.name);
        }
        let mut shown = at.vm_shown(vm);
        if vm["state"] == "running" && phase == "ready" {
            app.poke.notify_waiters();
            return Ok(shown);
        }
        if late {
            shown["note"] = json!("not ready yet; ask vm_status again in a minute");
            return Ok(shown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, agents: Value) -> Machine {
        let host = json!({ "name": name, "address": name, "user": "you", "kind": "runner" });
        let host = serde_json::from_value(host).expect("a host");
        Machine { host, agents }
    }
    fn wish(more: Value) -> Create {
        let mut all = json!({ "name": "fix", "purpose": "a test" });
        for (key, value) in more.as_object().expect("an object") {
            all[key] = value.clone();
        }
        read(all).expect("a wish")
    }
    fn goes_to(machines: &[Machine], more: Value) -> String {
        choose(machines, &wish(more)).map_or_else(|e| e.to_string(), |m| m.host.name.clone())
    }

    #[test]
    fn a_vm_goes_where_there_is_room() {
        let all = [
            machine("a", json!({ "room": 10, "pausable": 50, "vms": [] })),
            machine("b", json!({ "room": 20, "pausable": 0, "vms": [] })),
        ];
        assert_eq!(goes_to(&all, json!({})), "b");
        assert_eq!(goes_to(&all, json!({ "memory_gb": 40 })), "a");
        assert_eq!(goes_to(&all, json!({ "machine": "a" })), "a");
        assert!(goes_to(&all, json!({ "machine": "c" })).contains("these do: a, b"));
        let refused = goes_to(&all, json!({ "memory_gb": 40, "may_pause_runner": false }));
        assert!(refused.contains("no machine has 40 GB"), "{refused}");
    }

    fn mine(token: &str) -> Mine {
        Mine::of(Named {
            name: "fix".into(),
            token: token.into(),
        })
    }
    fn copy(state: &str, saved: Option<u32>) -> Value {
        json!({ "room": 90, "vms": [{ "name": "fix", "state": state, "saved": saved, "owner": logins::owner("T") }] })
    }

    #[test]
    fn the_copy_in_use_is_the_one_meant() {
        let at = |machines: &[Machine]| {
            find(machines, &mine("T"))
                .map(|(m, _)| m.host.name.clone())
                .expect("one")
        };
        let old_and_new = [
            machine("a", copy("stopped", Some(10))),
            machine("b", copy("stopped", Some(20))),
        ];
        assert_eq!(at(&old_and_new), "b");
        assert_eq!(
            at(&[
                machine("a", copy("running", Some(10))),
                machine("b", copy("stopped", Some(20)))
            ]),
            "a"
        );
        assert_eq!(
            at(&[
                machine("a", copy("stopped", Some(10))),
                machine("b", copy("running", None))
            ]),
            "b"
        );
        assert!(goes_to(&old_and_new, json!({})).contains("is taken"));
        assert_eq!(goes_to(&old_and_new, json!({ "name": "other" })), "b");
    }

    #[test]
    fn a_vm_is_only_there_for_its_own_token() {
        let all = [machine("a", copy("running", None))];
        assert!(find(&all, &mine("T")).is_ok());
        assert!(find(&all, &mine("other")).is_err() && find(&all, &mine("")).is_err());
        let listed = all[0].shown().to_string();
        assert!(
            !listed.contains("fix")
                && !all[0]
                    .vm_shown(&all[0].vms()[0])
                    .to_string()
                    .contains(&logins::owner("T"))
        );
        let tools = tools();
        for tool in tools
            .as_array()
            .expect("a list")
            .iter()
            .filter(|t| !matches!(t["name"].as_str(), Some("machines" | "vm_create")))
        {
            assert!(
                tool["inputSchema"]["required"]
                    .as_array()
                    .expect("a list")
                    .contains(&json!("token")),
                "{}",
                tool["name"]
            );
        }
    }

    #[test]
    fn a_written_file_cannot_carry_shell() {
        let command = write_command("/root/a b/it's", "x'; rm -rf / #\n$(id)").expect("a command");
        assert!(
            command.ends_with(
                r"printf %s 'x'\''; rm -rf / #
$(id)' > '/root/a b/it'\''s'"
            ),
            "{command}"
        );
        assert!(write_command("root/x", "").is_err());
        assert!(write_command("/x", &"y".repeat(100_000)).is_err());
    }

    #[test]
    fn a_session_gets_a_version_it_can_speak() {
        assert_eq!(version(Some("2025-03-26")), "2025-03-26");
        assert_eq!(version(Some("2099-01-01")), VERSIONS[0]);
    }

    #[test]
    fn every_tool_is_answered() {
        let listed = tools();
        let known = include_str!("mcp.rs");
        for tool in listed.as_array().expect("a list") {
            let name = tool["name"].as_str().expect("a name");
            assert!(
                known.contains(&format!("\"{name}\" =>")),
                "{name} is listed but not answered"
            );
        }
    }
}
