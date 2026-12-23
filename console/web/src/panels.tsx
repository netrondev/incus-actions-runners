import {
  ArrowDown, ArrowLeftRight, ArrowUp, Ban, Boxes, CalendarClock, Clock, Container, Download, ExternalLink, Gauge as Gauge2, Globe, GitCommitHorizontal, GitMerge, GitPullRequest, GitPullRequestDraft, Gpu as GpuIcon, HardDrive, HardDriveDownload, HardDriveUpload, Layers, MemoryStick, Monitor, Network,
  LoaderCircle, MousePointerClick, Pause, Play, ScrollText, Server, ShieldCheck, SkipForward, Sparkles, Square, Trash2, TriangleAlert, Undo2, Unplug, Workflow, X, type LucideIcon,
} from "lucide-react";
import { type ReactNode } from "react";
import { EvaHexField } from "./evangelion/hex-field";
import { epoch, gib, span, ofTotal, percent, speed, type Access, type Gpu, type Host, type Other, type Release, type Repo, type Run, type Runner, type Slot, type State } from "./api";
import { gpuName } from "./dialogs";
import { AccessRow, AgentRow, SandboxRow, type AgentAct, type BoxWindowKind, type Group } from "./network";
import { CpuGraphs, MemoryGraph } from "./usage";
import { Gauge, Mark, Out, Plate, Since, Window, type Tone } from "./parts";

/** What the panels can ask the app to do. `doing` is what is being done to "host/slot" right now. */
export interface Actions {
  doing: (key: string) => string | undefined;
  pause: (host: Host, slot: Slot) => void;
  release: (host: Host) => void;
  openGpu: (host: Host) => void;
  openCap: (host: Host) => void;
  openLog: (host: Host, slot: string) => void;
  openAccess: (host: Host, group: Group) => void;
  setAccess: (host: Host, group: Group, rules: Pick<Access, "mode" | "allow">) => void;
  openBox: (host: Host, what: BoxWindowKind) => void;
  openAgent: (host: Host, name: string) => void;
  agent: (host: Host, name: string, what: AgentAct) => void;
  sandbox: (host: Host, what: "create" | "start" | "stop" | "wipe" | "delete", size?: object) => void;
  openOther: (host: Host, name: string) => void;
  other: (host: Host, name: string, what: "stop" | "delete") => void;
}
export interface Body { sub?: ReactNode; body: ReactNode; alert?: boolean }

function slotTone(s: Slot): Tone {
  if (s.unit !== "active") return ["alert", `Service ${s.unit || "stopped"}`];
  if (s.drain && s.activity === "drained" && !s.vm) return ["paused", "Paused"];
  if (s.drain && s.activity === "busy") return ["paused", "Pausing after this job"];
  if (s.drain) return ["paused", "Pausing"];
  if (s.activity === "busy") return ["warn", "Running a job"];
  if (s.activity === "idle") return ["ok", "Ready"];
  if (s.activity === "error") return ["alert", "Retrying", TriangleAlert];
  return ["warn", s.activity === "finishing" ? "Finishing up" : "Starting"];
}
export const broken = (s: Slot) => s.unit !== "active" || (s.activity === "error" && !s.drain);

/** A VM's share of the internet line. At the cap the bar turns amber: the cap is what slows it. */
function VmInternet({ runner, vm }: { runner: Runner; vm: string }) {
  const use = runner.net?.vms.find((v) => v.name === vm);
  const cap = (runner.net?.cap ?? 0) * 1e6;
  if (!use || !cap || !runner.net?.in_force) return null;
  const busiest = Math.max(use.down_rate ?? 0, use.up_rate ?? 0);
  return <div className="gauges download"><Gauge icon={Globe} label={busiest > 0.9 * cap ? "Internet, at cap" : "Internet"} limits used={busiest} total={cap}
    amount={`${(busiest / 1e6).toFixed(1)} / ${runner.net.cap} MB/s`} text={`down ${speed(use.down_rate ?? 0)}, up ${speed(use.up_rate ?? 0)}`} high={101} /></div>;
}

function SlotRow({ host, slot, runner, act }: { host: Host; slot: Slot; runner: Runner; act: Actions }) {
  const doing = act.doing(`${host.name}/${slot.name}`);
  return (
    <li>
      <div className="what">
        <div className="line"><b><Server className="soft" />{slot.name}</b>{slot.gpu && <span className="tag"><GpuIcon />GPU</span>}</div>
        <div className="line"><Plate is={slotTone(slot)} />{slot.since > 0 && slot.unit === "active" && <span className="soft"><Since t={slot.since} /></span>}</div>
        {(slot.activity === "busy" || slot.activity === "error") && <div className="soft cut" title={slot.detail}>{slot.detail}</div>}
        {slot.vm === "RUNNING" && <VmInternet runner={runner} vm={`job-${slot.name}`} />}
      </div>
      <div className="actions">
        <button className="eu-btn quiet" onClick={() => act.openLog(host, slot.name)} aria-label={`Log of ${slot.name}`}><ScrollText />Log</button>
        {slot.gpu && runner.gpu?.workload ? <span className="soft">GPU lent out</span>
          : <button className="eu-btn" data-variant={slot.drain ? "nominal" : undefined} disabled={!!doing || !runner.installed} onClick={() => act.pause(host, slot)} aria-label={`${slot.drain ? "Resume" : "Pause"} ${slot.name}`}>
            {slot.drain ? <Play /> : <Pause />}{doing ?? (slot.drain ? "Resume" : "Pause")}</button>}
      </div>
    </li>
  );
}

function gpuTone(gpu: Gpu): Tone {
  if (gpu.phase.startsWith("failed")) return ["alert", "Failed"];
  if (!gpu.workload) return gpu.phase ? ["warn", "Giving back"] : ["neutral", `With runner ${gpu.slot}`, Server];
  if (gpu.switching) return ["warn", "Switching"];
  if (gpu.vm === "RUNNING" && (gpu.phase === "ready" || !gpu.phase)) return ["ok", "Running"];
  return ["alert", "Stopped"];
}
function CopyBar({ of: d, label, icon }: { of: NonNullable<Gpu["download"]>; label: string; icon: LucideIcon }) {
  const size = (bytes: number) => (bytes / 1e9).toFixed(1);
  const facts = [d.total ? `${size(d.done)} of ${size(d.total)} GB` : `${size(d.done)} GB`, d.rate !== undefined && speed(d.rate), d.rate && d.total ? `${span((d.total - d.done) / d.rate)} left` : ""];
  return <div className="gauges download">{d.total > 0 && <Gauge icon={icon} label={label} used={d.done} total={d.total} text={d.file} />}<div className="figures">{facts.filter(Boolean).join(" · ")}</div></div>;
}
/** Whether other machines can get the model over the LAN. */
function Stored({ of: s }: { of: NonNullable<Gpu["store"]> }) {
  if (s.state === "saving") return <CopyBar of={s} label="Saving to the NAS" icon={HardDriveUpload} />;
  if (s.state === "saved") return <div className="soft"><Mark is={["ok", "Done"]} /> Saved on the NAS</div>;
  return <div className={s.state.startsWith("failed") ? "problem" : "soft"}>Saving to the NAS {s.state.startsWith("failed") ? s.state : `(${s.state})`}</div>;
}
function GpuRow({ host, runner, act, name }: { host: Host; runner: Runner; act: Actions; name: string }) {
  const gpu = runner.gpu!;
  const w = gpu.workload;
  const tone = gpuTone(gpu);
  const doing = act.doing(`${host.name}/gpu`);
  const url = `http://${host.address}:${w?.port}`;
  const st = gpu.stats;
  return (
    <li className="top">
      <div className="what">
        <div className="line"><b><GpuIcon className="soft" />{name}</b><span className="soft">{gpuName(host)}</span></div>
        <div className="line"><Plate is={tone} />{gpu.switching && gpu.phase_since > 0 && <span className="soft"><Since t={gpu.phase_since} /></span>}</div>
        {w && <div>{w.name}{w.ollama_models?.length > 0 && <span className="soft"> {(w.ollama_create?.length ? w.ollama_create.map((m) => m.model) : w.ollama_models).join(", ")}</span>}</div>}
        {gpu.phase && gpu.phase !== "ready" && <div className={tone[0] === "alert" ? "problem" : "soft"}>{tone[1] === "Stopped" ? `Stopped while ${gpu.phase}. Switch to run it again.` : gpu.phase}</div>}
        {gpu.download && <CopyBar of={gpu.download} label={gpu.download.from_nas ? "From the NAS" : "Download"} icon={gpu.download.from_nas ? HardDriveDownload : Download} />}
        {gpu.store && <Stored of={gpu.store} />}
        {gpu.vm === "RUNNING" && <VmInternet runner={runner} vm="gpu-vm" />}
        {w && tone[0] === "ok" && <div><Out to={url}>{url} <ExternalLink /></Out></div>}
        {st && st.mem_total > 0 && <div className="gauges">
          <Gauge icon={GpuIcon} label="GPU" used={st.util ?? 0} total={100} text={`${st.util ?? "?"}% busy, ${st.temp ?? "?"} °C, ${Math.round(st.watts ?? 0)} W`} />
          <Gauge icon={MemoryStick} label="VRAM" used={st.mem_used} total={st.mem_total} amount={`${(st.mem_used / 1024).toFixed(1)} / ${Math.round(st.mem_total / 1024)} GB`} text={percent(st.mem_used, st.mem_total)} /></div>}
      </div>
      <div className="actions column">
        <button className="eu-btn" disabled={!!doing || !runner.installed} onClick={() => act.openGpu(host)}>{w ? <ArrowLeftRight /> : <Sparkles />}{doing ?? (w ? "Switch" : "Use for AI")}</button>
        {w && <button className="eu-btn" data-variant="nominal" disabled={!!doing} onClick={() => act.release(host)}><Undo2 />Back to runner</button>}
        {(w || gpu.phase) && <button className="eu-btn quiet" onClick={() => act.openLog(host, "gpu")}><ScrollText />Log</button>}
      </div>
    </li>
  );
}

const OTHER: Record<string, Tone> = { Running: ["ok", "Running"], Frozen: ["paused", "Paused"], Error: ["alert", "Error"] };
function OtherButtons({ of: v, host, act }: { of: Other; host: Host; act: Actions }) {
  const doing = act.doing(`${host.name}/other-${v.name}`);
  return <div className="actions wrap">
    {v.status !== "Stopped" && <button className="eu-btn" disabled={!!doing} onClick={() => act.other(host, v.name, "stop")} aria-label={`Stop ${v.name}`}><Square />Stop</button>}
    {!v.template && <button className="eu-btn quiet" disabled={!!doing} onClick={() => act.openOther(host, v.name)} aria-label={`Delete ${v.name}`}><Trash2 />Delete</button>}
  </div>;
}
function OtherRow({ of: v, host, runner, act }: { of: Other; host: Host; runner: Runner; act: Actions }) {
  const [memory, inMemory, disk, onDisk] = [v.memory, v.mem_used, v.disk_total, v.disk_used].map((n) => n ?? 0);
  const size = [v.cpu && `${v.cpu} ${v.cpu === 1 ? "CPU" : "CPUs"}`, memory && `${gib(memory)} GB`].filter(Boolean).join(", ");
  const container = v.type === "container";
  const doing = act.doing(`${host.name}/other-${v.name}`);
  const cores = (v.cpu_history?.at(-1)?.length ?? 0) - 2;
  return (
    <li className="top">
      <div className="what">
        <div className="line named"><b>{container ? <Container className="soft" /> : <Monitor className="soft" />}{v.name}</b>{container && <span className="tag">Container</span>}<span className="soft">{size}</span>
          {runner.installed > 0 && v.template !== undefined && <OtherButtons of={v} host={host} act={act} />}</div>
        <div className="line">{doing ? <Plate is={["warn", doing, LoaderCircle]} /> : <Plate is={OTHER[v.status] ?? ["warn", v.status]} />}{v.status === "Running" && v.since && <span className="soft"><Since t={v.since} /></span>}</div>
        {v.status === "Running" && v.cpu_history && <CpuGraphs history={v.cpu_history} core="vCPU" idle={cores > 0 ? `${cores} vCPUs` : "all its CPUs"} />}
        {(inMemory > 0 || onDisk > 0) && <div className="gauges">
          {inMemory > 0 && memory > 0 && <Gauge icon={MemoryStick} label="Memory" used={inMemory} total={memory} amount={`${gib(inMemory).toFixed(1)} / ${gib(memory)} GB`} text={`${percent(inMemory, memory)}, its file cache included`} />}
          {onDisk > 0 && disk > 0 && <Gauge icon={HardDrive} label="Disk" used={onDisk} total={disk} amount={ofTotal(onDisk, disk)} text={`${percent(onDisk, disk)} of its disk`} />}</div>}
        {v.status === "Running" && <VmInternet runner={runner} vm={v.name} />}
      </div>
    </li>
  );
}
/** VMs and containers the console did not make. Stopped ones, such as templates, are a short row each. A helper
 * that does not say which is the runners' base is too old to stop or delete them. */
function OtherRows({ host, runner, act }: { host: Host; runner: Runner; act: Actions }) {
  const all = runner.others ?? [];
  const stopped = all.filter((v) => v.status === "Stopped");
  return <>{all.filter((v) => !stopped.includes(v)).map((v) => <OtherRow key={v.name} of={v} host={host} runner={runner} act={act} />)}
    {stopped.map((v) => {
      const doing = act.doing(`${host.name}/other-${v.name}`);
      return <li key={v.name} className="small">
        <div className="what soft"><div className="line">{v.type === "container" ? <Container /> : <Monitor />}{v.name}
          <span>{doing ?? `stopped${v.type === "container" ? " container" : ""}${v.template ? ", the runners' base" : ""}`}</span></div></div>
        {runner.installed > 0 && v.template !== undefined && <OtherButtons of={v} host={host} act={act} />}
      </li>;
    })}</>;
}
/** Deleting one the console did not make: it may be someone's work. */
export function OtherWindow({ host, of: v, act, onClose }: { host: Host; of: Other; act: Actions; onClose: () => void }) {
  const go = (what: "stop" | "delete") => { onClose(); act.other(host, v.name, what); };
  const what = v.type === "container" ? "container" : "VM";
  return (
    <Window title={`Delete ${v.name} from ${host.name}?`} onClose={onClose}>
      <div className="stack">
        <p>The {what} goes for good, with its disk and snapshots. The console did not make it, so someone may still be using it. This can’t be undone.{v.status !== "Stopped" && ` To free its memory, stopping it is enough.`}</p>
        <div className="eu-dialog-actions"><button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button>
          {v.status !== "Stopped" && <button type="button" className="eu-btn" onClick={() => go("stop")}><Square />Stop it instead</button>}
          <button type="button" className="eu-btn" data-variant="emergency" onClick={() => go("delete")}><Trash2 />Delete for good</button></div>
      </div>
    </Window>
  );
}

/** The version of this repository's scripts on a machine: amber unless they are the ones this console has, and run. */
function Version({ runner: r, release, host }: { runner: Runner; release: Release; host: Host }) {
  if (!r.installed) return null;
  const same = r.code === release.code;
  const there = typeof r.version === "string" && r.version ? `v${r.version}` : "old version";
  const note = !same ? (r.version === release.version ? ", another build" : `, console is v${release.version}`) : r.stale?.length ? `, ${r.stale.join(" and ")} not restarted` : "";
  const why = !same ? `Bring it up to date with runner-console deploy ${host.user}@${host.address}` : note ? "The helper is up to date; these slots still run the older one until they are restarted" : "The helper on this machine is the one that belongs to this console";
  return <> · <span className={note ? "warn" : undefined} title={why}>{there}{note}</span></>;
}

export function hostPanel(host: Host, act: Actions, release: Release): Body {
  const n = host.now;
  if (!n) return { sub: host.address, body: <p className="soft">Asking…</p> };
  if (!n.online) return { sub: host.address, alert: true, body: <><Plate is={["alert", "Not answering", Unplug]} /><p className="problem">{n.error}</p></> };
  const f = n.facts;
  const r = n.runner;
  const up = f.containers.filter((c) => /^Up/.test(c.status) && !/unhealthy/.test(c.status)).length;
  return {
    sub: <>{host.address} · up {span(f.uptime)}{r && <Version runner={r} release={release} host={host} />}</>,
    alert: r?.slots.some(broken),
    body: <>
      <p className="soft">{[f.cpu_model || `${f.cpus} CPUs`, ...f.gpus.map((g) => g.match(/\[((?:GeForce|Radeon|RTX|Quadro|HD|UHD|Iris)[^\]]*)\]/)?.[1] ?? g)].join(" · ")}</p>
      <CpuGraphs history={f.cpu ?? []} idle={`load ${f.load}`} />
      <MemoryGraph facts={f} note={r ? "VMs hold on to their memory while idle." : undefined} />
      <div className="gauges">
        <Gauge icon={HardDrive} label="Disk" limits used={f.disk_used_kb} total={f.disk_total_kb} amount={ofTotal(f.disk_used_kb * 1024, f.disk_total_kb * 1024)} text={`${percent(f.disk_used_kb, f.disk_total_kb)} of ${f.disk_path}`} />
        {r?.pool && <Gauge icon={Layers} label="VM pool" limits used={r.pool.used} total={r.pool.total} amount={ofTotal(r.pool.used, r.pool.total)} text={`${percent(r.pool.used, r.pool.total)} of the space for VMs`} />}
      </div>
      {f.net_dev && <p className="net figures" title={`All traffic on ${f.net_dev}, its VMs included`}><span className="soft"><Network /> Network</span>
        <span><ArrowDown aria-label="receiving" /> {f.net_rx_rate === undefined ? "…" : speed(f.net_rx_rate)}</span><span><ArrowUp aria-label="sending" /> {f.net_tx_rate === undefined ? "…" : speed(f.net_tx_rate)}</span></p>}
      {r?.net && <div className="net cap"><span><Globe className="soft" /> VM internet cap <b className={r.net.in_force ? (r.net.cap ? "capped" : "soft") : "warn"}>{r.net.cap ? `${r.net.cap} MB/s per VM` : "none"}</b>
          <br /><span className="soft">{r.net.in_force ? "Local network not capped" : <span className="problem">Set, but not in force. Set it again.</span>}</span></span>
        <button className="eu-btn" disabled={!!act.doing(`${host.name}/cap`) || !r.installed} onClick={() => act.openCap(host)}><Gauge2 />{act.doing(`${host.name}/cap`) ?? "Change"}</button></div>}
      {n.error && <p className="problem">Runner status: {n.error}</p>}
      {r?.installed === 0 && <p className="notice">Watching only. To pause runners and switch the GPU from here, install the helper: <code>runner-console deploy {host.user}@{host.address}</code></p>}
      {r && <ul className="rows">{r.slots.map((s) => <SlotRow key={s.name} host={host} slot={s} runner={r} act={act} />)}
        {r.gpu && <GpuRow name="GPU" host={host} runner={r} act={act} />}
        {r.sandbox && r.installed > 0 && r.access && <SandboxRow host={host} runner={r} act={act} />}
        {r.agents?.vms.map((vm) => <AgentRow key={vm.name} host={host} vm={vm} act={act} />)}
        <OtherRows host={host} runner={r} act={act} /></ul>}
      {r?.access && <details open={r.access.some((a) => a.in_force === false) || undefined}><summary><ShieldCheck /> What its VMs can reach</summary>
        <ul className="rows">{r.access.filter((a) => a.group !== "sandbox" || ["running", "stopped"].includes(r.sandbox?.state ?? "")).map((a) => <AccessRow key={a.group} host={host} of={a} act={act} />)}</ul></details>}
      {f.containers.length > 0 && <details><summary><Boxes /> {f.containers.length} containers, {up === f.containers.length ? "all up" : `${f.containers.length - up} with problems`}</summary>
        <ul className="rows">{f.containers.map((c) => <li key={c.name}><Mark is={/^Up/.test(c.status) && !/unhealthy/.test(c.status) ? ["ok", "Up"] : ["alert", "Problem"]} /><div className="what">{c.name}</div><span className="soft">{c.status}</span></li>)}</ul></details>}
    </>,
  };
}

export function gpusPanel(hosts: Host[], act: Actions): Body {
  const list = hosts.filter((h) => h.now?.online && h.now.runner?.gpu);
  return { body: list.length ? <ul className="rows">{list.map((h) => <GpuRow key={h.name} name={h.name} host={h} runner={h.now!.runner!} act={act} />)}</ul> : <p className="soft">No machine with a GPU is answering.</p> };
}

/** The hex field says one thing: how busy the fleet is, and red when something is wrong. */
export function fieldPanel(data: State): Body {
  const slots = data.hosts.flatMap((h) => (h.now?.online && h.now.runner?.slots) || []);
  const off = data.hosts.filter((h) => h.now && !h.now.online).map((h) => `${h.name} is not answering`);
  const bad = [...off, ...slots.filter(broken).map((s) => `${s.name} has a problem`)];
  const busy = slots.filter((s) => s.activity === "busy").length;
  return {
    body: <div className="field"><EvaHexField mode={bad.length ? "breach" : "operation"} intensity={bad.length ? 85 : slots.length ? 20 + (80 * busy) / slots.length : 10}
      bands={false} eyebrow={bad.length ? "Needs attention" : busy ? "Jobs running" : "All quiet"} title={`${data.hosts.length} machines`}
      subtitle={bad.length ? bad.join(", ") : `${busy} of ${slots.length} runners busy`} ariaLabel="Fleet activity" /></div>,
  };
}

function github(r: Repo | undefined, draw: (r: Repo) => Body): Body {
  if (!r) return { body: <p className="soft">Asking GitHub…</p> };
  const out: Body = r.checked_at ? draw(r) : { body: null };
  return r.error ? { ...out, alert: true, body: <><p className="problem">GitHub: {r.error}</p>{out.body}</> } : out;
}
const QUEUE: Record<string, Tone> = {
  QUEUED: ["neutral", "Waiting", Clock], AWAITING_CHECKS: ["warn", "Checks running"], MERGEABLE: ["ok", "Ready to merge"],
  UNMERGEABLE: ["alert", "Can’t merge"], LOCKED: ["warn", "Merging"],
};
export const queuePanel = (r?: Repo): Body => github(r, ({ queue: q }) => {
  if (!q) return { body: <p className="soft">This repository has no merge queue on its default branch.</p> };
  const list = q.entries.nodes;
  return {
    sub: <Out to={q.url}>{q.entries.totalCount} queued</Out>,
    body: list.length ? <ul className="rows">{list.map((e) => <li key={e.position}><span className="big">{e.position}</span><div className="what">
      <div className="cut"><GitPullRequest className="soft" /> <Out to={e.pullRequest?.url}>#{e.pullRequest?.number} {e.pullRequest?.title}</Out></div>
      <div className="line"><Plate is={QUEUE[e.state] ?? ["neutral", e.state]} /><span className="soft">{e.enqueuer && `${e.enqueuer.login} · `}<Since t={e.enqueuedAt} />{e.estimatedTimeToMerge ? ` · about ${span(e.estimatedTimeToMerge)} left` : ""}</span></div></div></li>)}</ul>
      : <p className="soft">The merge queue is empty.</p>,
  };
});

const DONE: Record<string, Tone> = {
  success: ["ok", "Passed"], failure: ["alert", "Failed"], cancelled: ["neutral", "Cancelled", Ban], timed_out: ["alert", "Timed out", Clock], skipped: ["neutral", "Skipped", SkipForward],
};
const EVENT: Record<string, LucideIcon> = { push: GitCommitHorizontal, pull_request: GitPullRequest, merge_group: GitMerge, workflow_dispatch: MousePointerClick, schedule: CalendarClock };
function EventIcon({ event }: { event: string }) { const Icon = EVENT[event] ?? Workflow; return <Icon className="soft" />; }
type Outcome = Pick<Run, "status" | "conclusion">;
const runTone = (x: Outcome): Tone => x.status === "completed" ? DONE[x.conclusion ?? ""] ?? ["neutral", x.conclusion ?? "Done"]
  : x.status === "in_progress" ? ["warn", "Running"] : ["neutral", "Waiting for a runner", Clock];
export const runsPanel = (r?: Repo): Body => github(r, ({ runs, url }) => ({
  body: runs.length ? <ul className="rows">{runs.slice(0, 10).map((x) => <li key={x.id}><div className="what">
    <div className="cut"><EventIcon event={x.event} /> <Out to={x.url}>{x.title}</Out></div>
    <div className="line"><Plate is={runTone(x)} /><span className="soft">{x.workflow} · {x.event.replaceAll("_", " ")} · {x.status === "completed" ? <><Since t={x.updated_at} after=" ago" />, took {span(epoch(x.updated_at) - epoch(x.started_at))}</> : <Since t={x.started_at} />}</span></div>
    <div className="soft cut"><GitCommitHorizontal /> <Out to={`${url}/commit/${x.sha}`}>{x.sha.slice(0, 7)}</Out> {x.branch.replace(/^gh-readonly-queue\/(.+)\/(pr-\d+)-.*/, "$1, $2")}</div>
    {x.jobs.map((j) => <div key={j.name} className="soft cut"><Mark is={runTone(j)} /> <Out to={j.url}>{j.name}</Out>{j.runner ? ` on ${j.runner}` : j.status === "completed" ? "" : ", not picked up yet"}</div>)}</div></li>)}</ul>
    : <p className="soft">No runs yet.</p>,
}));

const CHECKS: Record<string, Tone> = { SUCCESS: ["ok", "Checks passed"], FAILURE: ["alert", "Checks failed"], ERROR: ["alert", "Checks failed"], PENDING: ["warn", "Checks running"], EXPECTED: ["neutral", "Checks expected", Clock] };
export const prsPanel = (r?: Repo): Body => github(r, ({ prs, url }) => ({
  sub: <Out to={`${url}/pulls`}>{prs?.totalCount ?? 0} open</Out>,
  body: prs?.nodes.length ? <ul className="rows">{prs.nodes.slice(0, 10).map((p) => <li key={p.number}><div className="what">
    <div className="cut">{p.isDraft ? <GitPullRequestDraft className="soft" /> : <GitPullRequest className="soft" />} <Out to={p.url}>#{p.number} {p.title}</Out></div>
    <div className="line"><Plate is={CHECKS[p.commits.nodes[0]?.commit.statusCheckRollup?.state ?? ""] ?? ["neutral", "No checks"]} /><span className="soft">{p.author?.login ?? "ghost"} · <Since t={p.updatedAt} after=" ago" /></span></div></div>
    {p.isInMergeQueue ? <span className="tag"><GitMerge />In queue</span> : p.autoMergeRequest ? <span className="tag"><GitMerge />Auto-merge</span> : p.isDraft && <span className="tag">Draft</span>}</li>)}</ul>
    : <p className="soft">No open pull requests.</p>,
}));
