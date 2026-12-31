import { createEffect, createMemo, createSignal, For, onCleanup, onSettled, Show } from "solid-js";

import { ApiError, getJson } from "../api";
import { Board, type Source } from "../dashboards/Board";
import type { Dashboard } from "../dashboards/model";
import comparisonBoard from "../dashboards/profile-comparison.json";
import { restoreFolded, setFoldedTransient } from "../shell/fold";
import { Button } from "../ui/Button";
import { PageHeader } from "../ui/PageFrame";
import { DisassemblyDiffPanel } from "./DisassemblyDiffPanel";
import {
  type BenchArtifact,
  type BenchReport,
  type CandidateBenchReport,
  displayIdentity,
  formatEquivalence,
  formatNs,
  formatPct,
  formatSi,
  formatSpeedup,
  isDisassemblableSymbol,
  type MetricSummary,
  parseBenchArtifact,
  reevaluateVerdict,
  type Verdict,
  verdictLabel,
} from "./model";
import { PairedChart } from "./PairedChart";

import styles from "./bench.module.css";

type ActiveTab = "overview" | "flamegraph" | "disassembly";

const THRESHOLD_PRESETS = [1, 2, 5, 10] as const;

function verdictClass(verdict: Verdict): string {
  switch (verdict) {
    case "faster":
      return styles.verdictFaster ?? "";
    case "slower":
    case "invalid":
      return styles.verdictSlower ?? "";
    case "inconclusive":
      return styles.verdictInconclusive ?? "";
    case "practically_equivalent":
      return styles.verdictEquiv ?? "";
  }
}

function heroAccentClass(verdict: Verdict): string {
  switch (verdict) {
    case "faster":
      return styles.heroFaster ?? "";
    case "slower":
    case "invalid":
      return styles.heroSlower ?? "";
    case "inconclusive":
      return styles.heroInconclusive ?? "";
    case "practically_equivalent":
      return styles.heroEquiv ?? "";
  }
}

function deltaToneClass(pct: number, lowerIsBetter: boolean): string {
  if (Math.abs(pct) < 0.5) return styles.deltaNeutral ?? "";
  const good = lowerIsBetter ? pct < 0 : pct > 0;
  return good ? (styles.deltaGood ?? "") : (styles.deltaBad ?? "");
}

function MetricRow(props: {
  label: string;
  base?: MetricSummary | undefined;
  cand?: MetricSummary | undefined;
  format: (value: number) => string;
  lowerIsBetter: boolean;
  pairedPct?: number | undefined;
}) {
  return (
    <Show when={props.base && props.cand ? { base: props.base, cand: props.cand } : null}>
      {(pair) => {
        const pct = () => {
          if (typeof props.pairedPct === "number") return props.pairedPct;
          const b = pair().base.median;
          return b > 0 ? ((pair().cand.median - b) * 100) / b : null;
        };
        return (
          <tr>
            <td class={styles.metricName}>{props.label}</td>
            <td class={styles.num}>
              <span>{props.format(pair().base.median)}</span>{" "}
              <span class={styles.iqr}>({props.format(pair().base.iqr)})</span>
            </td>
            <td class={styles.num}>
              <span>{props.format(pair().cand.median)}</span>{" "}
              <span class={styles.iqr}>({props.format(pair().cand.iqr)})</span>
            </td>
            <td class={styles.num}>
              <Show when={pct()} fallback={<span class={styles.muted}>n/a</span>}>
                {(p) => (
                  <span class={deltaToneClass(p(), props.lowerIsBetter)}>
                    {p() > 0 ? "+" : ""}
                    {p().toFixed(1)}%
                    {typeof props.pairedPct === "number" && Math.abs(p()) >= 0.5
                      ? ` (${formatSpeedup(p()).ratio})`
                      : ""}
                  </span>
                )}
              </Show>
            </td>
          </tr>
        );
      }}
    </Show>
  );
}

export function BenchPage() {
  // Give the wide benchmark layout full horizontal room on initial load without altering saved prefs.
  setFoldedTransient(true);
  onCleanup(restoreFolded);

  const [artifact, setArtifact] = createSignal<BenchArtifact | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [emptyState, setEmptyState] = createSignal(false);
  const [error, setError] = createSignal("");

  const [caseIdx, setCaseIdx] = createSignal(0);
  const [candIdx, setCandIdx] = createSignal(0);
  const [thresholdPct, setThresholdPct] = createSignal(2.0);
  const [tab, setTab] = createSignal<ActiveTab>("overview");
  const [selectedSymbol, setSelectedSymbol] = createSignal<{
    symbol: string;
    baseSymbol?: string | undefined;
  } | null>(null);
  const [boardDef, setBoardDef] = createSignal<Dashboard>(comparisonBoard as Dashboard);

  async function loadReport() {
    try {
      const body = await getJson("/api/bench");
      const parsed = parseBenchArtifact(body);
      setArtifact(parsed);
      const firstReport = parsed.kind === "sweep" ? parsed.sweep.cases[0]?.report : parsed.report;
      const initialThreshold = firstReport?.candidates[0]?.stats.threshold_pct;
      if (typeof initialThreshold === "number") {
        setThresholdPct(initialThreshold);
      }
    } catch (reason: unknown) {
      if (reason instanceof ApiError && reason.status === 404) {
        setEmptyState(true);
      } else {
        setError(String(reason));
      }
    } finally {
      setLoading(false);
    }
  }

  onSettled(() => {
    void loadReport();
  });

  const activeReport = createMemo((): BenchReport | null => {
    const a = artifact();
    if (!a) return null;
    if (a.kind === "single") return a.report;
    return a.sweep.cases[caseIdx()]?.report ?? a.sweep.cases[0]?.report ?? null;
  });

  const activeCandidate = createMemo((): CandidateBenchReport | null => {
    const rep = activeReport();
    if (!rep) return null;
    return rep.candidates[candIdx()] ?? rep.candidates[0] ?? null;
  });

  const hasProfile = createMemo(() => {
    const exp = activeCandidate()?.profile_explanation;
    return Boolean(exp?.available && exp.baseline_profile && exp.candidate_profile);
  });

  const disassemblableFunctions = createMemo(() =>
    (activeCandidate()?.profile_explanation?.top_changes ?? []).filter((row) =>
      isDisassemblableSymbol(row.function),
    ),
  );

  createEffect(activeCandidate, (cand) => {
    const rows = cand?.profile_explanation?.top_changes ?? [];
    const first = rows.find((r) => isDisassemblableSymbol(r.function)) ?? rows[0];
    if (first) {
      setSelectedSymbol({ symbol: first.function, baseSymbol: first.base_name });
    } else {
      setSelectedSymbol(null);
    }
  });

  const activeView = createMemo(() => {
    const rep = activeReport();
    const cand = activeCandidate();
    if (!rep || !cand) return null;
    const hasFail = (rep.phase_failures?.length ?? 0) > 0 || (cand.phase_failures?.length ?? 0) > 0;
    const verdict = reevaluateVerdict(cand.stats, thresholdPct(), hasFail);
    return { rep, cand, verdict };
  });

  const flamegraphSource = createMemo((): Source | null => {
    const view = activeView();
    if (!view || !hasProfile()) return null;
    const ci = caseIdx();
    const cNum = view.cand.candidate_index;
    const baseName = `${displayIdentity(view.rep.baseline)} (baseline)`;
    const candName = `${displayIdentity(view.cand.candidate)} (candidate)`;
    return {
      kind: "capture",
      name: `${baseName} -> ${candName}`,
      scope: { org: 0 },
      inputs: [
        {
          name: "baseline.usprof",
          bytes: async () => {
            const res = await fetch(`/api/bench/captures/${ci}/${cNum}/baseline`);
            if (!res.ok) throw new Error(`Could not read baseline profile (${res.status})`);
            return res.arrayBuffer();
          },
        },
        {
          name: `candidate-${cNum}.usprof`,
          bytes: async () => {
            const res = await fetch(`/api/bench/captures/${ci}/${cNum}/candidate`);
            if (!res.ok) throw new Error(`Could not read candidate profile (${res.status})`);
            return res.arrayBuffer();
          },
        },
      ],
    };
  });

  function openDisassembly(symbol: string, baseSymbol?: string) {
    setSelectedSymbol({ symbol, baseSymbol });
    setTab("disassembly");
  }

  return (
    <div class={styles.page}>
      <PageHeader
        title="Benchmark"
        badge={(() => {
          const v = activeView();
          return v
            ? `${displayIdentity(v.cand.candidate)} vs ${displayIdentity(v.rep.baseline)}`
            : undefined;
        })()}
        actions={
          <Show when={artifact()}>
            <div class={styles.thresholdBar}>
              <div class={styles.presetGroup} role="group" aria-label="Threshold presets">
                <For each={THRESHOLD_PRESETS}>
                  {(preset) => (
                    <button
                      type="button"
                      class={`${styles.presetBtn} ${Math.abs(thresholdPct() - preset) < 0.01 ? styles.presetActive : ""}`}
                      onClick={() => setThresholdPct(preset)}
                    >
                      ±{preset}%
                    </button>
                  )}
                </For>
              </div>
              <label class={styles.thresholdControl}>
                <span>Threshold ±%</span>
                <input
                  type="number"
                  min="0"
                  max="99"
                  step="0.5"
                  value={thresholdPct()}
                  aria-label="Practical equivalence threshold percent"
                  onInput={(e) => {
                    const val = Number(e.currentTarget.value);
                    if (Number.isFinite(val) && val >= 0 && val < 100) {
                      setThresholdPct(val);
                    }
                  }}
                />
              </label>
            </div>
          </Show>
        }
      />

      <Show when={loading()}>
        <p class={styles.muted}>Loading benchmark report…</p>
      </Show>

      <Show when={error()}>
        <p role="alert">{error()}</p>
      </Show>

      <Show when={emptyState()}>
        <section class={styles.card}>
          <h2>No benchmark report loaded</h2>
          <p class={styles.muted}>
            Run <code>microscope bench ./before ./after --profile --web</code> or{" "}
            <code>microscope web bench.json</code> to explore paired timings, flamegraph diffs, and
            disassembly diffs in the browser.
          </p>
        </section>
      </Show>

      <Show
        when={(() => {
          const a = artifact();
          return a?.kind === "sweep" ? a.sweep : null;
        })()}
      >
        {(sw) => (
          <section class={styles.card} aria-label="Parameter sweep matrix">
            <div class={styles.cardHeader}>
              <h2>Parameter sweep matrix ({sw().cases.length} cases)</h2>
              <span class={styles.muted}>Click a row to inspect its paired distribution</span>
            </div>
            <div class={styles.tableWrap}>
              <table class={styles.table}>
                <thead>
                  <tr>
                    <For each={sw().parameters}>{(p) => <th>{p.name}</th>}</For>
                    <th>Candidate</th>
                    <th class={styles.num}>Paired Wall Δ</th>
                    <th class={styles.num}>95% CI</th>
                    <th class={styles.num}>Baseline</th>
                    <th class={styles.num}>Candidate</th>
                    <th>Decision</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={sw().cases}>
                    {(c, idx) => {
                      const cand = c.report.candidates[0];
                      const v = () =>
                        cand
                          ? reevaluateVerdict(
                              cand.stats,
                              thresholdPct(),
                              (c.report.phase_failures?.length ?? 0) > 0 ||
                                (cand.phase_failures?.length ?? 0) > 0,
                            ).verdict
                          : c.report.overall_verdict;
                      return (
                        <tr
                          class={`${styles.clickableRow} ${idx() === caseIdx() ? styles.selectedRow : ""}`}
                          onClick={() => {
                            setCaseIdx(idx());
                            setCandIdx(0);
                          }}
                        >
                          <For each={sw().parameters}>
                            {(p) => <td class={styles.mono}>{c.parameters[p.name] ?? "—"}</td>}
                          </For>
                          <td>{cand ? displayIdentity(cand.candidate) : "—"}</td>
                          <td class={styles.num}>
                            {typeof cand?.stats.paired_wall_pct_median === "number" ? (
                              <span class={deltaToneClass(cand.stats.paired_wall_pct_median, true)}>
                                {formatPct(cand.stats.paired_wall_pct_median)} (
                                {formatSpeedup(cand.stats.paired_wall_pct_median).ratio})
                              </span>
                            ) : (
                              "n/a"
                            )}
                          </td>
                          <td class={styles.num}>
                            {cand?.stats.paired_wall_pct_ci
                              ? `[${formatPct(cand.stats.paired_wall_pct_ci.low_pct)}, ${formatPct(cand.stats.paired_wall_pct_ci.high_pct)}]`
                              : "n/a"}
                          </td>
                          <td class={styles.num}>
                            {cand?.stats.baseline_wall
                              ? formatNs(cand.stats.baseline_wall.median)
                              : "n/a"}
                          </td>
                          <td class={styles.num}>
                            {cand?.stats.candidate_wall
                              ? formatNs(cand.stats.candidate_wall.median)
                              : "n/a"}
                          </td>
                          <td>
                            <span class={`${styles.pill} ${verdictClass(v())}`}>
                              {verdictLabel(v())}
                            </span>
                          </td>
                        </tr>
                      );
                    }}
                  </For>
                </tbody>
              </table>
            </div>
          </section>
        )}
      </Show>

      <Show when={activeView()}>
        {(view) => {
          const equiv = () => formatEquivalence(view().rep.environment.workload_equivalence);
          const baseName = () => displayIdentity(view().rep.baseline);
          const candName = () => displayIdentity(view().cand.candidate);
          const medianPct = () => view().cand.stats.paired_wall_pct_median;
          const headline = () => {
            const pct = medianPct();
            if (typeof pct !== "number") return `${candName()} vs ${baseName()}`;
            return `${candName()} is ${formatSpeedup(pct).phrase} than ${baseName()}`;
          };
          const maxProfileShare = () =>
            Math.max(
              1,
              ...(view().cand.profile_explanation?.top_changes ?? []).map((r) =>
                Math.max(r.share_before_pct, r.share_after_pct),
              ),
            );

          return (
            <>
              {/* Toolbar row: View tabs + candidate selector */}
              <div class={styles.toolbarRow}>
                <div class={styles.tabBar} role="tablist" aria-label="Benchmark views">
                  <Button
                    role="tab"
                    aria-selected={tab() === "overview" ? "true" : "false"}
                    variant={tab() === "overview" ? "primary" : "ghost"}
                    onClick={() => setTab("overview")}
                  >
                    Overview
                  </Button>
                  <Button
                    role="tab"
                    aria-selected={tab() === "flamegraph" ? "true" : "false"}
                    variant={tab() === "flamegraph" ? "primary" : "ghost"}
                    disabled={!hasProfile()}
                    onClick={() => setTab("flamegraph")}
                  >
                    Flamegraph diff
                  </Button>
                  <Button
                    role="tab"
                    aria-selected={tab() === "disassembly" ? "true" : "false"}
                    variant={tab() === "disassembly" ? "primary" : "ghost"}
                    disabled={!hasProfile() || !selectedSymbol()}
                    onClick={() => setTab("disassembly")}
                  >
                    Disassembly diff
                  </Button>
                </div>

                <Show when={view().rep.candidates.length > 1}>
                  <div class={styles.candSwitcher} role="tablist" aria-label="Candidates">
                    <span class={styles.muted}>Candidate:</span>
                    <For each={view().rep.candidates}>
                      {(c, i) => (
                        <Button
                          variant={i() === candIdx() ? "primary" : "ghost"}
                          onClick={() => setCandIdx(i())}
                        >
                          {displayIdentity(c.candidate)}
                        </Button>
                      )}
                    </For>
                  </div>
                </Show>
              </div>

              <Show when={tab() === "overview"}>
                {/* Unified Hero Summary Banner */}
                <section
                  class={`${styles.hero} ${heroAccentClass(view().verdict.verdict)}`}
                  aria-label="Benchmark summary"
                >
                  <div class={styles.heroTop}>
                    <div class={styles.heroMain}>
                      <div class={styles.heroHeadlineRow}>
                        <span
                          data-testid="bench-verdict"
                          class={`${styles.pill} ${verdictClass(view().verdict.verdict)}`}
                        >
                          {verdictLabel(view().verdict.verdict)}
                        </span>
                        <h2 class={styles.heroTitle}>{headline()}</h2>
                      </div>
                      <p class={styles.heroReason}>{view().verdict.reason}</p>
                    </div>

                    <div class={styles.heroStat}>
                      <strong class={styles.heroDelta} data-testid="bench-median-delta">
                        {typeof medianPct() === "number" ? formatPct(medianPct() ?? 0) : "n/a"}
                      </strong>
                      <span class={styles.heroCi}>
                        {(() => {
                          const ci = view().cand.stats.paired_wall_pct_ci;
                          return ci
                            ? `95% CI [${formatPct(ci.low_pct)}, ${formatPct(ci.high_pct)}]`
                            : "95% CI needs >= 6 pairs";
                        })()}
                      </span>
                    </div>
                  </div>

                  <dl class={styles.heroSpecs}>
                    <div class={styles.heroSpec}>
                      <dt>Median wall time</dt>
                      <dd>
                        {view().cand.stats.baseline_wall
                          ? formatNs(view().cand.stats.baseline_wall?.median ?? 0)
                          : "n/a"}{" "}
                        →{" "}
                        {view().cand.stats.candidate_wall
                          ? formatNs(view().cand.stats.candidate_wall?.median ?? 0)
                          : "n/a"}
                      </dd>
                    </div>
                    <div class={styles.heroSpec}>
                      <dt>Measured runs</dt>
                      <dd>
                        {view().cand.stats.usable_pairs}/{view().cand.stats.total_pairs} pairs
                      </dd>
                    </div>
                    <div class={styles.heroSpec}>
                      <dt>Verification</dt>
                      <dd
                        class={
                          equiv().tone === "ok"
                            ? styles.deltaGood
                            : equiv().tone === "err"
                              ? styles.deltaBad
                              : styles.muted
                        }
                      >
                        {equiv().label}
                      </dd>
                    </div>
                    <div class={styles.heroSpec}>
                      <dt>Host</dt>
                      <dd
                        title={`${view().rep.environment.cpu_model} (${view().rep.environment.os})`}
                      >
                        {view().rep.environment.cpu_model} ({view().rep.environment.os})
                      </dd>
                    </div>
                  </dl>
                </section>

                {/* Synchronized 2-column wall-time charts */}
                <PairedChart
                  stats={view().cand.stats}
                  pairs={view().cand.pairs}
                  baselineLabel={baseName()}
                  candidateLabel={candName()}
                />

                {/* 2-column Bento row: Metrics (left) + Top Changed Functions (right) */}
                <div class={styles.bentoGrid}>
                  <section class={styles.card}>
                    <div class={styles.cardHeader}>
                      <h2>Metrics</h2>
                      <span class={styles.muted}>
                        median (
                        <abbr
                          class={styles.abbr}
                          title="Interquartile range: spread across the middle 50% of runs (Q75 − Q25)"
                        >
                          IQR
                        </abbr>
                        )
                      </span>
                    </div>
                    <div class={styles.tableWrap}>
                      <table class={styles.table}>
                        <thead>
                          <tr>
                            <th>Metric</th>
                            <th class={styles.num}>{baseName()}</th>
                            <th class={styles.num}>{candName()}</th>
                            <th class={styles.num}>Δ</th>
                          </tr>
                        </thead>
                        <tbody>
                          <MetricRow
                            label="Wall time"
                            base={view().cand.stats.baseline_wall}
                            cand={view().cand.stats.candidate_wall}
                            format={formatNs}
                            lowerIsBetter
                            pairedPct={view().cand.stats.paired_wall_pct_median}
                          />
                          <MetricRow
                            label="CPU time"
                            base={view().cand.stats.baseline_cpu}
                            cand={view().cand.stats.candidate_cpu}
                            format={formatNs}
                            lowerIsBetter
                          />
                          <MetricRow
                            label="Cycles"
                            base={view().cand.stats.baseline_cycles}
                            cand={view().cand.stats.candidate_cycles}
                            format={formatSi}
                            lowerIsBetter
                          />
                          <MetricRow
                            label="Instructions"
                            base={view().cand.stats.baseline_instructions}
                            cand={view().cand.stats.candidate_instructions}
                            format={formatSi}
                            lowerIsBetter
                          />
                          <Show
                            when={(() => {
                              const bi = view().cand.stats.baseline_ipc_median;
                              const ci = view().cand.stats.candidate_ipc_median;
                              return typeof bi === "number" && typeof ci === "number"
                                ? { bi, ci }
                                : null;
                            })()}
                          >
                            {(ipc) => {
                              const pct =
                                ipc().bi > 0 ? ((ipc().ci - ipc().bi) * 100) / ipc().bi : 0;
                              return (
                                <tr>
                                  <td class={styles.metricName}>IPC</td>
                                  <td class={styles.num}>{ipc().bi.toFixed(2)}</td>
                                  <td class={styles.num}>{ipc().ci.toFixed(2)}</td>
                                  <td class={styles.num}>
                                    <span class={deltaToneClass(pct, false)}>
                                      {pct > 0 ? "+" : ""}
                                      {pct.toFixed(1)}%
                                    </span>
                                  </td>
                                </tr>
                              );
                            }}
                          </Show>
                        </tbody>
                      </table>
                    </div>
                  </section>

                  <Show
                    when={view().cand.profile_explanation}
                    fallback={
                      <section class={styles.card}>
                        <div class={styles.cardHeader}>
                          <h2>Follow-up profile</h2>
                        </div>
                        <p class={styles.muted}>
                          No follow-up CPU profile was recorded for this run. Re-run with{" "}
                          <code>--profile</code> to link paired timings directly to function deltas,
                          flamegraph diffs, and side-by-side disassembly.
                        </p>
                      </section>
                    }
                  >
                    {(exp) => (
                      <section class={styles.card} aria-label="Follow-up profile explanation">
                        <div class={styles.cardHeader}>
                          <h2>Top changed functions</h2>
                          <Show when={hasProfile()}>
                            <Button variant="ghost" onClick={() => setTab("flamegraph")}>
                              Flamegraph diff →
                            </Button>
                          </Show>
                        </div>
                        <Show
                          when={exp().available && exp().top_changes.length > 0}
                          fallback={<p class={styles.muted}>{exp().note}</p>}
                        >
                          <div class={styles.tableWrap}>
                            <table class={styles.table}>
                              <thead>
                                <tr>
                                  <th>Function</th>
                                  <th class={styles.num}>Before</th>
                                  <th class={styles.num}>After</th>
                                  <th class={styles.num}>Delta</th>
                                  <th class={styles.num}>Share</th>
                                  <th class={styles.num}>Inspect</th>
                                </tr>
                              </thead>
                              <tbody>
                                <For each={exp().top_changes}>
                                  {(row) => {
                                    const canDisasm = isDisassemblableSymbol(row.function);
                                    const sharePct = Math.max(
                                      row.share_before_pct,
                                      row.share_after_pct,
                                    );
                                    const barWidth = `${Math.round((sharePct / maxProfileShare()) * 100)}%`;
                                    return (
                                      <tr>
                                        <td class={styles.mono}>{row.function}</td>
                                        <td class={styles.num}>{formatNs(row.before_own_ns)}</td>
                                        <td class={styles.num}>{formatNs(row.after_own_ns)}</td>
                                        <td class={styles.num}>
                                          <span
                                            class={
                                              row.delta_own_ns < 0
                                                ? styles.deltaGood
                                                : row.delta_own_ns > 0
                                                  ? styles.deltaBad
                                                  : styles.deltaNeutral
                                            }
                                          >
                                            {row.delta_own_ns >= 0 ? "+" : "-"}
                                            {formatNs(Math.abs(row.delta_own_ns))}
                                          </span>
                                        </td>
                                        <td
                                          class={styles.num}
                                          aria-label={`${row.share_before_pct.toFixed(0)}% to ${row.share_after_pct.toFixed(0)}%`}
                                        >
                                          <div class={styles.shareCell}>
                                            <div class={styles.shareTrack}>
                                              <div
                                                class={
                                                  row.delta_own_ns <= 0
                                                    ? styles.shareFillGood
                                                    : styles.shareFillBad
                                                }
                                                style={{ width: barWidth }}
                                              />
                                            </div>
                                            <span>
                                              {row.share_before_pct.toFixed(0)}%→
                                              {row.share_after_pct.toFixed(0)}%
                                            </span>
                                          </div>
                                        </td>
                                        <td
                                          class={styles.num}
                                          aria-label={
                                            canDisasm
                                              ? "Inspect disassembly"
                                              : "Disassembly unavailable"
                                          }
                                        >
                                          <Show
                                            when={canDisasm}
                                            fallback={<span class={styles.muted}>—</span>}
                                          >
                                            <Button
                                              variant="ghost"
                                              onClick={() =>
                                                openDisassembly(row.function, row.base_name)
                                              }
                                            >
                                              Disassembly
                                            </Button>
                                          </Show>
                                        </td>
                                      </tr>
                                    );
                                  }}
                                </For>
                              </tbody>
                            </table>
                          </div>
                        </Show>
                      </section>
                    )}
                  </Show>
                </div>
              </Show>

              <Show when={tab() === "flamegraph" && flamegraphSource()}>
                {(src) => (
                  <section class={styles.card} aria-label="Flamegraph diff">
                    <Board
                      source={src()}
                      dashboard={boardDef()}
                      change={setBoardDef}
                      every={null}
                      zoom={() => {}}
                      zoomOut={() => {}}
                    />
                  </section>
                )}
              </Show>

              <Show when={tab() === "disassembly" && selectedSymbol()}>
                {(sel) => (
                  <div class={styles.disasmWorkspace}>
                    <Show when={disassemblableFunctions().length > 0}>
                      <aside class={styles.fnRail} aria-label="Changed functions">
                        <div class={styles.fnRailHeader}>Functions</div>
                        <For each={disassemblableFunctions()}>
                          {(fnRow) => (
                            <button
                              type="button"
                              class={`${styles.fnRailItem} ${sel().symbol === fnRow.function ? styles.fnRailActive : ""}`}
                              onClick={() =>
                                setSelectedSymbol({
                                  symbol: fnRow.function,
                                  baseSymbol: fnRow.base_name,
                                })
                              }
                            >
                              <span class={styles.mono}>{fnRow.function}</span>
                              <span
                                class={fnRow.delta_own_ns <= 0 ? styles.deltaGood : styles.deltaBad}
                              >
                                {fnRow.delta_own_ns >= 0 ? "+" : "-"}
                                {formatNs(Math.abs(fnRow.delta_own_ns))}
                              </span>
                            </button>
                          )}
                        </For>
                      </aside>
                    </Show>
                    <DisassemblyDiffPanel
                      caseIndex={caseIdx()}
                      candidateIndex={view().cand.candidate_index}
                      symbol={sel().symbol}
                      baseSymbol={sel().baseSymbol}
                    />
                  </div>
                )}
              </Show>
            </>
          );
        }}
      </Show>
    </div>
  );
}
