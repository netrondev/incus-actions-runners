// What VMs may reach, and the sandbox.
import { Radio, RadioGroup, RadioIndicator } from "@ui-sdk/react/radio";
import { Ban, Bot, Check, Copy, Eraser, FlaskConical, Globe, Gpu as GpuIcon, Laptop, LoaderCircle, Network, Play, Plus, Save, ScrollText, Server, ShieldAlert, ShieldCheck, Square, Terminal, Trash2, TriangleAlert, Workflow, X, type LucideIcon } from "lucide-react";
import { useRef, useState } from "react";
import { type Access, type Agent, type Host, type Place, type Runner } from "./api";
import type { Actions, Body } from "./panels";
import { Plate, Since, Window, type Tone } from "./parts";

const GROUP: Record<Access["group"], { name: string; whose: string; icon: LucideIcon }> = {
  jobs: { name: "Runner jobs", whose: "runner jobs", icon: Workflow },
  gpu: { name: "GPU VM", whose: "GPU VM", icon: GpuIcon },
  sandbox: { name: "Sandbox", whose: "sandbox", icon: FlaskConical },
};
export type Group = Access["group"];

const isSite = (to: string) => /[a-z]/i.test(to);
const isPrivate = (to: string) => /^(10\.|192\.168\.|169\.254\.|172\.(1[6-9]|2\d|3[01])\.|100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.)/.test(to);
const show = (p: Place) => `${p.to}${p.port ? `:${p.port}` : ""}${p.proto === "udp" ? "/udp" : ""}`;
const same = (a: Place, b: Place) => show(a) === show(b);

/** "https://github.com/x", "192.168.1.5:8080", "10.0.0.0/8:53/udp" as a place, or what is wrong with it. */
export function parsePlace(text: string, mode: Access["mode"]): Place | string {
  const raw = text.trim().toLowerCase();
  const url = raw.match(/^(https?):\/\/([^/?#]+)/);
  const bare = url ? url[2] : raw;
  if (!bare) return "Type an address or a site.";
  if (isSite(bare.replace(/\/(tcp|udp)$/, ""))) {
    const [, name, port] = bare.match(/^([^/:]+)(?::(\d+))?(?:\/.*)?$/) ?? [];
    if (!name || !/^(\*\.)?([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+[a-z][a-z0-9-]*[a-z0-9]$/.test(name)) return `“${bare}” is not a site, such as github.com or *.github.com.`;
    if (port && port !== "80" && port !== "443") return "Sites work on ports 80 and 443. For another port, type the machine’s address.";
    if (mode === "internet") return "Sites are already allowed. Here you list addresses on your own network.";
    return { to: name, port: "", proto: "" };
  }
  const m = bare.match(/^(\d+\.\d+\.\d+\.\d+(?:\/\d+)?)(?::([\d,-]+))?(?:\/(tcp|udp))?$/);
  if (!m || m[1].split("/")[0].split(".").some((n) => Number(n) > 255) || Number(m[1].split("/")[1] ?? 32) > 32) return `“${bare}” is not an address. Write it like 192.168.1.20:8080.`;
  if (mode === "internet" && !isPrivate(m[1])) return "That address is on the internet, which is already allowed.";
  const port = m[2] ?? (url ? (url[1] === "https" ? "443" : "80") : "");
  if (m[3] && !port) return `Add a port before /${m[3]}.`;
  if (port.split(",").some((p) => !/^\d+(-\d+)?$/.test(p) || p.split("-").some((n) => Number(n) < 1 || Number(n) > 65535))) return "Ports go from 1 to 65535, like 8080 or 8000-8010.";
  return { to: m[1], port, proto: port ? ((m[3] as Place["proto"]) ?? "tcp") : "" };
}

const list = (places: Place[], you?: string | null) => places.map((p, i) => <span key={show(p)} className="place">{show(p)}{p.to === you && <span className="soft"> (this PC)</span>}{i < places.length - 1 && ", "}</span>);

/** One group of VMs: what it reaches on the internet, and on the local network. */
function Reach({ of: a, you }: { of: Access; you?: string | null }) {
  const lan = a.allow.filter((p) => !isSite(p.to) && isPrivate(p.to));
  const net = a.allow.filter((p) => !lan.includes(p));
  const shut = <><Ban className="mark" /> <span className="soft">Blocked</span></>;
  return <dl className="reach">
    <div><dt><Globe />Internet</dt><dd>{a.mode === "internet" ? <><Check className="mark ok" strokeWidth={2.5} /> All of it</> : net.length ? <>Only {list(net)}</> : shut}</dd></div>
    <div><dt><Network />Your network</dt><dd>{lan.length ? <>Only {list(lan, you)}</> : shut}</dd></div>
  </dl>;
}

export function AccessRow({ host, of: a, act, label }: { host: Host; of: Access; act: Actions; label?: string }) {
  const g = GROUP[a.group];
  const key = `${host.name}/${a.group} network`;
  const doing = act.doing(key);
  const refused = a.refused.filter((site) => !a.allow.some((p) => p.to === site || (p.to.startsWith("*.") && site.endsWith(p.to.slice(1)))));
  return (
    <li className="top access">
      <div className="what">
        <div className="line"><b>{label ? <Server className="soft" /> : <g.icon className="soft" />}{label ?? g.name}</b>{label && <span className="tag"><g.icon />{g.name}</span>}
          {a.in_force === false && <Plate is={["alert", "Not in force", ShieldAlert]} />}</div>
        {a.in_force === false && <div className="problem">The machine is not set up as shown. Click Change, then Apply, to set it again.</div>}
        <Reach of={a} you={host.now?.you} />
        {refused.length > 0 && <div className="refused"><span className="soft">Tried and refused:</span>
          {refused.slice(0, 8).map((site) => <button key={site} className="eu-btn" disabled={!!doing} title={`Let ${g.whose} on ${host.name} reach ${site}`} aria-label={`Allow ${site}`}
            onClick={() => act.setAccess(host, a.group, { mode: a.mode, allow: [...a.allow, { to: site, port: "", proto: "" }] })}><Plus />{site}</button>)}
          {refused.length > 8 && <span className="soft">and {refused.length - 8} more</span>}</div>}
      </div>
      <div className="actions"><button className="eu-btn" disabled={!!doing} onClick={() => act.openAccess(host, a.group)} aria-label={`Change what ${g.whose} on ${host.name} can reach`}><ShieldCheck />{doing ?? "Change"}</button></div>
    </li>
  );
}

export function networkPanel(hosts: Host[], act: Actions): Body {
  const here = hosts.filter((h) => h.now?.online && h.now.runner);
  const old = here.filter((h) => !h.now!.runner!.access);
  const rows = here.flatMap((h) => (h.now!.runner!.access ?? []).filter((a) => a.group !== "sandbox" || ["running", "stopped"].includes(h.now!.runner!.sandbox?.state ?? "")).map((a) => ({ h, a })));
  return {
    sub: "What VMs can reach", alert: rows.some(({ a }) => a.in_force === false),
    body: <>
      {rows.length > 0 && <ul className="rows split">{rows.map(({ h, a }) => <AccessRow key={`${h.name}/${a.group}`} host={h} of={a} act={act} label={h.name} />)}</ul>}
      {old.length > 0 && <p className="notice">To set this on {old.map((h) => h.name).join(" and ")}, update the helper there: <code>runner-console deploy {old[0].user}@{old[0].address}</code></p>}
      {here.length === 0 && <p className="soft">No runner machine is answering.</p>}
    </>,
  };
}

// The hosts GitHub lists for self-hosted runners, with those for actions, artifacts and packages.
const GITHUB = ["github.com", "api.github.com", "codeload.github.com", "*.actions.githubusercontent.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com",
  "raw.githubusercontent.com", "*.blob.core.windows.net", "ghcr.io", "pkg-containers.githubusercontent.com"];

export function AccessWindow({ host, of: a, onSet, onClose }: { host: Host; of: Access; onSet: (rules: { mode: Access["mode"]; allow: Place[] }) => void; onClose: () => void }) {
  const [mode, setMode] = useState(a.mode);
  const [allow, setAllow] = useState(a.allow);
  const [text, setText] = useState("");
  const [error, setError] = useState("");
  const input = useRef<HTMLInputElement>(null);
  const g = GROUP[a.group];
  const you = host.now?.you;
  const counts = (p: Place) => mode === "only" || (!isSite(p.to) && isPrivate(p.to));
  const used = allow.filter(counts);
  const missing = GITHUB.filter((s) => !allow.some((p) => p.to === s));

  /** What is typed and not yet added counts too when applying. */
  function add(): Place[] | null {
    if (!text.trim()) return used;
    const next = [...allow];
    for (const part of text.split(/[\s;]+|,(?=\D|\d+\.)/).filter(Boolean)) {
      const place = parsePlace(part, mode);
      if (typeof place === "string") { setError(place); input.current?.focus(); return null; }
      if (!next.some((p) => same(p, place))) next.push(place);
    }
    setAllow(next); setText(""); setError("");
    return next.filter(counts);
  }
  const choice = (value: Access["mode"], label: string, about: string) => (
    <label className="eu-radio-row"><Radio value={value} className="eu-radio-btn"><RadioIndicator className="eu-radio-dot" /></Radio>
      <span><span className="eu-check-label">{label}</span><br /><span className="soft">{about}</span></span></label>
  );
  return (
    <Window title={`What can ${host.name}’s ${g.whose} reach?`} onClose={onClose}>
      <form className="stack" onSubmit={(e) => { e.preventDefault(); const list = add(); if (list) onSet({ mode, allow: list }); }}>
        <RadioGroup value={mode} onValueChange={(v) => { if (v) { setMode(v as Access["mode"]); setError(""); } }} className="eu-radio-group choices" aria-label="Reach">
          {choice("internet", "The internet", "All of it, and nothing on your own network except what you list.")}
          {choice("only", "Only what I list", "No internet and no network otherwise. With an empty list, nothing at all.")}
        </RadioGroup>
        <div className="eu-field"><label className="eu-field-label" htmlFor="place">{mode === "only" ? "Allow a site or an address" : "Allow an address on your network"}</label>
          <div className="adder"><input id="place" ref={input} className="eu-input" value={text} autoComplete="off" spellCheck={false} autoFocus aria-invalid={!!error} aria-describedby="place-help"
            placeholder={mode === "only" ? "github.com or 192.168.1.20:8080" : "192.168.1.20:8080"} onChange={(e) => { setText(e.target.value); setError(""); }}
            onKeyDown={(e) => { if (e.key === "Enter" && text.trim()) { e.preventDefault(); add(); } }} />
            <button type="button" className="eu-btn" onClick={add} disabled={!text.trim()}><Plus />Add</button></div>
          <p id="place-help" className={error ? "problem" : "soft"} role={error ? "alert" : undefined}>{error || (mode === "only" ? "*.github.com allows every name under github.com. For an address, put the port after a colon; without one, every port is allowed." : "Put the port after a colon; without one, every port is allowed. Add /udp for UDP.")}</p>
          <div className="actions wrap">
            {you && <button type="button" className="eu-btn" onClick={() => { setText(`${you}:`); setError(""); input.current?.focus(); }}><Laptop />This PC, port…</button>}
            {mode === "only" && a.group === "jobs" && missing.length > 0 && <button type="button" className="eu-btn" onClick={() => setAllow([...allow, ...missing.map((to): Place => ({ to, port: "", proto: "" }))])}><Workflow />What GitHub runners need</button>}
          </div></div>
        {used.length > 0 ? <ul className="rows places" aria-label="Allowed">{used.map((p) => <li key={show(p)}>{isSite(p.to) ? <Globe className="soft" /> : p.to === you ? <Laptop className="soft" /> : <Network className="soft" />}
          <div className="what"><span>{show(p)}{!isSite(p.to) && <span className="soft">{p.to === you ? " (this PC)" : ""}{p.port ? "" : ", every port"}</span>}</span></div>
          <button type="button" className="eu-btn quiet" aria-label={`Remove ${show(p)}`} onClick={() => setAllow(allow.filter((x) => !same(x, p)))}><X /></button></li>)}</ul>
          : <p className="verdict"><Ban className="mark" /> {mode === "only" ? "Nothing listed: it reaches nothing at all." : "Nothing listed: your own network stays blocked."}</p>}
        {mode === "only" && a.group === "jobs" && !allow.some((p) => p.to === "github.com") && <p className="notice">Runners get their jobs from GitHub. Without its sites, this machine takes no jobs.</p>}
        {mode === "only" && a.group === "gpu" && <p className="notice">Models and Docker images are downloaded from inside this VM. Allow their sites before you switch to something new.</p>}
        <p className="soft">Takes effect at once. If you take something away, the VM’s open connections are cut.</p>
        <div className="eu-dialog-actions"><button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button><button className="eu-btn" data-variant="primary"><Check />Apply</button></div>
      </form>
    </Window>
  );
}

// --- The sandbox ---
const HELPER = "/opt/gh-runners/runner-helper";
export function SandboxRow({ host, runner, act }: { host: Host; runner: Runner; act: Actions }) {
  const box = runner.sandbox!;
  const doing = act.doing(`${host.name}/sandbox`);
  const failed = box.phase.startsWith("failed");
  const on = box.state === "running";
  const exists = on || box.state === "stopped";
  const tone: Tone = box.state === "creating" ? ["warn", "Being made"] : on ? ["ok", "Running"] : exists ? ["neutral", "Stopped", Square] : failed ? ["alert", "Failed"] : ["neutral", "None yet"];
  const button = (Icon: LucideIcon, label: string, onClick: () => void, quiet = false) => <button className={quiet ? "eu-btn quiet" : "eu-btn"} disabled={!!doing} onClick={onClick}><Icon />{label}</button>;
  return (
    <li className="top">
      <div className="what">
        <div className="line"><b><FlaskConical className="soft" />Sandbox</b>{exists && <span className="soft">{box.cpu} CPUs, {box.memory} GB</span>}</div>
        <div className="line">{doing ? <Plate is={["warn", doing, LoaderCircle]} /> : <Plate is={tone} />}{box.state === "creating" && <span className="soft"><Since t={box.phase_since} /></span>}</div>
        {box.state === "creating" && <div className="soft">{box.phase}</div>}
        {failed && <div className="problem">{box.phase}</div>}
        {box.state === "none" && !failed && <div className="soft">A throwaway VM for code you don’t trust.</div>}
      </div>
      <div className="actions wrap">
        {box.state === "none" && button(Plus, "Make one", () => act.openBox(host, "create"))}
        {on && button(Terminal, "Use", () => act.openBox(host, "use"))}
        {on && button(Square, "Stop", () => act.sandbox(host, "stop"))}
        {box.state === "stopped" && button(Play, "Start", () => act.sandbox(host, "start"))}
        {exists && button(Eraser, "Wipe", () => act.openBox(host, "wipe"))}
        {exists && button(Trash2, "Remove", () => act.openBox(host, "delete"), true)}
        {(failed || box.state === "creating") && button(ScrollText, "Log", () => act.openLog(host, "sandbox"), true)}
      </div>
    </li>
  );
}

// --- VMs that AI sessions asked for ---
export type AgentAct = "start" | "stop" | "save" | "delete";
const AGENT: Record<string, Tone> = { running: ["ok", "Running"], stopped: ["neutral", "Stopped", Square], busy: ["warn", "Working"], failed: ["alert", "Failed"] };
export function AgentRow({ host, vm, act }: { host: Host; vm: Agent; act: Actions }) {
  const doing = act.doing(`${host.name}/agent-${vm.name}`);
  const failed = vm.phase.startsWith("failed");
  const waiting = !failed && vm.state !== "stopped" && vm.phase !== "ready" && vm.phase !== "";
  const tone: Tone = failed ? AGENT.failed! : waiting && vm.state === "running" ? ["warn", "Starting"] : AGENT[vm.state] ?? ["neutral", vm.state];
  const button = (Icon: LucideIcon, label: string, onClick: () => void, quiet = false) => <button className={quiet ? "eu-btn quiet" : "eu-btn"} disabled={!!doing} onClick={onClick} aria-label={`${label} ${vm.name}`}><Icon />{label}</button>;
  return (
    <li className="top">
      <div className="what">
        <div className="line"><b><Bot className="soft" />{vm.name}</b>{vm.cpu && vm.memory && <span className="soft">{vm.cpu} CPUs, {vm.memory} GB</span>}</div>
        <div className="line">{doing ? <Plate is={["warn", doing, LoaderCircle]} /> : <Plate is={tone} />}{vm.state === "running" && !!vm.used && <span className="soft">used <Since t={vm.used} after=" ago" /></span>}</div>
        {vm.made_by && <div className="soft">{vm.made_by}</div>}
        {vm.state === "running" && vm.ip && <div className="soft">agent-{vm.name}.local, {vm.ip}</div>}
        {failed ? <div className="problem">{vm.phase}</div> : (waiting || (vm.state === "stopped" && vm.phase !== "")) && <div className="soft">{vm.phase}</div>}
        {vm.save && !vm.save.startsWith("saved") ? <div className={vm.save.startsWith("failed") ? "problem" : "soft"}>{vm.save.startsWith("failed") ? `Not saved: ${vm.save.slice(8)}` : vm.save}</div>
          : !!vm.saved && <div className="soft">Saved <Since t={vm.saved} after=" ago" /></div>}
      </div>
      <div className="actions wrap">
        {vm.state === "running" && button(Square, "Stop", () => act.agent(host, vm.name, "stop"))}
        {vm.state === "running" && button(Save, "Save", () => act.agent(host, vm.name, "save"))}
        {vm.state === "stopped" && button(Play, "Start", () => act.agent(host, vm.name, "start"))}
        {button(Trash2, "Delete", () => act.openAgent(host, vm.name), true)}
      </div>
    </li>
  );
}
export function AgentWindow({ host, vm, act, onClose }: { host: Host; vm: Agent; act: Actions; onClose: () => void }) {
  const go = (what: AgentAct) => { onClose(); act.agent(host, vm.name, what); };
  return (
    <Window title={`Delete ${vm.name} from ${host.name}?`} onClose={onClose}>
      <div className="stack">
        <p>The VM goes for good, with everything in it and what was saved of it on the NAS. An AI session may still need it. To free its memory, stopping it is enough: it is saved, and can be started again.</p>
        <div className="eu-dialog-actions"><button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button>
          {vm.state === "running" && <button type="button" className="eu-btn" onClick={() => go("stop")}><Square />Stop it instead</button>}
          <button type="button" className="eu-btn" data-variant="emergency" onClick={() => go("delete")}><Trash2 />Delete for good</button></div>
      </div>
    </Window>
  );
}

function Command({ label, text }: { label: string; text: string }) {
  const [done, setDone] = useState(false);
  return <div className="eu-field"><span className="eu-field-label">{label}</span><div className="command"><code>{text}</code>
    <button type="button" className="eu-btn" aria-label={`Copy: ${label}`} onClick={() => navigator.clipboard.writeText(text).then(() => { setDone(true); setTimeout(() => setDone(false), 1500); })}>{done ? <Check /> : <Copy />}{done ? "Copied" : "Copy"}</button></div></div>;
}

export type BoxWindowKind = "create" | "use" | "wipe" | "delete";
export function SandboxWindow({ host, runner, what, act, onClose }: { host: Host; runner: Runner; what: BoxWindowKind; act: Actions; onClose: () => void }) {
  const access = runner.access?.find((a) => a.group === "sandbox");
  const room = runner.sandbox?.room ?? 0;
  const cpus = host.now?.facts.cpus ?? 4;
  const cancel = <button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button>;
  if (what === "create") return (
    <Window title={`Make a sandbox on ${host.name}`} onClose={onClose}>
      <form className="stack" onSubmit={(e) => { e.preventDefault(); const v = new FormData(e.currentTarget); onClose(); act.sandbox(host, "create", { cpu: Number(v.get("cpu")), memory: Number(v.get("memory")) }); }}>
        <p>A fresh Ubuntu VM, apart from your runners: none of your code, caches or keys are in it. You can wipe it back to new whenever you like.</p>
        <div className="two">
          <label className="eu-field"><span className="eu-field-label">CPUs, of {cpus}</span><input className="eu-input" name="cpu" type="number" min={1} max={cpus} required defaultValue={Math.min(4, cpus)} /></label>
          <label className="eu-field"><span className="eu-field-label">Memory in GB, up to {room}</span><input className="eu-input" name="memory" type="number" min={2} max={Math.max(2, room)} required defaultValue={Math.max(2, Math.min(8, room))} /></label></div>
        {room < 8 && <p className="notice"><TriangleAlert /> {host.name}’s runners leave {room} GB for a sandbox. Pause one of them first for more.</p>}
        <p className="soft">The first time takes a few minutes: it downloads Ubuntu and common tools (Git, Docker, Node, Python, compilers). It has the internet only for that. Then it reaches {access?.allow.length || access?.mode === "internet" ? "what you set for it" : "nothing, until you allow something"}.</p>
        <div className="eu-dialog-actions">{cancel}<button className="eu-btn" data-variant="primary" disabled={room < 2}><Plus />Make it</button></div>
      </form>
    </Window>
  );
  if (what === "use") {
    const ssh = `${host.user}@${host.address} sudo ${HELPER}`;
    return (
      <Window title={`Use the sandbox on ${host.name}`} onClose={onClose}>
        <div className="stack">
          <p>Paste these in a terminal on this PC.</p>
          <Command label="Open a terminal in it" text={`ssh -t ${ssh} sandbox-shell`} />
          <Command label="Copy a folder into its home folder" text={`tar -czf - my-folder | ssh ${ssh} sandbox-put`} />
          {access && <><div className="eu-field-label">What it can reach</div><Reach of={access} you={host.now?.you} /></>}
          <p className="soft">You are the user ubuntu there, and may use sudo. Don’t type passwords or tokens into it.</p>
          <div className="eu-dialog-actions">{access && <button type="button" className="eu-btn" onClick={() => act.openAccess(host, "sandbox")}><ShieldCheck />Change what it can reach</button>}<button type="button" className="eu-btn" data-variant="primary" onClick={onClose}><Check />Done</button></div>
        </div>
      </Window>
    );
  }
  const wipe = what === "wipe";
  return (
    <Window title={wipe ? `Wipe the sandbox on ${host.name}?` : `Remove the sandbox from ${host.name}?`} onClose={onClose}>
      <div className="stack">
        <p>{wipe ? "Everything in it is deleted, and it goes back to how it was when new." : "The VM and everything in it are deleted. Its network rules are kept for the next one."} This can’t be undone.</p>
        <div className="eu-dialog-actions">{cancel}<button type="button" className="eu-btn" data-variant="emergency" onClick={() => { onClose(); act.sandbox(host, wipe ? "wipe" : "delete"); }}>{wipe ? <Eraser /> : <Trash2 />}{wipe ? "Wipe it" : "Remove it"}</button></div>
      </div>
    </Window>
  );
}
