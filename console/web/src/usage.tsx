import { Cpu, MemoryStick } from "lucide-react";
import { useState, type PointerEvent } from "react";
import { now, span, type Facts } from "./api";

const LENGTH = 60; // samples the app keeps

/** Percentages over time, newest at the right edge. The scale is always 0 to 100. */
function Graph({ values, mark }: { values: number[]; mark?: number }) {
  const x = (i: number) => LENGTH - values.length + i;
  const line = values.map((v, i) => `${x(i)},${100 - v}`).join(" ");
  return (
    <svg viewBox={`0 0 ${LENGTH - 1} 100`} preserveAspectRatio="none" aria-hidden>
      {values.length > 1 && <><polygon points={`${x(0)},100 ${line} ${LENGTH - 1},100`} /><polyline points={line} /></>}
      {mark !== undefined && <line x1={x(mark)} x2={x(mark)} y1="0" y2="100" />}
    </svg>
  );
}

/** The time of the sample under the pointer. */
function timeAt(e: PointerEvent<HTMLElement>, history: number[][]): number | undefined {
  const box = e.currentTarget.getBoundingClientRect();
  const i = Math.round(((e.clientX - box.left) / box.width) * (LENGTH - 1)) - (LENGTH - history.length);
  return history[Math.max(0, Math.min(history.length - 1, i))]?.[0];
}

/** Each sample: [time, all cores, core 0, core 1, ...], in percent. `idle` is said while the pointer is elsewhere. */
export function CpuGraphs({ history, idle, core = "Core" }: { history: number[][]; idle: string; core?: string }) {
  const [at, setAt] = useState<{ core: number; time?: number } | null>(null); // core -1: all
  const cores = (history.at(-1)?.length ?? 2) - 2;
  const mark = at?.time === undefined ? -1 : history.findIndex((s) => s[0] === at.time);
  const sample = history[mark] ?? history.at(-1);
  const what = at && at.core >= 0 ? `${core} ${at.core}` : mark >= 0 ? `${span(now() - history[mark][0])} ago` : idle;
  return (
    <div className="cpu" onPointerLeave={() => setAt(null)}>
      <div className="cpu-head"><span className="eu-field-label"><Cpu /> CPU</span><span className="soft figures">{what}</span>
        <span className="figures cpu-now">{sample ? `${sample[(at?.core ?? -1) + 2]}%` : "…"}</span></div>
      <div className="graph all" role="img" aria-label={`CPU, all cores: ${history.at(-1)?.[1] ?? "?"}%`} onPointerMove={(e) => setAt({ core: -1, time: timeAt(e, history) })}><Graph values={history.map((s) => s[1])} mark={mark < 0 ? undefined : mark} /></div>
      {cores > 0 && <div className="cores" style={{ gridTemplateColumns: `repeat(${cores % 8 ? Math.min(cores, 6) : 8}, 1fr)` }}>
        {Array.from({ length: cores }, (_, c) => (
          <div key={c} className="graph" role="img" aria-label={`${core} ${c}: ${history.at(-1)![c + 2]}%`} onPointerEnter={() => setAt({ core: c })}><Graph values={history.map((s) => s[c + 2])} /></div>
        ))}</div>}
    </div>
  );
}

const KINDS = [["programs", "Programs"], ["shared", "Shared, VMs"], ["cache", "Cache"]] as const;

/** Each sample: [time, programs, shared, cache], in kB. Cache is given up when something needs the room. */
export function MemoryGraph({ facts: f, note }: { facts: Facts; note?: string }) {
  const [time, setTime] = useState<number>();
  const history = f.mem ?? [];
  const total = f.mem_total_kb;
  const mark = time === undefined ? -1 : history.findIndex((s) => s[0] === time);
  const sample = (history[mark] ?? [0, f.mem_used_kb, f.mem_shared_kb, f.mem_cache_kb]).slice(1);
  const size = (kb: number) => (kb / 1048576).toFixed(1);
  const x = (i: number) => LENGTH - history.length + i;
  const below = (s: number[], k: number) => 100 - (100 * s.slice(1, k + 1).reduce((a, b) => a + b, 0)) / total;
  return (
    <div className="cpu" onPointerLeave={() => setTime(undefined)} title={note}>
      <div className="cpu-head"><span className="eu-field-label"><MemoryStick /> Memory</span>
        <span className="soft figures">{mark >= 0 ? `${span(now() - history[mark][0])} ago, ` : ""}{Math.round((100 * (sample[0] + sample[1])) / total)}%</span>
        <span className="figures cpu-now">{size(sample[0] + sample[1])} / {size(total)} GB</span></div>
      <div className="mem-bar">{KINDS.map(([kind], k) => <i key={kind} className={kind} style={{ width: `${(100 * sample[k]) / total}%` }} />)}</div>
      <div className="graph all" role="img" aria-label="Memory over the last minutes" onPointerMove={(e) => setTime(timeAt(e, history))}>
        <svg viewBox={`0 0 ${LENGTH - 1} 100`} preserveAspectRatio="none" aria-hidden>
          {history.length > 1 && KINDS.map(([kind], k) => <polygon key={kind} className={kind}
            points={[...history.map((s, i) => `${x(i)},${below(s, k + 1)}`), ...history.map((s, i) => `${x(i)},${below(s, k)}`).reverse()].join(" ")} />)}
          {mark >= 0 && <line x1={x(mark)} x2={x(mark)} y1="0" y2="100" />}
        </svg></div>
      <div className="mem-key figures">{KINDS.map(([kind, name], k) => <span key={kind}><i className={kind} />{name} <b>{size(sample[k])}</b></span>)}
        <span><i />Free <b>{size(Math.max(0, total - sample[0] - sample[1] - sample[2]))}</b></span></div>
    </div>
  );
}
