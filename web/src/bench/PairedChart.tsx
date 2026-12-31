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

export interface TimeAxis {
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

function perWork(value: number, workCount: number): number {
  return value / Math.max(1, Number.isFinite(workCount) ? workCount : 1);
}

function chooseTimeUnit(maxNs: number): { scale: number; unit: string } {
  if (maxNs >= 1_000_000_000) return { scale: 1e9, unit: "s" };
  if (maxNs >= 1_000_000) return { scale: 1e6, unit: "ms" };
  if (maxNs >= 1_000) return { scale: 1e3, unit: "us" };
  return { scale: 1, unit: "ns" };
}

/** Computes a clean 1-2-2.5-5 stepped axis in a single consistent time unit with distinct labels. */
export function buildTimeAxis(minNs: number, maxNs: number): TimeAxis {
  const cleanMax = Number.isFinite(maxNs) && maxNs > 0 ? maxNs : 1;
  const cleanMin = Number.isFinite(minNs) && minNs >= 0 ? Math.min(minNs, cleanMax) : 0;
  const { scale, unit } = chooseTimeUnit(cleanMax);
  const minU = cleanMin / scale;
  const maxU = cleanMax / scale;

  const tight = maxU - minU < maxU * 0.02;
  const anchor = tight || minU <= maxU * 0.6 ? 0 : Math.max(0, minU - (maxU - minU) * 0.12);
  const rawSpan = Math.max(maxU * 0.05, maxU - anchor, 1e-6);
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
  const decimals =
    step >= 1
      ? 0
      : Math.min(4, Math.max(1, Math.ceil(-Math.log10(step)) + (niceNorm === 2.5 ? 1 : 0)));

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
 * Hovering, focusing, or clicking any run highlights the matched pair across both charts.
 */
export function PairedChart(props: Props) {
  const [hoveredPairIdx, setHoveredPairIdx] = createSignal<number | null>(null);
  const [pinnedPairIdx, setPinnedPairIdx] = createSignal<number | null>(null);

  const activePairIdx = () => hoveredPairIdx() ?? pinnedPairIdx();
  const togglePin = (pairIndex: number) =>
    setPinnedPairIdx((prev) => (prev === pairIndex ? null : pairIndex));
  const onPointKeyDown = (pairIndex: number, event: KeyboardEvent) => {
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      togglePin(pairIndex);
    } else if (event.key === "Escape") {
      setPinnedPairIdx(null);
      setHoveredPairIdx(null);
    }
  };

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
    let minVal = Number.POSITIVE_INFINITY;
    let maxVal = Number.NEGATIVE_INFINITY;
    const include = (v: number) => {
      if (!Number.isFinite(v) || v < 0) return;
      if (v < minVal) minVal = v;
      if (v > maxVal) maxVal = v;
    };
    for (const pair of usablePairs()) {
      include(perWork(pair.baseline.wall_ns, pair.work_count));
      include(perWork(pair.candidate.wall_ns, pair.work_count));
    }
    const addSummary = (s?: MetricSummary) => {
      if (!s) return;
      include(s.min);
      include(s.max);
      include(s.q25);
      include(s.q75);
      include(s.median);
    };
    addSummary(props.stats.baseline_wall);
    addSummary(props.stats.candidate_wall);
    if (!Number.isFinite(minVal) || !Number.isFinite(maxVal)) {
      return buildTimeAxis(0, 1_000_000);
    }
    return buildTimeAxis(minVal, maxVal);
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
    let drawing = false;
    for (let i = 0; i < n; i++) {
      const p = all[i];
      if (!p || !p.usable) {
        drawing = false;
        continue;
      }
      const x = runX(i, n).toFixed(1);
      const y = runY(perWork(pick(p), p.work_count)).toFixed(1);
      segments.push(`${drawing ? "L" : "M"}${x},${y}`);
      drawing = true;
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
          role="group"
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
              const jitter = () => ((idx() % 5) - 2) * 3.8;
              const selected = () => activePairIdx() === pair.pair_index;
              const baseNs = perWork(pair.baseline.wall_ns, pair.work_count);
              const candNs = perWork(pair.candidate.wall_ns, pair.work_count);
              return (
                <>
                  <circle
                    cx={distX(baseNs)}
                    cy={baseLaneY + jitter()}
                    r={selected() ? 4.5 : 2.6}
                    tabindex="0"
                    role="button"
                    aria-label={`Run ${pair.pair_index} ${props.baselineLabel}: ${formatNs(baseNs)}`}
                    data-series="baseline"
                    class={`${styles.pointBase} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setHoveredPairIdx(pair.pair_index)}
                    onMouseLeave={() => setHoveredPairIdx(null)}
                    onFocus={() => setHoveredPairIdx(pair.pair_index)}
                    onBlur={() => setHoveredPairIdx(null)}
                    onClick={() => togglePin(pair.pair_index)}
                    onKeyDown={(e) => onPointKeyDown(pair.pair_index, e)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.baselineLabel}: {formatNs(baseNs)}
                    </title>
                  </circle>
                  <circle
                    cx={distX(candNs)}
                    cy={candLaneY + jitter()}
                    r={selected() ? 4.5 : 2.6}
                    tabindex="0"
                    role="button"
                    aria-label={`Run ${pair.pair_index} ${props.candidateLabel}: ${formatNs(candNs)}`}
                    data-series="candidate"
                    class={`${styles.pointCand} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setHoveredPairIdx(pair.pair_index)}
                    onMouseLeave={() => setHoveredPairIdx(null)}
                    onFocus={() => setHoveredPairIdx(pair.pair_index)}
                    onBlur={() => setHoveredPairIdx(null)}
                    onClick={() => togglePin(pair.pair_index)}
                    onKeyDown={(e) => onPointKeyDown(pair.pair_index, e)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.candidateLabel}: {formatNs(candNs)}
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
          <span class={styles.pairReadout} data-testid="bench-pair-readout" aria-live="polite">
            <Show
              when={activePair()}
              fallback={<span class={styles.muted}>Hover or click any point to inspect run</span>}
            >
              {(pair) => {
                const baseNs = () => perWork(pair().baseline.wall_ns, pair().work_count);
                const candNs = () => perWork(pair().candidate.wall_ns, pair().work_count);
                return (
                  <Show
                    when={pair().usable}
                    fallback={
                      <>
                        <strong>#{pair().pair_index}</strong>{" "}
                        <span class={styles.deltaBad}>invalid</span>
                        {pair().exclusion_reason ? ` (${pair().exclusion_reason})` : ""}
                      </>
                    }
                  >
                    <strong>#{pair().pair_index}</strong> {formatNs(baseNs())} →{" "}
                    {formatNs(candNs())}
                    {typeof pair().paired_wall_pct_change === "number"
                      ? ` (${formatPct(pair().paired_wall_pct_change ?? 0)})`
                      : ""}
                    {typeof pair().candidate.cycles === "number"
                      ? `, ${formatSi(perWork(pair().candidate.cycles ?? 0, pair().work_count))} cyc`
                      : ""}
                  </Show>
                );
              }}
            </Show>
          </span>
        </div>

        <svg
          class={styles.chartSvg}
          viewBox={`0 0 ${runW} ${runH}`}
          role="group"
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

          {/* Vertical guide line on hovered/pinned run */}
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
              const baseNs = perWork(pair.baseline.wall_ns, pair.work_count);
              const candNs = perWork(pair.candidate.wall_ns, pair.work_count);
              return (
                <Show
                  when={pair.usable}
                  fallback={
                    <text
                      x={cx()}
                      y={rPadT + rPlotH / 2 + 4}
                      tabindex="0"
                      role="button"
                      aria-label={`Run ${pair.pair_index} invalid${pair.exclusion_reason ? `: ${pair.exclusion_reason}` : ""}`}
                      class={styles.invalidCross}
                      text-anchor="middle"
                      onMouseEnter={() => setHoveredPairIdx(pair.pair_index)}
                      onMouseLeave={() => setHoveredPairIdx(null)}
                      onFocus={() => setHoveredPairIdx(pair.pair_index)}
                      onBlur={() => setHoveredPairIdx(null)}
                      onClick={() => togglePin(pair.pair_index)}
                      onKeyDown={(e) => onPointKeyDown(pair.pair_index, e)}
                    >
                      ×
                      <title>
                        Run #{pair.pair_index} invalid
                        {pair.exclusion_reason ? `: ${pair.exclusion_reason}` : ""}
                      </title>
                    </text>
                  }
                >
                  <circle
                    cx={cx()}
                    cy={runY(baseNs)}
                    r={selected() ? 4.5 : 2.5}
                    tabindex="0"
                    role="button"
                    aria-label={`Run ${pair.pair_index} ${props.baselineLabel}: ${formatNs(baseNs)}`}
                    class={`${styles.pointBase} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setHoveredPairIdx(pair.pair_index)}
                    onMouseLeave={() => setHoveredPairIdx(null)}
                    onFocus={() => setHoveredPairIdx(pair.pair_index)}
                    onBlur={() => setHoveredPairIdx(null)}
                    onClick={() => togglePin(pair.pair_index)}
                    onKeyDown={(e) => onPointKeyDown(pair.pair_index, e)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.baselineLabel}: {formatNs(baseNs)}
                    </title>
                  </circle>
                  <circle
                    cx={cx()}
                    cy={runY(candNs)}
                    r={selected() ? 4.5 : 2.5}
                    tabindex="0"
                    role="button"
                    aria-label={`Run ${pair.pair_index} ${props.candidateLabel}: ${formatNs(candNs)}`}
                    class={`${styles.pointCand} ${selected() ? styles.pointSelected : ""}`}
                    onMouseEnter={() => setHoveredPairIdx(pair.pair_index)}
                    onMouseLeave={() => setHoveredPairIdx(null)}
                    onFocus={() => setHoveredPairIdx(pair.pair_index)}
                    onBlur={() => setHoveredPairIdx(null)}
                    onClick={() => togglePin(pair.pair_index)}
                    onKeyDown={(e) => onPointKeyDown(pair.pair_index, e)}
                  >
                    <title>
                      Run #{pair.pair_index} {props.candidateLabel}: {formatNs(candNs)}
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
