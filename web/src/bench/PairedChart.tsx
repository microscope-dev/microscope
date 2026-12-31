import { createMemo, createSignal, For, Show } from "solid-js";

import {
  formatNs,
  formatPct,
  formatSi,
  type MetricSummary,
  type PairObservation,
  type PairedComparisonStats,
} from "./model";

import styles from "./bench.module.css";

interface Props {
  stats: PairedComparisonStats;
  pairs: readonly PairObservation[];
  baselineLabel: string;
  candidateLabel: string;
}

interface TimeAxis {
  loNs: number;
  hiNs: number;
  ticksNs: number[];
  formatTick: (ns: number) => string;
}

function shortLabel(name: string, max = 14): string {
  const trimmed = name.trim();
  if (trimmed.length <= max) return trimmed;
  return `${trimmed.slice(0, max - 1)}…`;
}

function chooseTimeUnit(maxNs: number): { scale: number; unit: string } {
  if (maxNs >= 1_000_000_000) return { scale: 1e9, unit: "s" };
  if (maxNs >= 1_000_000) return { scale: 1e6, unit: "ms" };
  if (maxNs >= 1_000) return { scale: 1e3, unit: "us" };
  return { scale: 1, unit: "ns" };
}

/** Computes a clean 1-2-2.5-5 stepped axis in a single consistent time unit. */
function buildTimeAxis(minNs: number, maxNs: number): TimeAxis {
  const safeMax = Math.max(1, maxNs);
  const { scale, unit } = chooseTimeUnit(safeMax);
  const minU = Math.max(0, minNs) / scale;
  const maxU = safeMax / scale;

  const anchor = minU <= maxU * 0.6 ? 0 : Math.max(0, minU - (maxU - minU) * 0.12);
  const rawSpan = Math.max(1e-9, maxU - anchor);
  const rawStep = rawSpan / 4;
  const mag = 10 ** Math.floor(Math.log10(rawStep));
  const norm = rawStep / mag;
  const niceNorm = norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 2.5 ? 2.5 : norm <= 5 ? 5 : 10;
  const step = niceNorm * mag;

  const loU = Math.max(0, Math.floor(anchor / step) * step);
  let hiU = Math.ceil((maxU + rawSpan * 0.05) / step) * step;
  if (hiU <= loU) hiU = loU + step * 2;

  const ticksU: number[] = [];
  for (let i = 0; i <= 10; i++) {
    const val = loU + i * step;
    ticksU.push(val);
    if (val >= hiU - step * 1e-6) break;
  }
  const actualHiU = ticksU.at(-1) ?? hiU;
  const decimals = step >= 1 ? 0 : step >= 0.1 ? 1 : 2;

  return {
    loNs: loU * scale,
    hiNs: actualHiU * scale,
    ticksNs: ticksU.map((u) => u * scale),
    formatTick: (ns: number) => `${(ns / scale).toFixed(decimals)} ${unit}`,
  };
}

/**
 * Synchronized two-panel wall-time charts:
 *  - Left: Wall-time distribution for baseline vs candidate (IQR box, median bar, individual runs)
 *  - Right: Wall time by run order for both programs, highlighting drift or spikes
 * Hovering or clicking any run highlights the matched pair across both charts.
 */
export function PairedChart(props: Props) {
  const [activePairIdx, setActivePairIdx] = createSignal<number | null>(null);

  const usablePairs = createMemo(() => props.pairs.filter((p) => p.usable));

  const activePair = createMemo(() => {
    const idx = activePairIdx();
    if (idx === null) return null;
    return props.pairs.find((p) => p.pair_index === idx) ?? null;
  });

  const activeIndexInPairs = createMemo(() => {
    const idx = activePairIdx();
    if (idx === null) return -1;
    return props.pairs.findIndex((p) => p.pair_index === idx);
  });

  const axis = createMemo(() => {
    const vals: number[] = [];
    for (const pair of usablePairs()) {
      vals.push(pair.baseline.wall_ns, pair.candidate.wall_ns);
    }
    const addSummary = (s?: MetricSummary) => {
      if (!s) return;
      vals.push(s.min, s.max, s.q25, s.q75, s.median);
    };
    addSummary(props.stats.baseline_wall);
    addSummary(props.stats.candidate_wall);
    if (vals.length === 0) return buildTimeAxis(0, 1_000_000);
    return buildTimeAxis(Math.min(...vals), Math.max(...vals));
  });

  // Left chart geometry (wall-time distribution lanes)
  const distW = 540;
  const distH = 188;
  const dPadL = 74;
  const dPadR = 18;
  const dPlotW = distW - dPadL - dPadR;
  const baseLaneY = 62;
  const candLaneY = 128;
  const distX = (ns: number) => {
    const { loNs, hiNs } = axis();
    const frac = (ns - loNs) / (hiNs - loNs || 1);
    return dPadL + Math.max(0, Math.min(1, frac)) * dPlotW;
  };

  // Right chart geometry (wall time by run order)
  const runW = 540;
  const runH = 188;
  const rPadL = 62;
  const rPadR = 18;
  const rPadT = 22;
  const rPadB = 30;
  const rPlotW = runW - rPadL - rPadR;
  const rPlotH = runH - rPadT - rPadB;
  const runX = (idx: number, count: number) => {
    if (count <= 1) return rPadL + rPlotW / 2;
    return rPadL + (idx / (count - 1)) * rPlotW;
  };
  const runY = (ns: number) => {
    const { loNs, hiNs } = axis();
    const frac = (hiNs - ns) / (hiNs - loNs || 1);
    return rPadT + Math.max(0, Math.min(1, frac)) * rPlotH;
  };

  const buildPath = (pick: (p: PairObservation) => number) => {
    const all = props.pairs;
    const n = all.length;
    const segments: string[] = [];
    for (let i = 0; i < n; i++) {
      const p = all[i];
      if (!p || !p.usable) continue;
      const x = runX(i, n).toFixed(1);
      const y = runY(pick(p)).toFixed(1);
      segments.push(`${segments.length === 0 ? "M" : "L"}${x},${y}`);
    }
    return segments.join(" ");
  };

  const basePath = createMemo(() => buildPath((p) => p.baseline.wall_ns));
  const candPath = createMemo(() => buildPath((p) => p.candidate.wall_ns));
  const baseShort = () => shortLabel(props.baselineLabel, 10);
  const candShort = () => shortLabel(props.candidateLabel, 10);

  return (
    <div class={styles.chartsRow}>
      {/* Left panel: Wall time distribution */}
      <section class={styles.chartCard} aria-label="Wall time distribution">
        <div class={styles.chartHeader}>
          <h3>Wall time distribution</h3>
          <div class={styles.legend}>
            <span class={styles.legendItem}>
              <span class={`${styles.dot} ${styles.dotBase}`} /> {shortLabel(props.baselineLabel)}
            </span>
            <span class={styles.legendItem}>
              <span class={`${styles.dot} ${styles.dotCand}`} /> {shortLabel(props.candidateLabel)}
            </span>
            <span
              class={styles.legendItem}
              title="Shaded box spans middle 50% (IQR); bar is median"
            >
              <span class={styles.bandSwatch} /> median &amp; IQR
            </span>
          </div>
        </div>

        <svg
          class={styles.chartSvg}
          viewBox={`0 0 ${distW} ${distH}`}
          role="img"
          aria-label="Wall-time run distribution for baseline and candidate"
        >
          <text x={dPadL} y={14} class={styles.dirFaster} text-anchor="start">
            ← Faster
          </text>

          {/* Vertical gridlines */}
          <For each={axis().ticksNs}>
            {(tick) => (
              <line
                x1={distX(tick)}
                y1={22}
                x2={distX(tick)}
                y2={distH - 26}
                class={styles.gridLine}
              />
            )}
          </For>

          {/* Lane divider */}
          <line x1={dPadL} y1={95} x2={distW - dPadR} y2={95} class={styles.laneLine} />

          {/* Lane labels */}
          <text x={dPadL - 10} y={baseLaneY + 4} class={styles.laneLabel} text-anchor="end">
            {baseShort()}
            <title>{props.baselineLabel}</title>
          </text>
          <text x={dPadL - 10} y={candLaneY + 4} class={styles.laneLabel} text-anchor="end">
            {candShort()}
            <title>{props.candidateLabel}</title>
          </text>

          {/* Baseline IQR box & median bar */}
          <Show when={props.stats.baseline_wall}>
            {(sum) => (
              <g>
                <rect
                  x={distX(sum().q25)}
                  y={baseLaneY - 13}
                  width={Math.max(2, distX(sum().q75) - distX(sum().q25))}
                  height={26}
                  rx={3}
                  class={styles.iqrBoxBase}
                >
                  <title>
                    {props.baselineLabel} IQR: {formatNs(sum().q25)} – {formatNs(sum().q75)}
                  </title>
                </rect>
                <line
                  x1={distX(sum().median)}
                  y1={baseLaneY - 17}
                  x2={distX(sum().median)}
                  y2={baseLaneY + 17}
                  class={styles.medianBarBase}
                >
                  <title>
                    {props.baselineLabel} median: {formatNs(sum().median)}
                  </title>
                </line>
              </g>
            )}
          </Show>

          {/* Candidate IQR box & median bar */}
          <Show when={props.stats.candidate_wall}>
            {(sum) => (
              <g>
                <rect
                  x={distX(sum().q25)}
                  y={candLaneY - 13}
                  width={Math.max(2, distX(sum().q75) - distX(sum().q25))}
                  height={26}
                  rx={3}
                  class={styles.iqrBoxCand}
                >
                  <title>
                    {props.candidateLabel} IQR: {formatNs(sum().q25)} – {formatNs(sum().q75)}
                  </title>
                </rect>
                <line
                  x1={distX(sum().median)}
                  y1={candLaneY - 17}
                  x2={distX(sum().median)}
                  y2={candLaneY + 17}
                  class={styles.medianBarCand}
                >
                  <title>
                    {props.candidateLabel} median: {formatNs(sum().median)}
                  </title>
                </line>
              </g>
            )}
          </Show>

          {/* Individual run dots for baseline and candidate */}
          <For each={usablePairs()}>
            {(pair, idx) => {
              const jitter = ((idx() % 5) - 2) * 3.8;
              const selected = () => activePairIdx() === pair.pair_index;
              return (
                <>
                  <circle
                    cx={distX(pair.baseline.wall_ns)}
                    cy={baseLaneY + jitter}
                    r={selected() ? 4.5 : 2.6}
                    data-series="baseline"
                    class={`${styles.pointBase} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setActivePairIdx(pair.pair_index)}
                    onMouseLeave={() => setActivePairIdx(null)}
                    onClick={() => setActivePairIdx(selected() ? null : pair.pair_index)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.baselineLabel}:{" "}
                      {formatNs(pair.baseline.wall_ns)}
                    </title>
                  </circle>
                  <circle
                    cx={distX(pair.candidate.wall_ns)}
                    cy={candLaneY + jitter}
                    r={selected() ? 4.5 : 2.6}
                    data-series="candidate"
                    class={`${styles.pointCand} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setActivePairIdx(pair.pair_index)}
                    onMouseLeave={() => setActivePairIdx(null)}
                    onClick={() => setActivePairIdx(selected() ? null : pair.pair_index)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.candidateLabel}:{" "}
                      {formatNs(pair.candidate.wall_ns)}
                    </title>
                  </circle>
                </>
              );
            }}
          </For>

          {/* X-axis tick labels */}
          <For each={axis().ticksNs}>
            {(tick) => (
              <text x={distX(tick)} y={distH - 8} class={styles.axisLabel} text-anchor="middle">
                {axis().formatTick(tick)}
              </text>
            )}
          </For>
        </svg>
      </section>

      {/* Right panel: Wall time by run order */}
      <section class={styles.chartCard} aria-label="Wall time by run">
        <div class={styles.chartHeader}>
          <h3>Wall time by run</h3>
          <span class={styles.pairReadout} data-testid="bench-pair-readout">
            <Show
              when={activePair()}
              fallback={<span class={styles.muted}>Hover any point to inspect run</span>}
            >
              {(pair) => (
                <>
                  <strong>#{pair().pair_index}</strong> {formatNs(pair().baseline.wall_ns)} →{" "}
                  {formatNs(pair().candidate.wall_ns)}
                  {typeof pair().paired_wall_pct_change === "number"
                    ? ` (${formatPct(pair().paired_wall_pct_change ?? 0)})`
                    : ""}
                  {typeof pair().candidate.cycles === "number"
                    ? `, ${formatSi(pair().candidate.cycles ?? 0)} cyc`
                    : ""}
                </>
              )}
            </Show>
          </span>
        </div>

        <svg
          class={styles.chartSvg}
          viewBox={`0 0 ${runW} ${runH}`}
          role="img"
          aria-label="Baseline and candidate wall time across run order"
        >
          {/* Horizontal gridlines & Y ticks */}
          <For each={axis().ticksNs}>
            {(tick) => (
              <>
                <line
                  x1={rPadL}
                  y1={runY(tick)}
                  x2={runW - rPadR}
                  y2={runY(tick)}
                  class={styles.gridLine}
                />
                <text x={rPadL - 8} y={runY(tick) + 4} class={styles.axisLabel} text-anchor="end">
                  {axis().formatTick(tick)}
                </text>
              </>
            )}
          </For>

          {/* Subtle median reference lines */}
          <Show when={props.stats.baseline_wall}>
            {(sum) => (
              <line
                x1={rPadL}
                y1={runY(sum().median)}
                x2={runW - rPadR}
                y2={runY(sum().median)}
                class={styles.medianRefBase}
              />
            )}
          </Show>
          <Show when={props.stats.candidate_wall}>
            {(sum) => (
              <line
                x1={rPadL}
                y1={runY(sum().median)}
                x2={runW - rPadR}
                y2={runY(sum().median)}
                class={styles.medianRefCand}
              />
            )}
          </Show>

          {/* Vertical guide line on hovered run */}
          <Show when={activeIndexInPairs() >= 0}>
            <line
              x1={runX(activeIndexInPairs(), props.pairs.length)}
              y1={rPadT}
              x2={runX(activeIndexInPairs(), props.pairs.length)}
              y2={runH - rPadB}
              class={styles.hoverGuide}
            />
          </Show>

          {/* Connected run-order polylines */}
          <Show when={basePath().length > 0}>
            <path d={basePath()} class={styles.lineBase} />
          </Show>
          <Show when={candPath().length > 0}>
            <path d={candPath()} class={styles.lineCand} />
          </Show>

          {/* Run points */}
          <For each={props.pairs}>
            {(pair, idx) => {
              const cx = () => runX(idx(), props.pairs.length);
              const selected = () => activePairIdx() === pair.pair_index;
              return (
                <Show
                  when={pair.usable}
                  fallback={
                    <text
                      x={cx()}
                      y={rPadT + rPlotH / 2 + 4}
                      class={styles.invalidCross}
                      text-anchor="middle"
                      onMouseEnter={() => setActivePairIdx(pair.pair_index)}
                      onMouseLeave={() => setActivePairIdx(null)}
                    >
                      ×
                    </text>
                  }
                >
                  <circle
                    cx={cx()}
                    cy={runY(pair.baseline.wall_ns)}
                    r={selected() ? 4.5 : 2.5}
                    class={`${styles.pointBase} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setActivePairIdx(pair.pair_index)}
                    onMouseLeave={() => setActivePairIdx(null)}
                    onClick={() => setActivePairIdx(selected() ? null : pair.pair_index)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.baselineLabel}:{" "}
                      {formatNs(pair.baseline.wall_ns)}
                    </title>
                  </circle>
                  <circle
                    cx={cx()}
                    cy={runY(pair.candidate.wall_ns)}
                    r={selected() ? 4.5 : 2.5}
                    class={`${styles.pointCand} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setActivePairIdx(pair.pair_index)}
                    onMouseLeave={() => setActivePairIdx(null)}
                    onClick={() => setActivePairIdx(selected() ? null : pair.pair_index)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.candidateLabel}:{" "}
                      {formatNs(pair.candidate.wall_ns)}
                    </title>
                  </circle>
                </Show>
              );
            }}
          </For>

          {/* X-axis endpoints */}
          <text x={rPadL} y={runH - 8} class={styles.axisLabel} text-anchor="start">
            Run 1
          </text>
          <Show when={props.pairs.length > 2}>
            <text x={rPadL + rPlotW / 2} y={runH - 8} class={styles.axisLabel} text-anchor="middle">
              Run {Math.ceil(props.pairs.length / 2)}
            </text>
          </Show>
          <Show when={props.pairs.length > 1}>
            <text x={runW - rPadR} y={runH - 8} class={styles.axisLabel} text-anchor="end">
              Run {props.pairs.length}
            </text>
          </Show>
        </svg>
      </section>
    </div>
  );
}
