import { useCallback, useEffect, useRef, useState, type DragEvent } from "react";
import {
  ArrowLeft, ArrowRight, Check, CircleCheck, Eye, EyeOff, GitMerge, GitPullRequest, Gpu, GripVertical, Hexagon, LoaderCircle, Minus, Pause, Plus, Radar, RotateCcw, Server, ShieldCheck,
  SlidersHorizontal, StickyNote, Trash2, TriangleAlert, Workflow, X, type LucideIcon,
} from "lucide-react";
import { EvaShell } from "./evangelion/shell";
import { EVA_THEMES, type EvaTheme } from "./evangelion/theme";
import { EvaStatTile } from "./evangelion/sync/stat-tile";
import { api, setClock, type Host, type State } from "./api";
import { CapWindow, FindWindow, GpuWindow, LogWindow } from "./dialogs";
import { Draft, Out, Pick, ShellElement } from "./parts";
import { AccessWindow, networkPanel, AgentWindow, SandboxWindow, type BoxWindowKind, type Group } from "./network";
import { broken, fieldPanel, gpusPanel, hostPanel, OtherWindow, prsPanel, queuePanel, runsPanel, type Actions, type Body } from "./panels";
import "./console.css";

// --- What the user has customized, saved by the app in settings.json ---
interface Place { id: string; w?: number; hidden?: boolean; title?: string; text?: string }
interface Ui { title: string; theme: EvaTheme; density: "comfortable" | "compact"; cols: number; every: number; panels: Place[] }
const FRESH: Ui = { title: "Runner console", theme: "mono", density: "comfortable", cols: 3, every: 4, panels: [] };
function readUi(saved: unknown): Ui {
  const ui = { ...FRESH, ...(saved && typeof saved === "object" ? (saved as Partial<Ui>) : {}) };
  if (!EVA_THEMES.some((t) => t.id === ui.theme)) ui.theme = FRESH.theme;
  if (!Array.isArray(ui.panels)) ui.panels = [];
  return ui;
}

interface Panel { icon: LucideIcon; id: string; name: string; sub?: string; w: number; draw: () => Body }
type Popup = { kind: "log"; host: string; slot: string } | { kind: "gpu"; host: string } | { kind: "cap"; host: string } | { kind: "access"; host: string; group: Group } | { kind: "box"; host: string; what: BoxWindowKind } | { kind: "agent"; host: string; name: string } | { kind: "other"; host: string; name: string } | { kind: "find" } | null;
interface Toast { id: number; text: string; bad: boolean }
const enc = encodeURIComponent;

export function App() {
  const [data, setData] = useState<State | null>(null);
  const [lost, setLost] = useState(false);
  const [ui, setUi] = useState<Ui | null>(null);
  const [editing, setEditing] = useState(false);
  const [popup, setPopup] = useState<Popup>(null);
  const [toasts, setToasts] = useState<Toast[]>([]);
  const [doing, setDoing] = useState<Record<string, string>>({});
  const [dragging, setDragging] = useState<string | null>(null);
  const [over, setOver] = useState<string | null>(null);
  const [container, setContainer] = useState<HTMLElement | null>(null);

  const refresh = useCallback(async () => {
    try {
      const next = await api<State>("GET", "/api/state");
      setClock(next.time);
      setData(next);
      setUi((old) => old ?? readUi(next.ui));
      setLost(false);
    } catch (e) { console.error(e); setLost(true); }
  }, []);
  const every = ui?.every ?? FRESH.every;
  useEffect(() => {
    refresh();
    const id = setInterval(() => { if (!document.hidden) refresh(); }, every * 1000);
    const seen = () => { if (!document.hidden) refresh(); };
    document.addEventListener("visibilitychange", seen);
    return () => { clearInterval(id); document.removeEventListener("visibilitychange", seen); };
  }, [refresh, every]);
  useEffect(() => { document.title = ui?.title || FRESH.title; }, [ui?.title]);

  const toast = useCallback((text: string, bad = false) => {
    const id = Date.now() + Math.random();
    setToasts((t) => [...t, { id, text, bad }]);
    setTimeout(() => setToasts((t) => t.filter((x) => x.id !== id)), bad ? 12000 : 5000);
  }, []);

  const saving = useRef<ReturnType<typeof setTimeout>>(undefined);
  function change(next: Ui) {
    setUi(next);
    clearTimeout(saving.current);
    saving.current = setTimeout(() => { api("PUT", "/api/settings", next).catch((e: Error) => toast(`Could not save the layout: ${e.message}`, true)); }, 400);
  }

  async function run(key: string, label: string, method: string, path: string, body?: unknown) {
    if (doing[key]) return;
    setDoing((d) => ({ ...d, [key]: label }));
    try { toast(`${key}: ${(await api(method, path, body)).message ?? "done"}`); } catch (e) { toast(`${key}: ${(e as Error).message}`, true); }
    await new Promise((r) => setTimeout(r, 900)); // the app is asking the host again meanwhile
    await refresh();
    setDoing(({ [key]: _, ...rest }) => rest);
  }
  const act: Actions = {
    doing: (key) => doing[key],
    pause: (host, slot) => run(`${host.name}/${slot.name}`, slot.drain ? "Resuming…" : "Pausing…", "POST", `/api/hosts/${enc(host.name)}/slots/${enc(slot.name)}/${slot.drain ? "resume" : "pause"}`),
    release: (host) => run(`${host.name}/gpu`, "Giving back…", "DELETE", `/api/hosts/${enc(host.name)}/gpu`),
    openGpu: (host) => setPopup({ kind: "gpu", host: host.name }),
    openCap: (host) => setPopup({ kind: "cap", host: host.name }),
    openAccess: (host, group) => setPopup({ kind: "access", host: host.name, group }),
    setAccess: (host, group, rules) => run(`${host.name}/${group} network`, "Applying…", "PUT", `/api/hosts/${enc(host.name)}/net/${group}`, rules),
    openBox: (host, what) => setPopup({ kind: "box", host: host.name, what }),
    sandbox: (host, what, size) => run(`${host.name}/sandbox`, { create: "Starting…", start: "Starting…", stop: "Stopping…", wipe: "Wiping…", delete: "Removing…" }[what], "POST",
      `/api/hosts/${enc(host.name)}/sandbox${what === "create" ? "" : `/${what}`}`, size),
    openAgent: (host, name) => setPopup({ kind: "agent", host: host.name, name }),
    agent: (host, name, what) => run(`${host.name}/agent-${name}`, { start: "Starting…", stop: "Stopping…", save: "Saving…", delete: "Deleting…" }[what], "POST",
      `/api/hosts/${enc(host.name)}/agents/${enc(name)}/${what}`),
    openOther: (host, name) => setPopup({ kind: "other", host: host.name, name }),
    other: (host, name, what) => run(`${host.name}/other-${name}`, { stop: "Stopping…", delete: "Deleting…" }[what], "POST",
      `/api/hosts/${enc(host.name)}/others/${enc(name)}/${what}`),
    openLog: (host, slot) => setPopup({ kind: "log", host: host.name, slot }),
  };

  if (!data || !ui) return <EvaShell theme={FRESH.theme}><p className="loading" role="status">{lost ? "The console app is not answering." : "Connecting…"}</p></EvaShell>;

  // Every panel there could be. A new host or repository shows up by itself; the place of one
  // that is gone is kept for when it returns.
  const all: Panel[] = [
    { icon: Hexagon, id: "field", name: "Fleet", w: 1, draw: () => fieldPanel(data) },
    { icon: ShieldCheck, id: "network", name: "Network access", w: 2, draw: () => networkPanel(data.hosts, act) },
    ...data.hosts.map((h): Panel => ({ icon: Server, id: `host:${h.name}`, name: h.name, w: 1, draw: () => hostPanel(h, act, data.release) })),
    { icon: Gpu, id: "gpus", name: "GPUs", w: 1, draw: () => gpusPanel(data.hosts, act) },
    ...data.repos.flatMap((repo): Panel[] => {
      const r = data.github[repo];
      return [{ icon: GitMerge, id: `queue:${repo}`, name: "Merge queue", sub: repo, w: 1, draw: () => queuePanel(r) },
        { icon: Workflow, id: `runs:${repo}`, name: "Workflow runs", sub: repo, w: 1, draw: () => runsPanel(r) },
        { icon: GitPullRequest, id: `prs:${repo}`, name: "Pull requests", sub: repo, w: 1, draw: () => prsPanel(r) }];
    }),
    ...ui.panels.filter((p) => p.id.startsWith("note:")).map((p): Panel => ({ icon: StickyNote, id: p.id, name: "Note", w: 1, draw: () => ({ body: editing
      ? <Draft area aria-label="Note" placeholder="Anything: commands, links, who is using what" value={p.text ?? ""} onDone={(text) => edit(p.id, { text })} />
      : <div className="note">{(p.text || "Empty note. Click Customize to write it.").split(/(https?:\/\/[^\s]+)/).map((t, i) => /^https?:/.test(t) ? <Out key={i} to={t}>{t}</Out> : t)}</div> }) })),
  ];
  const byId = new Map(all.map((p) => [p.id, p]));
  const places: Place[] = [...ui.panels];
  // One that is new to a saved layout goes after the panel it follows by default.
  all.forEach((p, i) => { if (!places.some((x) => x.id === p.id)) places.splice(i ? places.findIndex((x) => x.id === all[i - 1].id) + 1 : 0, 0, { id: p.id }); });
  const present = places.filter((x) => byId.has(x.id));
  const shown = present.filter((x) => !x.hidden);
  const hidden = present.filter((x) => x.hidden);

  function edit(id: string, part: Partial<Place>) { change({ ...ui!, panels: places.map((x) => (x.id === id ? { ...x, ...part } : x)) }); }
  function moveTo(id: string, next: string) {
    const after = places.findIndex((x) => x.id === id) < places.findIndex((x) => x.id === next);
    const rest = places.filter((x) => x.id !== id);
    rest.splice(rest.findIndex((x) => x.id === next) + (after ? 1 : 0), 0, places.find((x) => x.id === id)!);
    change({ ...ui!, panels: rest });
  }
  async function remove(p: Panel, host?: Host) {
    if (p.id.startsWith("note:")) change({ ...ui!, panels: places.filter((x) => x.id !== p.id) });
    else if (host?.added) { await api("DELETE", `/api/hosts/${enc(host.name)}`).catch((e: Error) => toast(e.message, true)); refresh(); }
    else edit(p.id, { hidden: true });
  }

  const slots = data.hosts.flatMap((h) => (h.now?.online && h.now.runner?.slots) || []);
  const ready = slots.filter((s) => !s.drain && s.activity === "idle").length;
  const busy = slots.filter((s) => s.activity === "busy").length;
  const paused = slots.filter((s) => s.drain).length;
  const queued = Object.values(data.github).reduce((sum, r) => sum + (r.queue?.entries.totalCount ?? 0), 0);
  const off = data.hosts.filter((h) => h.now && !h.now.online).length;
  const trouble = off + slots.filter(broken).length;
  const popupHost = popup && "host" in popup ? data.hosts.find((h) => h.name === popup.host) : undefined;

  return (
    <EvaShell theme={ui.theme} postProcessing={false} className={`console ${ui.density}`}>
      <ShellElement value={container}>
        <div ref={setContainer} />
        <header>
          <h1>{ui.title || FRESH.title}</h1>
          <div className="actions">
            {data.can_discover && <button className="eu-btn" onClick={() => setPopup({ kind: "find" })}><Radar />Find machines</button>}
            <button className="eu-btn" data-variant={editing ? "primary" : undefined} aria-pressed={editing} onClick={() => setEditing(!editing)}>{editing ? <Check /> : <SlidersHorizontal />}{editing ? "Done" : "Customize"}</button>
          </div>
        </header>
        {lost && <p className="problem banner" role="alert">The console app is not answering. What you see may be out of date.</p>}

        <div className="tiles">
          <EvaStatTile label={<><CircleCheck />Ready</>} value={ready} unit={`/ ${slots.length}`} caption="runners waiting for a job" tone={ready ? "ok" : "default"} />
          <EvaStatTile label={<><LoaderCircle />Running</>} value={busy} caption="jobs on your machines" tone={busy ? "warn" : "default"} />
          <EvaStatTile label={<><Pause />Paused</>} value={paused} caption="runners taking no jobs" className={paused ? "paused" : undefined} />
          <EvaStatTile label={<><GitMerge />Merge queue</>} value={queued} caption="pull requests" />
          <EvaStatTile label={<><TriangleAlert />Trouble</>} value={trouble} caption={off ? `${off} ${off === 1 ? "machine" : "machines"} not answering` : trouble ? "runners with a problem" : "nothing wrong"} tone={trouble ? "alert" : "default"} />
        </div>

        {editing && <section className="customizer" aria-label="Customize">
          <div className="eu-field"><span className="eu-field-label">Title</span><Draft aria-label="Title" value={ui.title} onDone={(title) => change({ ...ui, title: title.trim() })} /></div>
          <Pick label="Theme" value={ui.theme} options={EVA_THEMES.map((t) => [t.id, t.label])} onChange={(theme) => change({ ...ui, theme })} />
          <Pick label="Spacing" value={ui.density} options={[["comfortable", "Comfortable"], ["compact", "Compact"]]} onChange={(density) => change({ ...ui, density })} />
          <Pick label="Columns" value={String(ui.cols)} options={["1", "2", "3", "4", "5", "6"].map((n) => [n, n])} onChange={(n) => change({ ...ui, cols: Number(n) })} />
          <Pick label="Refresh" value={String(ui.every)} options={["2", "4", "10", "30"].map((n) => [n, `Every ${n}s`])} onChange={(n) => change({ ...ui, every: Number(n) })} />
          <button className="eu-btn" onClick={() => change({ ...ui, panels: [{ id: `note:${Date.now()}`, text: "" }, ...places] })}><StickyNote />Add a note</button>
          <button className="eu-btn" onClick={() => change({ ...FRESH, panels: places.filter((p) => p.id.startsWith("note:")).map(({ id, text }) => ({ id, text })) })}><RotateCcw />Reset layout</button>
          {hidden.length > 0 && <div className="hidden-list"><span className="soft">Hidden, click to show:</span>{hidden.map((x) => <button key={x.id} className="eu-btn" onClick={() => edit(x.id, { hidden: false })}><Eye />{x.title || byId.get(x.id)!.name}</button>)}</div>}
        </section>}

        <main style={{ "--cols": ui.cols } as React.CSSProperties}>
          {shown.map((x, i) => {
            const p = byId.get(x.id)!;
            const { sub, body, alert } = p.draw();
            const w = Math.min(x.w ?? p.w, ui.cols);
            const host = data.hosts.find((h) => `host:${h.name}` === p.id);
            const drag = editing ? {
              onDragOver: (e: DragEvent) => { if (dragging && dragging !== x.id) { e.preventDefault(); setOver(x.id); } },
              onDrop: (e: DragEvent) => { e.preventDefault(); if (dragging && dragging !== x.id) moveTo(dragging, x.id); setDragging(null); setOver(null); },
            } : {};
            return (
              <section key={x.id} className="panel" style={{ "--w": w } as React.CSSProperties} aria-label={x.title || p.name} data-alert={alert || undefined}
                data-over={(over === x.id && dragging !== x.id) || undefined} data-dragging={dragging === x.id || undefined} {...drag}>
                {/* The name is the handle, so text fields inside the panel still select text. */}
                <div className="head" draggable={editing} onDragStart={(e) => { e.dataTransfer.effectAllowed = "move"; e.dataTransfer.setData("text/plain", x.id); setDragging(x.id); }}
                  onDragEnd={() => { setDragging(null); setOver(null); }}>
                  {editing && <GripVertical />}<p.icon /><h2>{x.title || p.name}</h2><span className="sub">{sub ?? p.sub}</span>
                </div>
                {editing && <div className="editbar">
                  <Draft aria-label={`Title of ${p.name}`} placeholder={p.name} value={x.title ?? ""} onDone={(t) => edit(x.id, { title: t.trim() || undefined })} />
                  <button className="eu-btn" disabled={i === 0} aria-label={`Move ${p.name} earlier`} onClick={() => moveTo(x.id, shown[i - 1].id)}><ArrowLeft /></button>
                  <button className="eu-btn" disabled={i === shown.length - 1} aria-label={`Move ${p.name} later`} onClick={() => moveTo(x.id, shown[i + 1].id)}><ArrowRight /></button>
                  <button className="eu-btn" disabled={w <= 1} aria-label={`Make ${p.name} narrower`} onClick={() => edit(x.id, { w: w - 1 })}><Minus /></button>
                  <button className="eu-btn" disabled={w >= ui.cols} aria-label={`Make ${p.name} wider`} onClick={() => edit(x.id, { w: w + 1 })}><Plus /></button>
                  <button className="eu-btn" aria-label={`${p.id.startsWith("note:") || host?.added ? "Remove" : "Hide"} ${p.name}`} onClick={() => remove(p, host)}>{p.id.startsWith("note:") || host?.added ? <Trash2 /> : <EyeOff />}</button>
                </div>}
                <div className="body">{body}</div>
              </section>
            );
          })}
        </main>

        {popup?.kind === "log" && popupHost && <LogWindow host={popupHost} slot={popup.slot} onClose={() => setPopup(null)} />}
        {popup?.kind === "cap" && popupHost?.now?.runner && <CapWindow host={popupHost} runner={popupHost.now.runner} onClose={() => setPopup(null)}
          onSet={(rate) => { setPopup(null); run(`${popupHost.name}/cap`, "Setting…", "PUT", `/api/hosts/${enc(popupHost.name)}/cap/${rate}`); }} />}
        {popup?.kind === "gpu" && popupHost?.now?.runner?.gpu && <GpuWindow host={popupHost} runner={popupHost.now.runner} workloads={data.workloads} onClose={() => setPopup(null)}
          onRun={(body) => { setPopup(null); run(`${popupHost.name}/gpu`, "Starting…", "POST", `/api/hosts/${enc(popupHost.name)}/gpu`, body); }} />}
        {popup?.kind === "access" && popupHost?.now?.runner?.access?.filter((a) => a.group === popup.group).map((a) => <AccessWindow key={`${popupHost.name}/${a.group}`} host={popupHost} of={a} onClose={() => setPopup(null)}
          onSet={(rules) => { setPopup(null); act.setAccess(popupHost, a.group, rules); }} />)}
        {popup?.kind === "box" && popupHost?.now?.runner?.sandbox && <SandboxWindow host={popupHost} runner={popupHost.now.runner} what={popup.what} act={act} onClose={() => setPopup(null)} />}
        {popup?.kind === "agent" && popupHost?.now?.runner?.agents?.vms.filter((v) => v.name === popup.name).map((v) => <AgentWindow key={v.name} host={popupHost} vm={v} act={act} onClose={() => setPopup(null)} />)}
        {popup?.kind === "other" && popupHost?.now?.runner?.others?.filter((v) => v.name === popup.name).map((v) => <OtherWindow key={v.name} host={popupHost} of={v} act={act} onClose={() => setPopup(null)} />)}
        {popup?.kind === "find" && <FindWindow data={data} onAdded={refresh} onClose={() => setPopup(null)} />}
        <div className="eu-toast-stack toasts" role="status" aria-live="polite">
          {toasts.map((t) => <div key={t.id} className="eu-toast" data-variant={t.bad ? "emergency" : "mint"}>{t.bad ? <TriangleAlert className="mark alert" /> : <Check className="mark ok" />}<span className="eu-toast-msg">{t.text}</span>
            <button className="eu-toast-x" aria-label="Dismiss" onClick={() => setToasts((all) => all.filter((y) => y.id !== t.id))}><X /></button></div>)}
        </div>
      </ShellElement>
    </EvaShell>
  );
}
