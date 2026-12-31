import { createMemo, For, Show } from "solid-js";

import { formatNs, formatPct, type PairObservation, type PairedComparisonStats } from "./model";

import styles from "./bench.module.css";

interface Props {
  stats: PairedComparisonStats;
  pairs: readonly PairObservation[];
  thresholdPct: number;
}

/**
 * Renders the 95% confidence interval whisker bar (with +/-threshold equivalence
 * zone) alongside an AB vs BA paired percentage scatter strip.
 */
export function PairedChart(props: Props) {
  const usablePairs = createMemo(() =>
    props.pairs.filter(
      (p): p is PairObservation & { paired_wall_pct_change: number } =>
        p.usable && typeof p.paired_wall_pct_change === "number",
    ),
  );

  const bounds = createMemo(() => {
    const vals: number[] = [0, -props.thresholdPct, props.thresholdPct];
    const ci = props.stats.paired_wall_pct_ci;
    if (ci) {
      vals.push(ci.low_pct, ci.high_pct);
    }
    if (typeof props.stats.paired_wall_pct_median === "number") {
      vals.push(props.stats.paired_wall_pct_median);
    }
    for (const pair of usablePairs()) {
      vals.push(pair.paired_wall_pct_change);
    }
    const maxAbs = Math.max(5, ...vals.map((v) => Math.abs(v))) * 1.12;
    return { min: -maxAbs, max: maxAbs };
  });

  const width = 640;
  const padL = 44;
  const padR = 20;
  const plotW = width - padL - padR;

  const toX = (pct: number) => {
    const { min, max } = bounds();
    const frac = (pct - min) / (max - min || 1);
    return padL + Math.max(0, Math.min(1, frac)) * plotW;
  };

  return (
    <div class={styles.chartCard}>
      <div class={styles.chartHeader}>
        <h3>Paired wall-time change (%)</h3>
        <div class={styles.legend}>
          <span class={styles.legendItem}>
            <span class={`${styles.dot} ${styles.dotAb}`} /> AB order
          </span>
          <span class={styles.legendItem}>
            <span class={`${styles.dot} ${styles.dotBa}`} /> BA order
          </span>
          <span class={styles.legendItem}>
            <span class={styles.bandSwatch} /> ±{props.thresholdPct.toFixed(1)}% equivalence
          </span>
        </div>
      </div>

      <svg
        class={styles.chartSvg}
        viewBox={`0 0 ${width} 148`}
        role="img"
        aria-label="Paired wall-time percentage change distribution and 95% confidence interval"
      >
        {/* Equivalence band [-threshold, +threshold] */}
        <rect
          x={toX(-props.thresholdPct)}
          y={16}
          width={Math.max(2, toX(props.thresholdPct) - toX(-props.thresholdPct))}
          height={98}
          class={styles.equivBand}
        />

        {/* Zero reference line */}
        <line x1={toX(0)} y1={14} x2={toX(0)} y2={116} class={styles.zeroLine} />

        {/* 95% CI whisker + median diamond */}
        <Show when={props.stats.paired_wall_pct_ci}>
          {(ci) => (
            <g class={styles.ciGroup}>
              <line
                x1={toX(ci().low_pct)}
                y1={36}
                x2={toX(ci().high_pct)}
                y2={36}
                class={styles.ciBar}
              />
              <line
                x1={toX(ci().low_pct)}
                y1={28}
                x2={toX(ci().low_pct)}
                y2={44}
                class={styles.ciCap}
              />
              <line
                x1={toX(ci().high_pct)}
                y1={28}
                x2={toX(ci().high_pct)}
                y2={44}
                class={styles.ciCap}
              />
            </g>
          )}
        </Show>

        <Show
          when={
            typeof props.stats.paired_wall_pct_median === "number"
              ? props.stats.paired_wall_pct_median
              : null
          }
        >
          {(med) => {
            const mx = () => toX(med());
            return (
              <polygon
                points={`${mx()},28 ${mx() + 7},36 ${mx()},44 ${mx() - 7},36`}
                class={styles.medianDiamond}
              >
                <title>Median: {formatPct(med())}</title>
              </polygon>
            );
          }}
        </Show>

        {/* Individual paired observations split vertically by AB (top) vs BA (bottom) */}
        <For each={usablePairs()}>
          {(pair, idx) => {
            const cx = () => toX(pair.paired_wall_pct_change);
            const jitter = ((idx() % 5) - 2) * 3;
            const cy = (pair.order === "AB" ? 72 : 98) + jitter;
            return (
              <circle
                cx={cx()}
                cy={cy}
                r={4.2}
                data-pair-order={pair.order}
                class={pair.order === "AB" ? styles.pointAb : styles.pointBa}
              >
                <title>
                  Pair #{pair.pair_index} ({pair.order}): {formatPct(pair.paired_wall_pct_change)} (
                  {formatNs(pair.baseline.wall_ns)} → {formatNs(pair.candidate.wall_ns)})
                </title>
              </circle>
            );
          }}
        </For>

        {/* Axis labels */}
        <text x={padL} y={136} class={styles.axisLabel} text-anchor="start">
          {formatPct(bounds().min)}
        </text>
        <text x={toX(0)} y={136} class={styles.axisLabel} text-anchor="middle">
          0%
        </text>
        <text x={width - padR} y={136} class={styles.axisLabel} text-anchor="end">
          {formatPct(bounds().max)}
        </text>
      </svg>
    </div>
  );
}
