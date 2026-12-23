// What /api/state returns, and how changes are asked for.

export interface Slot {
  name: string; activity: string; since: number; detail: string; unit: string; vm: string; drain: boolean;
  cpu: string; memory: string; labels: string[]; gpu: boolean;
}
export interface Workload { name: string; description?: string; image: string; port: number; min_vram_gb?: number; ollama_models: string[]; ollama_create?: { model: string }[] }
interface Copy { file: string; done: number; total: number; rate?: number }
export interface Gpu {
  slot: string; vm: string; workload: Workload | null; phase: string; phase_since: number; switching: boolean;
  download?: Copy & { from_nas?: boolean } | null; store?: Copy & { state: string } | null;
  stats: { util: number | null; mem_used: number; mem_total: number; temp: number | null; watts: number | null } | null;
}
export interface VmNet { name: string; ip: string; down_rate?: number; up_rate?: number }
export interface Place { to: string; port: string; proto: "" | "tcp" | "udp" }
/** in_force is null when the machine could not say. */
export interface Access { group: "jobs" | "gpu" | "sandbox"; mode: "internet" | "only"; allow: Place[]; in_force: boolean | null; refused: string[] }
export interface Sandbox { state: "none" | "creating" | "running" | "stopped"; phase: string; phase_since: number; cpu: number | null; memory: number | null; room?: number }
/** A VM an AI session asked for. `state` is "busy" while it is made, started or stopped, and "failed" when there is no VM. */
export interface Agent {
  name: string; state: string; phase: string; made_by?: string | null; cpu?: number | null; memory?: number | null;
  saved?: number | null; unsaved?: boolean; used?: number | null; save?: string | null; ip?: string | null;
}
export interface Agents { vms: Agent[]; room: number; pausable: number; idle_after?: number }
/** An instance the console did not make. Sizes are in bytes; what it uses is missing or 0 when it can't tell.
 * `template` is the one runner VMs are copied from: it can't be deleted from here. */
export interface Other {
  name: string; type: "virtual-machine" | "container"; status: string; since?: string; cpu?: number | null; memory?: number | null; template?: boolean;
  /** As a machine's `cpu`: [time, all, vCPU 0, …] in percent. */
  cpu_history?: number[][];
  mem_used?: number | null; disk_used?: number | null; disk_total?: number | null;
}
export interface Runner { others?: Other[] | null; access?: Access[] | null; sandbox?: Sandbox | null; agents?: Agents | null; net?: { cap: number; in_force: boolean; vms: VmNet[] } | null; installed: number; version: string | number; code?: string; stale?: string[]; slots: Slot[]; gpu: Gpu | null; pool: { total: number; used: number } | null }
export interface Facts {
  hostname: string; uptime: number; cpus: number; cpu_model: string; load: number; mem_total_kb: number; mem_available_kb: number;
  mem_used_kb: number; mem_shared_kb: number; mem_cache_kb: number; mem?: number[][]; cpu?: number[][]; net_dev?: string; net_rx_rate?: number; net_tx_rate?: number;
  disk_path: string; disk_total_kb: number; disk_used_kb: number; gpus: string[]; containers: { name: string; status: string }[];
}
export interface Host {
  name: string; address: string; user: string; kind: "runner" | "server"; vram_gb: number | null; added: boolean;
  now: { online: boolean; error?: string; facts: Facts; runner?: Runner; you?: string | null } | null;
}
export interface Run {
  id: number; title: string; workflow: string; event: string; sha: string; branch: string; status: string; conclusion: string | null; url: string;
  started_at: string; updated_at: string; jobs: { name: string; status: string; conclusion: string | null; url: string; runner: string | null }[];
}
interface Pr {
  number: number; title: string; url: string; isDraft: boolean; updatedAt: string; isInMergeQueue: boolean; author: { login: string } | null;
  autoMergeRequest: object | null; commits: { nodes: { commit: { statusCheckRollup: { state: string } | null } }[] };
}
interface QueueEntry {
  position: number; state: string; enqueuedAt: string; estimatedTimeToMerge: number | null; enqueuer: { login: string } | null;
  pullRequest: { number: number; title: string; url: string } | null;
}
export interface Repo {
  url: string; error?: string; checked_at?: number; runs: Run[]; prs: { totalCount: number; nodes: Pr[] } | null;
  queue: { url: string; entries: { totalCount: number; nodes: QueueEntry[] } } | null;
}
/** What the console would install: a machine with another `code` has something else. */
export interface Release { version: string; code: string }
export interface State {
  time: number; hosts: Host[]; repos: string[]; github: Record<string, Repo>; workloads: Workload[]; release: Release; can_discover: boolean; ui: unknown;
}

export async function api<T = { message?: string }>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(path, {
    method,
    headers: { "x-console": "1", ...(body === undefined ? {} : { "content-type": "application/json" }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  let out;
  try { out = JSON.parse(text); } catch { out = { error: text }; }
  if (!res.ok) throw new Error(out.error || `the app answered ${res.status}`);
  return out;
}

// --- Times and sizes ---
let skew = 0; // the app's clock minus the browser's
export const setClock = (t: number) => { skew = t - Date.now() / 1000; };
export const now = () => Date.now() / 1000 + skew;
export const epoch = (t: string | number) => (typeof t === "number" ? t : Date.parse(t) / 1000);
export function span(seconds: number) {
  const s = Math.max(0, Math.round(seconds));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
  return `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
}
export const speed = (bytes: number) => `${(bytes / 1e6).toFixed(bytes < 99.95e6 ? 1 : 0)} MB/s`;
/** "511 / 1888 GB", both in the unit that suits the total. */
export const ofTotal = (used: number, total: number) => total >= 1e12 ? `${(used / 1e12).toFixed(2)} / ${(total / 1e12).toFixed(2)} TB` : `${Math.round(used / 1e9)} / ${Math.round(total / 1e9)} GB`;
/** Memory, in the GB that 1024 MB make. */
export const gib = (bytes: number) => Number((bytes / 2 ** 30).toFixed(1));
export const percent = (used: number, total: number) => `${total > 0 ? Math.round((100 * used) / total) : 0}%`;
export const gb = (bytes: number) => (bytes >= 1e12 ? `${(bytes / 1e12).toFixed(1)} TB` : `${Math.round(bytes / 1e9)} GB`);
