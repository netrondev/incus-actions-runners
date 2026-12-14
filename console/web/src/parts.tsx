// Small pieces shared by the panels, on top of EVA-UI.
import { Select, SelectContent, SelectItem, SelectItemText, SelectList, SelectTrigger, SelectValue } from "@ui-sdk/react/select";
import { Dialog, DialogBackdrop, DialogClose, DialogContent, DialogTitle } from "@ui-sdk/react/dialog";
import { Check, ChevronDown, CircleDashed, LoaderCircle, Pause, X, type LucideIcon } from "lucide-react";
import { createContext, useContext, useEffect, useState, type ReactNode } from "react";
import { EvaMeter } from "./evangelion/meter";
import { EvaStatusPlate, type EvaStatusTone } from "./evangelion/sync/status-plate";
import { epoch, now, span } from "./api";

/** Popups have to open inside the themed shell, where its colors are defined. */
export const ShellElement = createContext<HTMLElement | null>(null);

/** EVA-UI's tones, plus blue for what is paused. The icon follows the tone unless one is given. */
export type Tone = [EvaStatusTone | "paused", string, LucideIcon?];
const ICON: Record<Tone[0], LucideIcon> = { ok: Check, warn: LoaderCircle, alert: X, neutral: CircleDashed, paused: Pause };
export const Plate = ({ is: [tone, label, icon] }: { is: Tone }) => {
  const Icon = icon ?? ICON[tone];
  return <EvaStatusPlate className={tone === "paused" ? "plate paused" : "plate"} live={false} tone={tone === "paused" ? "neutral" : tone}
    label={<><Icon className={Icon === LoaderCircle ? "turn" : undefined} strokeWidth={2.5} />{label}</>} />;
};
/** Only the icon, for lists under something that already has a plate. */
export const Mark = ({ is: [tone, label, icon] }: { is: Tone }) => {
  const Icon = icon ?? ICON[tone];
  return <Icon className={`mark ${tone}${Icon === LoaderCircle ? " turn" : ""}`} strokeWidth={2.5} role="img" aria-label={label} aria-hidden={false} />;
};

export function Since({ t, after = "" }: { t: string | number; after?: string }) {
  const [, tick] = useState(0);
  useEffect(() => { const id = setInterval(() => tick((n) => n + 1), 1000); return () => clearInterval(id); }, []);
  return <time>{span(now() - epoch(t))}{after}</time>;
}

/** Links come from GitHub and hosts: only web addresses become links. */
export const Out = ({ to, children }: { to?: string | null; children: ReactNode }) =>
  /^https?:\/\//.test(to ?? "") ? <a href={to!} target="_blank" rel="noreferrer">{children}</a> : <span>{children}</span>;

/** `limits` turns the bar amber, then red, where a high reading is a problem; without it the bar keeps its color. */
export const Gauge = ({ icon: Icon, label, used, total, text, amount, limits, high = 90 }: { icon: LucideIcon; label: string; used: number; total: number; text: string; amount?: string; limits?: boolean; high?: number }) => (
  <div title={text}>
    <EvaMeter label={<><Icon />{label}</>} value={total > 0 ? Math.min(100, (used / total) * 100) : 0} showValue formatValue={(v) => amount ?? `${Math.round(v)}%`} size="sm"
      {...(limits ? { low: high > 100 ? 90 : 75, high: Math.min(high, 100), optimum: 0, marks: false } : { tone: "amber" as const, className: "plain" })} />
  </div>
);

export function Pick<T extends string>({ label, value, options, onChange }: { label: string; value: T; options: [T, string][]; onChange: (v: T) => void }) {
  const container = useContext(ShellElement);
  return (
    <div className="eu-field">
      <span className="eu-field-label">{label}</span>
      <Select value={value} onValueChange={(v) => v !== null && onChange(v as T)} container={container ?? undefined}>
        <SelectTrigger className="eu-select-trigger" aria-label={label}><SelectValue>{options.find(([v]) => v === value)?.[1]}</SelectValue><ChevronDown /></SelectTrigger>
        <SelectContent className="eu-select-content"><SelectList className="eu-select-list">
          {options.map(([v, text]) => <SelectItem key={v} value={v} className="eu-select-item"><SelectItemText>{text}</SelectItemText></SelectItem>)}
        </SelectList></SelectContent>
      </Select>
    </div>
  );
}

export function Window({ title, wide, onClose, children }: { title: string; wide?: boolean; onClose: () => void; children: ReactNode }) {
  const container = useContext(ShellElement);
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose(); }} container={container ?? undefined}>
      <DialogBackdrop className="eu-dialog-backdrop" />
      <DialogContent className={wide ? "eu-dialog window wide" : "eu-dialog window"}>
        <div className="eu-dialog-inner">
          <div className="window-head"><DialogTitle className="eu-dialog-title">{title}</DialogTitle>
            <DialogClose className="eu-btn" aria-label="Close"><X /></DialogClose></div>
          {children}
        </div>
      </DialogContent>
    </Dialog>
  );
}

/** A text field that reports when it is left, so a refresh never fights with typing. */
export function Draft({ value, onDone, area, ...rest }: { value: string; onDone: (v: string) => void; area?: boolean; placeholder?: string; "aria-label": string }) {
  const [text, setText] = useState(value);
  useEffect(() => setText(value), [value]);
  const props = { ...rest, value: text, onBlur: () => text !== value && onDone(text) };
  return area ? <textarea className="eu-textarea" rows={5} {...props} onChange={(e) => setText(e.target.value)} />
    : <input className="eu-input" {...props} onChange={(e) => setText(e.target.value)} onKeyDown={(e) => e.key === "Enter" && e.currentTarget.blur()} />;
}
