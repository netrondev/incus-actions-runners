"use client";

import {
  Meter,
  MeterIndicator,
  MeterLabel,
  MeterTrack,
  MeterValue,
} from "@ui-sdk/react/meter";
import type { CSSProperties, ReactNode } from "react";
import {
  cx,
  gaugeValueLabel,
  type EvaGaugeSize,
  type EvaGaugeTone,
  type EvaGaugeValueDetails,
} from "./progress";

/** Where the value falls against `low` / `high` / `optimum` (as the HTML meter reads it). */
export type EvaMeterLevel = "optimum" | "suboptimal" | "critical";

export interface EvaMeterProps {
  /** The reading. Clamped to `min`..`max` for the fill. */
  value: number;
  min?: number;
  max?: number;
  /** Upper bound of the low region. */
  low?: number;
  /** Lower bound of the high region. */
  high?: number;
  /** The preferred value. Below `low` means low is good, above `high` means high is good, between means the middle is good. */
  optimum?: number;
  /** Text above the gauge, left. Omit and nothing is reserved for it. */
  label?: ReactNode;
  /** Show the value above the gauge, right. */
  showValue?: boolean;
  /** Replace the default "64%" readout. A string result is also read to screen readers. */
  formatValue?: (value: number, details: EvaGaugeValueDetails) => ReactNode;
  /** Tick marks under the gauge: `true` for 10 intervals, or the interval count. */
  ticks?: boolean | number;
  /** Draw as this many cells instead of a continuous bar. */
  segments?: number;
  /** Fixed colour. Omit to derive it from low / high / optimum (mint, amber, red). */
  tone?: EvaGaugeTone;
  /** Mark `low` and `high` on the track. Defaults to on when either is given. */
  marks?: boolean;
  size?: EvaGaugeSize;
  /** Draw the framed box around the gauge. */
  box?: boolean;
  className?: string;
  style?: CSSProperties;
  /** Accessible name when there is no text `label`. */
  "aria-label"?: string;
}

const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, n));

/** The HTML `<meter>` region algorithm. */
export function meterLevel(
  value: number,
  { min = 0, max = 100, low, high, optimum }: Pick<EvaMeterProps, "min" | "max" | "low" | "high" | "optimum">,
): EvaMeterLevel {
  const v = clamp(value, min, max);
  const lo = clamp(low ?? min, min, max);
  const hi = clamp(high ?? max, lo, max);
  const opt = clamp(optimum ?? (min + max) / 2, min, max);
  if (opt < lo) return v <= lo ? "optimum" : v <= hi ? "suboptimal" : "critical";
  if (opt > hi) return v >= hi ? "optimum" : v >= lo ? "suboptimal" : "critical";
  return v >= lo && v <= hi ? "optimum" : "suboptimal";
}

const LEVEL_TONE: Record<EvaMeterLevel, EvaGaugeTone> = {
  optimum: "mint",
  suboptimal: "amber",
  critical: "red",
};

export function EvaMeter({
  value,
  min = 0,
  max = 100,
  low,
  high,
  optimum,
  label,
  showValue = false,
  formatValue,
  ticks = false,
  segments,
  tone,
  marks,
  size = "md",
  box = false,
  className,
  style,
  "aria-label": ariaLabel,
}: EvaMeterProps) {
  const level = meterLevel(value, { min, max, low, high, optimum });
  const resolvedTone = tone ?? LEVEL_TONE[level];
  const hasLabel = label !== undefined && label !== null && label !== false;
  const head = hasLabel || showValue;
  const span = max - min || 1;
  const pct = (n: number) => `${(clamp((n - min) / span, 0, 1) * 100).toFixed(3)}%`;

  const showMarks = marks ?? (low !== undefined || high !== undefined);
  const markAt = [low, high].filter(
    (n): n is number => n !== undefined && n > min && n < max,
  );

  const tickCount = ticks === true ? 10 : typeof ticks === "number" ? Math.max(1, Math.round(ticks)) : 0;
  const cells = segments && segments > 0 ? Math.round(segments) : 0;
  const lit = cells ? Math.round((clamp((value - min) / span, 0, 1)) * cells) : 0;

  return (
    <Meter
      value={value}
      min={min}
      max={max}
      getValueLabel={gaugeValueLabel(formatValue)}
      aria-label={hasLabel ? undefined : (ariaLabel ?? "Meter")}
      className={cx("eu-progress eu-mtr", box && "eu-life-box eu-mtr-box", className)}
      style={style}
      data-tone={resolvedTone}
      data-level={level}
    >
      {head ? (
        <div className="eu-prog-head">
          {hasLabel ? <MeterLabel className="eu-field-label">{label}</MeterLabel> : null}
          {showValue ? (
            <MeterValue className="eu-ctrl-val eu-mtr-val">
              {formatValue
                ? (s) => formatValue(s.value, { min, max, percent: s.percent })
                : undefined}
            </MeterValue>
          ) : null}
        </div>
      ) : null}
      <div className="eu-mtr-rail">
        {cells ? (
          <MeterTrack className="eu-mtr-cells" data-size={size}>
            {Array.from({ length: cells }, (_, i) => (
              <span key={i} className="eu-mtr-cell" data-lit={i < lit ? "" : undefined} />
            ))}
            <MeterIndicator hidden />
          </MeterTrack>
        ) : (
          <MeterTrack className="eu-prog-track" data-size={size}>
            <MeterIndicator className="eu-prog-fill eu-mtr-fill" />
          </MeterTrack>
        )}
        {showMarks
          ? markAt.map((n) => (
              <span key={n} className="eu-mtr-mark" style={{ insetInlineStart: pct(n) }} aria-hidden />
            ))
          : null}
      </div>
      {tickCount ? (
        <div className="eu-mtr-ticks" aria-hidden>
          {Array.from({ length: tickCount + 1 }, (_, i) => (
            <span
              key={i}
              className="eu-mtr-tick"
              data-major={i === 0 || i === tickCount || i * 2 === tickCount ? "" : undefined}
              style={{ insetInlineStart: `${((i / tickCount) * 100).toFixed(3)}%` }}
            />
          ))}
        </div>
      ) : null}
    </Meter>
  );
}
