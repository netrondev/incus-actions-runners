"use client";

import type { CSSProperties, ReactNode } from "react";
import { cx, type EvaGaugeTone } from "./progress";

export interface EvaLevelBarsColumn {
  key: string;
  /** Text under the column. Also its accessible name when it is a string. */
  label?: ReactNode;
  value: number;
  /** Top of this column's scale. Defaults to the component's `max`. */
  max?: number;
  /** Fixed colour. Omit for the default, which turns red below `threshold`. */
  tone?: EvaGaugeTone;
}

export interface EvaLevelBarsProps {
  columns: EvaLevelBarsColumn[];
  /** Cells per column. */
  segments?: number;
  /** Default top of scale for columns without their own `max`. */
  max?: number;
  /** A level in `max` units. Columns below it turn red, and a line marks it. */
  threshold?: number;
  /** Draw the threshold line. `false` keeps the red columns but hides the line. */
  thresholdLine?: boolean;
  /** Text at the right of the heading, e.g. "MIN 55%". */
  thresholdLabel?: ReactNode;
  /** Heading at the top left. Omit and nothing is reserved for it. */
  label?: ReactNode;
  /** Show the column labels row. */
  labels?: boolean;
  /** Draw the framed box. */
  box?: boolean;
  className?: string;
  style?: CSSProperties;
  /** Accessible name of the group when there is no text `label`. */
  "aria-label"?: string;
}

const clamp01 = (n: number) => Math.min(1, Math.max(0, n));
const text = (n: ReactNode) => (typeof n === "string" || typeof n === "number" ? String(n) : undefined);

export function EvaLevelBars({
  columns,
  segments = 8,
  max = 100,
  threshold,
  thresholdLine = true,
  thresholdLabel,
  label,
  labels = true,
  box = false,
  className,
  style,
  "aria-label": ariaLabel,
}: EvaLevelBarsProps) {
  const n = Math.max(1, Math.round(segments));
  const limit = threshold === undefined ? undefined : clamp01(threshold / (max || 1));
  const hasLabel = label !== undefined && label !== null && label !== false;
  const hasThresholdLabel = thresholdLabel !== undefined && thresholdLabel !== null && thresholdLabel !== false;
  const showLabels = labels && columns.some((c) => c.label !== undefined && c.label !== null);

  return (
    <div
      role="group"
      aria-label={text(label) ?? ariaLabel}
      className={cx("eu-mtr eu-mtr-lb", box && "eu-life-box eu-mtr-box", className)}
      style={style}
    >
      {hasLabel || hasThresholdLabel ? (
        <div className="eu-life-head" aria-hidden={text(label) ? true : undefined}>
          <span>{hasLabel ? label : null}</span>
          {hasThresholdLabel ? <span className="eu-txt-alert">{thresholdLabel}</span> : null}
        </div>
      ) : null}

      <div className="eu-mtr-lb-plot">
        {limit !== undefined && thresholdLine ? (
          <div className="eu-safety-line" style={{ bottom: `${(limit * 100).toFixed(3)}%` }} aria-hidden />
        ) : null}
        {columns.map((c) => {
          const colMax = c.max ?? max;
          const frac = clamp01(c.value / (colMax || 1));
          const lit = c.value <= 0 ? 0 : Math.max(1, Math.round(frac * n));
          const below = limit !== undefined && frac < limit;
          const bad = c.tone === "red" || (c.tone === undefined && below);
          const custom = c.tone === "amber" || c.tone === "grey" ? c.tone : undefined;
          const pctText = `${Math.round(frac * 100)}%`;
          return (
            <div
              key={c.key}
              role="meter"
              aria-label={text(c.label) ?? c.key}
              aria-valuemin={0}
              aria-valuemax={colMax}
              aria-valuenow={Math.min(colMax, Math.max(0, c.value))}
              aria-valuetext={below ? `${pctText}, below threshold` : pctText}
              className="eu-life-segs"
              data-tone={custom}
            >
              {Array.from({ length: n }, (_, i) => (
                <span
                  key={i}
                  className="eu-life-seg"
                  data-lit={n - i <= lit ? "true" : "false"}
                  data-bad={bad ? "true" : "false"}
                  data-tone={custom}
                />
              ))}
            </div>
          );
        })}
      </div>

      {showLabels ? (
        <div className="eu-mtr-lb-labels" aria-hidden>
          {columns.map((c) => {
            const frac = clamp01(c.value / ((c.max ?? max) || 1));
            const bad = c.tone === "red" || (c.tone === undefined && limit !== undefined && frac < limit);
            const custom = c.tone === "amber" || c.tone === "grey" ? c.tone : undefined;
            return (
              <span key={c.key} className="eu-life-lbl" data-bad={bad ? "true" : "false"} data-tone={custom}>
                {c.label}
              </span>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}
