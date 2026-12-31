import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { ApiError, fetchApi, getJson } from "../api";
import { Board, type Source } from "../dashboards/Board";
import type { Dashboard } from "../dashboards/model";
import comparisonBoard from "../dashboards/profile-comparison.json";
import { restoreFolded, setFoldedTransient } from "../shell/fold";
import { Button } from "../ui/Button";
import { Page } from "../ui/PageFrame";
import { Segmented } from "../ui/Segmented";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { Tabs } from "../ui/Tabs";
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
  formatSignedNs,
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

const THRESHOLD_PRESETS = [
  { value: "1", label: "±1%" },
  { value: "2", label: "±2%" },
  { value: "5", label: "±5%" },
  { value: "10", label: "±10%" },
] as const;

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
        const pct = (): number | null => {
          if (typeof props.pairedPct === "number" && Number.isFinite(props.pairedPct)) {
            return props.pairedPct;
          }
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
              {(() => {
                const p = pct();
                if (p === null) return <span class={styles.muted}>n/a</span>;
                return (
                  <span class={deltaToneClass(p, props.lowerIsBetter)}>
                    {formatPct(p, 1)}
                    {typeof props.pairedPct === "number" && Math.abs(p) >= 0.5
                      ? ` (${formatSpeedup(p).ratio})`
                      : ""}
                  </span>
                );
              })()}
            </td>
          </tr>
        );
      }}
    </Show>
  );
}

export function BenchPage() {
  const [artifact, setArtifact] = createSignal<BenchArtifact | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [emptyState, setEmptyState] = createSignal(false);
  const [error, setError] = createSignal<unknown>(null);

  const [caseIdx, setCaseIdx] = createSignal(0);
  const [candIdx, setCandIdx] = createSignal(0);
  const [thresholdPct, setThresholdPct] = createSignal(2.0);
  const [tab, setTab] = createSignal<ActiveTab>("overview");
  const [selectedSymbol, setSelectedSymbol] = createSignal<{
    symbol: string;
    baseSymbol?: string | undefined;
  } | null>(null);
  const [boardDef, setBoardDef] = createSignal<Dashboard>(comparisonBoard as Dashboard);

  let loadAbort: AbortController | undefined;

  async function loadReport() {
    loadAbort?.abort();
    const controller = new AbortController();
    loadAbort = controller;
    setLoading(true);
    setError(null);
    setEmptyState(false);
    try {
      const body = await getJson("/api/bench", { signal: controller.signal });
      const parsed = parseBenchArtifact(body);
      setArtifact(parsed);
      const firstReport = parsed.kind === "sweep" ? parsed.sweep.cases[0]?.report : parsed.report;
      const initialThreshold = firstReport?.candidates[0]?.stats.threshold_pct;
      if (typeof initialThreshold === "number") {
        setThresholdPct(initialThreshold);
      }
    } catch (reason: unknown) {
      if (reason instanceof DOMException && reason.name === "AbortError") {
        return;
      }
      if (reason instanceof ApiError && reason.status === 404) {
        setEmptyState(true);
      } else {
        setError(reason);
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false);
      }
    }
  }

  onSettled(() => {
    setFoldedTransient(true);
    void loadReport();
    return () => {
      loadAbort?.abort();
      restoreFolded();
    };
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
    const first = rows.find((r) => isDisassemblableSymbol(r.function));
    if (first) {
      setSelectedSymbol({ symbol: first.function, baseSymbol: first.base_name });
    } else {
      setSelectedSymbol(null);
    }
    const exp = cand?.profile_explanation;
    const profileReady = Boolean(exp?.available && exp.baseline_profile && exp.candidate_profile);
    setTab((current) =>
      !profileReady || (current === "disassembly" && !first) ? "overview" : current,
    );
  });

  const activeView = createMemo(() => {
    const rep = activeReport();
    const cand = activeCandidate();
    if (!rep || !cand) return null;
    const hasFail = (rep.phase_failures?.length ?? 0) > 0 || (cand.phase_failures?.length ?? 0) > 0;
    const verdict = reevaluateVerdict(cand.stats, thresholdPct(), hasFail);
    return { rep, cand, verdict };
  });

  // Intentionally decoupled from thresholdPct so threshold edits never remount/refetch WASM captures.
  const flamegraphSource = createMemo((): Source | null => {
    const rep = activeReport();
    const cand = activeCandidate();
    if (!rep || !cand || !hasProfile()) return null;
    const ci = caseIdx();
    const cNum = cand.candidate_index;
    const baseName = `${displayIdentity(rep.baseline)} (baseline)`;
    const candName = `${displayIdentity(cand.candidate)} (candidate)`;
    return {
      kind: "capture",
      name: `${baseName} -> ${candName}`,
      scope: { org: 0 },
      inputs: [
        {
          name: "baseline.usprof",
          bytes: async () => {
            const res = await fetchApi(`/api/bench/captures/${ci}/${cNum}/baseline`);
            return res.arrayBuffer();
          },
        },
        {
          name: `candidate-${cNum}.usprof`,
          bytes: async () => {
            const res = await fetchApi(`/api/bench/captures/${ci}/${cNum}/candidate`);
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

  const presetValue = () => {
    const match = THRESHOLD_PRESETS.find((p) => Math.abs(thresholdPct() - Number(p.value)) < 0.01);
    return match?.value ?? "";
  };

  return (
    <Page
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
            <Segmented
              label="Threshold presets"
              value={presetValue()}
              options={THRESHOLD_PRESETS}
              onChange={(val) => setThresholdPct(Number(val))}
            />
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
    >
      <div class={styles.stack}>
        <Show when={loading()}>
          <LoadingState label="Loading benchmark report…" />
        </Show>

        <Show when={error()}>
          {(err) => (
            <ErrorState
              title="Could not load benchmark report"
              error={err()}
              onRetry={() => void loadReport()}
            />
          )}
        </Show>

        <Show when={emptyState()}>
          <EmptyState title="No benchmark report loaded">
            Run <code>microscope bench ./before ./after --profile --web</code> or{" "}
            <code>microscope web bench.json</code> to explore paired timings, flamegraph diffs, and
            disassembly diffs in the browser.
          </EmptyState>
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
                <span class={styles.muted}>Select a row to inspect its wall-time distribution</span>
              </div>
              <div
                class={styles.tableWrap}
                // Scrollable table wrapper takes focus so keyboard users can scroll wide tables.
                // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
                tabindex="0"
              >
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
                        const cand = () => c.report.candidates[candIdx()] ?? c.report.candidates[0];
                        const v = () => {
                          const current = cand();
                          return current
                            ? reevaluateVerdict(
                                current.stats,
                                thresholdPct(),
                                (c.report.phase_failures?.length ?? 0) > 0 ||
                                  (current.phase_failures?.length ?? 0) > 0,
                              ).verdict
                            : c.report.overall_verdict;
                        };
                        const selectCase = () => setCaseIdx(idx());
                        return (
                          <tr
                            tabindex="0"
                            aria-current={idx() === caseIdx() ? "true" : undefined}
                            class={`${styles.clickableRow} ${idx() === caseIdx() ? styles.selectedRow : ""}`}
                            onClick={selectCase}
                            onKeyDown={(e) => {
                              if (e.key === "Enter" || e.key === " ") {
                                e.preventDefault();
                                selectCase();
                              }
                            }}
                          >
                            <For each={sw().parameters}>
                              {(p) => <td class={styles.mono}>{c.parameters[p.name] ?? "—"}</td>}
                            </For>
                            <td>
                              {(() => {
                                const current = cand();
                                return current ? displayIdentity(current.candidate) : "—";
                              })()}
                            </td>
                            <td class={styles.num}>
                              {(() => {
                                const pct = cand()?.stats.paired_wall_pct_median;
                                return typeof pct === "number" ? (
                                  <span class={deltaToneClass(pct, true)}>
                                    {formatPct(pct)} ({formatSpeedup(pct).ratio})
                                  </span>
                                ) : (
                                  "n/a"
                                );
                              })()}
                            </td>
                            <td class={styles.num}>
                              {(() => {
                                const ci = cand()?.stats.paired_wall_pct_ci;
                                return ci
                                  ? `[${formatPct(ci.low_pct)}, ${formatPct(ci.high_pct)}]`
                                  : "n/a";
                              })()}
                            </td>
                            <td class={styles.num}>
                              {(() => {
                                const bw = cand()?.stats.baseline_wall;
                                return bw ? formatNs(bw.median) : "n/a";
                              })()}
                            </td>
                            <td class={styles.num}>
                              {(() => {
                                const cw = cand()?.stats.candidate_wall;
                                return cw ? formatNs(cw.median) : "n/a";
                              })()}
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

            const viewTabs = createMemo(() => [
              { id: "overview", label: "Overview" },
              { id: "flamegraph", label: "Flamegraph diff", disabled: !hasProfile() },
              {
                id: "disassembly",
                label: "Disassembly diff",
                disabled: !hasProfile() || !selectedSymbol(),
              },
            ]);

            return (
              <>
                <Show when={view().rep.candidates.length > 1}>
                  <div class={styles.candRow}>
                    <span class={styles.muted}>Candidate:</span>
                    <Segmented
                      label="Candidates"
                      value={String(candIdx())}
                      options={view().rep.candidates.map((c, i) => ({
                        value: String(i),
                        label: displayIdentity(c.candidate),
                      }))}
                      onChange={(val) => setCandIdx(Number(val))}
                    />
                  </div>
                </Show>

                <Tabs
                  label="Benchmark views"
                  tabs={viewTabs()}
                  selected={tab()}
                  onSelect={(next) => setTab(next as ActiveTab)}
                >
                  <div class={styles.tabContent}>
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
                              {typeof medianPct() === "number"
                                ? formatPct(medianPct() ?? 0)
                                : "n/a"}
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
                          <div
                            class={styles.tableWrap}
                            // Scrollable table wrapper takes focus so keyboard users can scroll wide tables.
                            // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
                            tabindex="0"
                          >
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
                                    const pct = () =>
                                      ipc().bi > 0
                                        ? ((ipc().ci - ipc().bi) * 100) / ipc().bi
                                        : null;
                                    return (
                                      <tr>
                                        <td class={styles.metricName}>IPC</td>
                                        <td class={styles.num}>{ipc().bi.toFixed(2)}</td>
                                        <td class={styles.num}>{ipc().ci.toFixed(2)}</td>
                                        <td class={styles.num}>
                                          {(() => {
                                            const p = pct();
                                            if (p === null) {
                                              return <span class={styles.muted}>n/a</span>;
                                            }
                                            return (
                                              <span class={deltaToneClass(p, false)}>
                                                {formatPct(p, 1)}
                                              </span>
                                            );
                                          })()}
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
                                <code>--profile</code> to link paired timings directly to function
                                deltas, flamegraph diffs, and side-by-side disassembly.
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
                                <div
                                  class={styles.tableWrap}
                                  // Scrollable table wrapper takes focus so keyboard users can scroll wide tables.
                                  // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
                                  tabindex="0"
                                >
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
                                          const barWidth = () =>
                                            `${Math.round((sharePct / maxProfileShare()) * 100)}%`;
                                          return (
                                            <tr>
                                              <td class={styles.mono}>{row.function}</td>
                                              <td class={styles.num}>
                                                {formatNs(row.before_own_ns)}
                                              </td>
                                              <td class={styles.num}>
                                                {formatNs(row.after_own_ns)}
                                              </td>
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
                                                  {formatSignedNs(row.delta_own_ns)}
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
                                                      style={{ width: barWidth() }}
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

                    <Show when={tab() === "flamegraph" ? flamegraphSource() : null} keyed>
                      {(src) => (
                        <section class={styles.card} aria-label="Flamegraph diff">
                          <Board
                            source={src}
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
                                    aria-current={
                                      sel().symbol === fnRow.function ? "true" : undefined
                                    }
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
                                      class={
                                        fnRow.delta_own_ns <= 0 ? styles.deltaGood : styles.deltaBad
                                      }
                                    >
                                      {formatSignedNs(fnRow.delta_own_ns)}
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
                  </div>
                </Tabs>
              </>
            );
          }}
        </Show>
      </div>
    </Page>
  );
}
