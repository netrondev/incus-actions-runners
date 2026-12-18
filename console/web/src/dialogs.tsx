import { Radio, RadioGroup, RadioIndicator } from "@ui-sdk/react/radio";
import { Check, Play, Plus, RefreshCw, Server, TriangleAlert, X } from "lucide-react";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { api, type Host, type Runner, type State, type Workload } from "./api";
import { Plate, Window } from "./parts";

export function LogWindow({ host, slot, onClose }: { host: Host; slot: string; onClose: () => void }) {
  const [text, setText] = useState("Loading…");
  const pre = useRef<HTMLPreElement>(null);
  const load = () => api<{ text: string }>("GET", `/api/hosts/${encodeURIComponent(host.name)}/logs/${encodeURIComponent(slot)}`)
    .then((r) => setText(r.text.trim() || "Nothing logged."), (e: Error) => setText(e.message));
  useEffect(() => { load(); }, [host.name, slot]);
  useEffect(() => { if (pre.current) pre.current.scrollTop = pre.current.scrollHeight; }, [text]);
  return (
    <Window wide title={slot === "gpu" ? `GPU switch log, ${host.name}` : `Log of ${slot}`} onClose={onClose}>
      <pre ref={pre} tabIndex={0}>{text}</pre>
      <div className="eu-dialog-actions"><button className="eu-btn" onClick={load}><RefreshCw />Reload</button></div>
    </Window>
  );
}

export const gpuName = (host: Host) => (host.now?.facts?.gpus ?? []).map((g) => g.match(/\[((GeForce|Radeon|RTX|Quadro)[^\]]*)\]/)?.[1]).find(Boolean) ?? "GPU";

const OTHER = "other image";
export function GpuWindow({ host, runner, workloads, onRun, onClose }: { host: Host; runner: Runner; workloads: Workload[]; onRun: (body: object) => void; onClose: () => void }) {
  const gpu = runner.gpu!;
  const fits = (w: Workload) => !host.vram_gb || !w.min_vram_gb || w.min_vram_gb <= host.vram_gb;
  const list = [...workloads].sort((a, b) => Number(fits(b)) - Number(fits(a)));
  const [chosen, setChosen] = useState((list.find((w) => w.name === gpu.workload?.name) ?? list.find(fits))?.name ?? OTHER);
  const preset = list.find((w) => w.name === chosen);
  const slot = runner.slots.find((s) => s.name === gpu.slot);
  const others = runner.slots.filter((s) => s.name !== gpu.slot).map((s) => s.name);
  const effect = gpu.workload ? `Replaces ${gpu.workload.name}.`
    : `The runner ${gpu.slot} pauses${slot?.activity === "busy" ? " once its current job is done" : ""}, and jobs that need its GPU wait or go to another machine.${others.length ? ` ${others.join(" and ")} keeps taking jobs.` : " This machine then takes no jobs."}`;

  function submit(e: FormEvent<HTMLFormElement>) {
    e.preventDefault();
    const v = Object.fromEntries(new FormData(e.currentTarget)) as Record<string, string>;
    if (preset) return onRun({ preset: preset.name, ...(v.models ? { ollama_models: v.models.split(/[\s,]+/).filter(Boolean) } : {}) });
    const folder = v.name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "custom";
    onRun({ custom: { name: v.name.trim(), image: v.image.trim(), port: Number(v.port), container_port: Number(v.container_port), volumes: v.keep ? { [`custom/${folder}`]: v.keep.trim() } : {} } });
  }
  const field = (label: string, name: string, props: React.InputHTMLAttributes<HTMLInputElement> = {}) => (
    <label className="eu-field"><span className="eu-field-label">{label}</span><input className="eu-input" name={name} {...props} /></label>
  );
  return (
    <Window title={`What should ${host.name}’s ${gpuName(host)} run?`} onClose={onClose}>
      <form onSubmit={submit} className="stack">
        <RadioGroup value={chosen} onValueChange={(v) => v && setChosen(v)} className="eu-radio-group choices" aria-label="Workload">
          {[...list, null].map((w) => (
            <label key={w?.name ?? OTHER} className="eu-radio-row">
              <Radio value={w?.name ?? OTHER} className="eu-radio-btn"><RadioIndicator className="eu-radio-dot" /></Radio>
              <span><span className="eu-check-label">{w?.name ?? "Other image…"}</span><br /><span className="soft">{w?.description ?? "Any Docker image that serves HTTP."}</span>
                {w && !fits(w) && <><br /><span className="warn"><TriangleAlert /> Wants {w.min_vram_gb} GB of GPU memory; this card has {host.vram_gb} GB</span></>}</span>
            </label>
          ))}
        </RadioGroup>
        {preset && preset.ollama_models.length > 0 && <div key={preset.name}>{field("Models (from ollama.com/library or hf.co/…, separated by spaces)", "models",
          { required: true, defaultValue: (gpu.workload?.name === preset.name ? gpu.workload.ollama_models : preset.ollama_models).join(" ") })}</div>}
        {!preset && <>
          {field("Name", "name", { required: true, maxLength: 60, pattern: "[A-Za-z0-9._:+ \\-]+", placeholder: "vLLM" })}
          {field("Docker image", "image", { required: true, placeholder: "vllm/vllm-openai:latest" })}
          <div className="two">{field("Port in the container", "container_port", { type: "number", required: true, min: 1, max: 65535 })}{field(`Port on ${host.name}`, "port", { type: "number", required: true, min: 1024, max: 65535 })}</div>
          {field("Folder to keep (path in the container)", "keep", { placeholder: "/root/.cache/huggingface", pattern: "/[^:]*" })}
        </>}
        <p className="soft">{effect} Anyone on your network can use it on {host.address}, without a password.</p>
        <div className="eu-dialog-actions"><button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button><button className="eu-btn" data-variant="primary"><Play />Run it</button></div>
      </form>
    </Window>
  );
}

export function CapWindow({ host, runner, onSet, onClose }: { host: Host; runner: Runner; onSet: (rate: number) => void; onClose: () => void }) {
  return (
    <Window title={`Internet cap for ${host.name}’s VMs`} onClose={onClose}>
      <form className="stack" onSubmit={(e) => { e.preventDefault(); onSet(Number(new FormData(e.currentTarget).get("rate"))); }}>
        <label className="eu-field"><span className="eu-field-label">MB/s for each VM, down and up (0 for no cap)</span>
          <input className="eu-input" name="rate" type="number" min={0} max={9999} step={1} required autoFocus defaultValue={runner.net?.cap ?? 5} /></label>
        <p className="soft">Takes effect at once, without interrupting anything. Every VM gets this much for itself, so two busy VMs use twice as much of your line. Traffic on your local network and the build caches copied to the NAS are never capped.</p>
        <div className="eu-dialog-actions"><button type="button" className="eu-btn" onClick={onClose}><X />Cancel</button><button className="eu-btn" data-variant="primary"><Check />Set</button></div>
      </form>
    </Window>
  );
}

interface Machine { address: string; name: string }
export function FindWindow({ data, onAdded, onClose }: { data: State; onAdded: () => void; onClose: () => void }) {
  const [machines, setMachines] = useState<Machine[] | null>(null);
  const [error, setError] = useState("");
  const [users, setUsers] = useState<Record<string, string>>({});
  useEffect(() => { api<{ machines: Machine[] }>("POST", "/api/discover").then((r) => setMachines(r.machines), (e: Error) => setError(e.message)); }, []);
  const known = new Set(data.hosts.flatMap((x) => [x.address, x.name, String(x.now?.facts?.hostname ?? "")].map((s) => s.toLowerCase())));
  const shown = (m: Machine) => known.has(m.address) || (m.name !== "" && (known.has(m.name.toLowerCase()) || known.has(m.name.split(".")[0].toLowerCase())));
  const user = (m: Machine) => users[m.address] ?? data.hosts[0]?.user ?? "root";
  const add = (m: Machine) => api("POST", "/api/hosts", { name: m.name.split(".")[0] || m.address, address: m.address, user: user(m).trim(), kind: "server" })
    .then(() => { setError(""); onAdded(); }, (e: Error) => setError(e.message));
  return (
    <Window title="Machines on the network" onClose={onClose}>
      {!machines && !error && <p className="soft">Looking for machines that accept SSH…</p>}
      {error && <p className="problem" role="alert">{error}</p>}
      {machines && <ul className="rows">{machines.map((m) => (
        <li key={m.address}><div className="what"><b><Server className="soft" />{m.name || m.address}</b>{m.name && <div className="soft">{m.address}</div>}</div>
          {shown(m) ? <Plate is={["ok", "Shown"]} /> : <div className="actions">
            <input className="eu-input user" value={user(m)} aria-label={`User on ${m.address}`} onChange={(e) => setUsers({ ...users, [m.address]: e.target.value })} />
            <button className="eu-btn" onClick={() => add(m)}><Plus />Add</button></div>}
        </li>))}</ul>}
      <p className="soft">Added machines are only shown. Your SSH key has to be allowed on them, and their host key accepted once in a terminal.</p>
    </Window>
  );
}
