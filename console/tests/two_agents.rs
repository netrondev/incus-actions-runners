//! Two AI sessions on real machines, through a console that runs: each gets a VM over MCP, works in it as
//! root over SSH, gives it back, and returns to it with the key it was given the first time. Neither gets
//! into the other's. It takes as long as their work does, so it only runs when asked:
//!
//!     CONSOLE=127.0.0.1:7070 cargo test --release -p runner-console --test two_agents -- --ignored --nocapture
//!
//! WORK_ONE and WORK_TWO are what they do (bash, as root, in the home folder), twice: before and after the
//! VM was given back. CPU and MEMORY_GB are the size of each VM, MACHINE is where, if you want to choose.

use std::{
    env, fs,
    io::{Read, Write},
    net::TcpStream,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::Instant,
};

use serde_json::{Value, json};

/// What to do when nothing else is asked for: a small Rust project, built and tested.
const WORK: &str = "rustup default stable && { [ -d app ] || cargo new --lib app; } && cd app && cargo build --release && cargo test --release";

fn set(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// What an MCP client does: JSON-RPC to /mcp.
fn rpc(method: &str, params: &Value) -> Value {
    let console = set("CONSOLE", "127.0.0.1:7070");
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let mut to = TcpStream::connect(&console).expect("the console");
    let length = body.len();
    write!(to, "POST /mcp HTTP/1.0\r\nHost: {console}\r\nContent-Type: application/json\r\nX-Console: 1\r\nContent-Length: {length}\r\n\r\n{body}").expect("sent");
    let mut answer = String::new();
    to.read_to_string(&mut answer).expect("an answer");
    let (head, body) = answer.split_once("\r\n\r\n").expect("HTTP");
    let mut answer: Value =
        serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {head}\n{body}"));
    answer["result"].take()
}

/// A tool's answer, and the block after it if there is one; or why it refused.
fn call(tool: &str, args: &Value) -> Result<(Value, Option<String>), String> {
    let result = rpc("tools/call", &json!({ "name": tool, "arguments": args }));
    let text = |n: usize| result["content"][n]["text"].as_str().map(str::to_owned);
    let first = text(0).expect("an answer");
    if result["isError"] == true {
        return Err(first);
    }
    Ok((serde_json::from_str(&first).expect("JSON"), text(1)))
}

/// A session, with what it was given once.
struct Agent {
    vm: String,
    token: String,
    dir: PathBuf,
    said: Instant,
}

impl Agent {
    fn says(&self, what: &str) {
        println!("[{:4}s] {}: {what}", self.said.elapsed().as_secs(), self.vm);
    }

    fn asks_for(vm: &str) -> Self {
        let said = Instant::now();
        let mut wish = json!({
            "name": vm, "purpose": "a test of the runner console",
            "cpu": set("CPU", "4").parse::<u32>().expect("a number"),
            "memory_gb": set("MEMORY_GB", "8").parse::<u32>().expect("a number"),
        });
        if let Ok(machine) = env::var("MACHINE") {
            wish["machine"] = json!(machine);
        }
        let (made, key) = call("vm_create", &wish).unwrap_or_else(|e| panic!("{vm}: {e}"));
        let dir = env::temp_dir().join(format!("two-agents-{}-{vm}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("a folder");
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("key"))
            .expect("a file");
        file.write_all(key.expect("a private key").as_bytes())
            .expect("written");
        let agent = Self {
            vm: vm.into(),
            token: made["token"].as_str().expect("a token").into(),
            dir,
            said,
        };
        agent.notes_host_key(&made);
        agent.says("has its VM");
        agent
    }

    fn notes_host_key(&self, vm: &Value) {
        let known = vm["ssh"]["known_hosts"]
            .as_str()
            .unwrap_or_else(|| panic!("no way in: {vm:#}"));
        fs::write(self.dir.join("known_hosts"), format!("{known}\n")).expect("written");
    }

    fn says_to(&self, tool: &str) -> Result<Value, String> {
        call(tool, &json!({ "name": self.vm, "token": self.token })).map(|(answer, _)| answer)
    }

    /// Over SSH, to its own VM or another one, with only the key in `with` and no password.
    fn ssh(&self, to: &Self, with: &Path, command: &str) -> Output {
        let option = |name: &str, value: &str| [String::from("-o"), format!("{name}={value}")];
        let known = to.dir.join("known_hosts");
        Command::new("ssh")
            .args(["-F", "none", "-i"])
            .arg(with)
            .args(option("IdentitiesOnly", "yes"))
            .args(option("IdentityAgent", "none"))
            .args(option("BatchMode", "yes"))
            .args(option("StrictHostKeyChecking", "yes"))
            .args(option("UserKnownHostsFile", &known.display().to_string()))
            .args(option("ServerAliveInterval", "15"))
            .args([format!("root@agent-{}.local", to.vm), command.to_owned()])
            .stdin(Stdio::null())
            .output()
            .expect("ssh")
    }

    fn logs_in_and_runs(&self, command: &str) -> String {
        let done = self.ssh(self, &self.dir.join("key"), command);
        let (out, err) = (
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr),
        );
        let end = |text: &str| {
            text.lines()
                .rev()
                .take(30)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            done.status.success(),
            "{}: {}\n{}\n{}",
            self.vm,
            done.status,
            end(&out),
            end(&err)
        );
        out.into_owned()
    }

    fn works(&self, work: &str) {
        let since = Instant::now();
        let out = self.logs_in_and_runs(&format!("set -eo pipefail; {work}"));
        let last = out
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or_default();
        self.says(&format!(
            "its work took {}s and ended with: {last}",
            since.elapsed().as_secs()
        ));
    }

    /// Everything that would be a way into the other's VM.
    fn cannot_get_into(&self, other: &Self) {
        let refused = self.ssh(other, &self.dir.join("key"), "true");
        let why = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success() && why.contains("Permission denied (publickey)"),
            "{why}"
        );
        // From inside its own VM, where the lab's network is open to it.
        let inside = format!(
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=no root@agent-{}.local true 2>&1; true",
            other.vm
        );
        let why = self.logs_in_and_runs(&inside);
        assert!(why.contains("Permission denied (publickey)"), "{why}");

        for token in [self.token.as_str(), "", "0"] {
            let more = |mut args: Value| {
                args["name"] = json!(other.vm);
                args["token"] = json!(token);
                args
            };
            let mut tries: Vec<_> = ["vm_status", "vm_start", "vm_stop", "vm_save", "vm_delete"]
                .map(|t| (t, more(json!({}))))
                .into();
            tries.push((
                "vm_run",
                more(json!({ "command": "cat /root/.ssh/authorized_keys" })),
            ));
            tries.push((
                "vm_write",
                more(json!({ "path": "/root/.ssh/authorized_keys", "content": "x" })),
            ));
            tries.push(("vm_create", json!({ "name": "copy-of-it", "purpose": "a test", "from": other.vm, "from_token": token })));
            tries.push((
                "vm_create",
                json!({ "name": other.vm, "purpose": "a test" }),
            ));
            for (tool, args) in tries {
                let got = call(tool, &args);
                assert!(
                    got.is_err(),
                    "{} got this from {tool} on {}: {got:?}",
                    self.vm,
                    other.vm
                );
            }
        }
        assert!(
            call("vm_run", &json!({ "name": other.vm, "command": "true" })).is_err(),
            "without a token"
        );
        let listed = rpc(
            "tools/call",
            &json!({ "name": "machines", "arguments": {} }),
        )
        .to_string();
        assert!(!listed.contains(&other.vm), "{listed}");
        self.says(&format!("cannot get into {}", other.vm));
    }

    fn gives_it_back(&self) {
        self.says_to("vm_stop").expect("stopped");
        let gone = self.ssh(self, &self.dir.join("key"), "true");
        assert!(!gone.status.success(), "it still answers");
        self.says("gave it back");
    }

    /// With the same name, key and host key: nothing new is noted here.
    fn returns(&self) {
        let back = self
            .says_to("vm_start")
            .unwrap_or_else(|e| panic!("{}: {e}", self.vm));
        assert_eq!(back["state"], "running", "{back:#}");
        assert!(!back.to_string().contains("PRIVATE KEY") && back["token"].is_null());
        assert_eq!(self.logs_in_and_runs("cat note").trim(), self.vm);
        self.says(&format!("is back, on {}", back["machine"]));
    }
}

#[test]
#[ignore = "makes VMs on real machines"]
fn two_agents_work_return_and_stay_apart() {
    let hello = rpc(
        "initialize",
        &json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
    );
    assert_eq!(hello["serverInfo"]["version"], common::VERSION);
    let id = std::process::id();
    let names = [format!("one-{id}"), format!("two-{id}")];
    let work = [set("WORK_ONE", WORK), set("WORK_TWO", WORK)];
    let agents: Vec<_> = thread::scope(|s| {
        let asked: Vec<_> = names
            .iter()
            .map(|name| s.spawn(|| Agent::asks_for(name)))
            .collect();
        asked.into_iter().map(|a| a.join().expect("a VM")).collect()
    });
    let (one, two) = (&agents[0], &agents[1]);
    assert_ne!(
        fs::read(one.dir.join("key")).expect("a key"),
        fs::read(two.dir.join("key")).expect("a key")
    );
    let each = |what: &(dyn Fn(&Agent, &str) + Sync)| {
        thread::scope(|s| {
            for (agent, work) in agents.iter().zip(&work) {
                s.spawn(move || what(agent, work));
            }
        });
    };
    each(&|agent, _| {
        agent.logs_in_and_runs("echo $(hostname) | sed 's/^agent-//' > note");
    });
    one.cannot_get_into(two);
    two.cannot_get_into(one);
    each(&|agent, work| {
        agent.works(work);
        agent.gives_it_back();
        agent.returns();
        agent.works(work);
    });
    one.cannot_get_into(two);
    two.cannot_get_into(one);
    each(&|agent, _| {
        agent.says_to("vm_delete").expect("deleted");
        assert!(
            agent.says_to("vm_start").is_err(),
            "it came back after it was deleted"
        );
        fs::remove_dir_all(&agent.dir).expect("removed");
        agent.says("deleted it");
    });
}
