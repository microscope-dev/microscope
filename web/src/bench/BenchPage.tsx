import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { ApiError, getJson } from "../api";
import { Board, type Source } from "../dashboards/Board";
import type { Dashboard } from "../dashboards/model";
import comparisonBoard from "../dashboards/profile-comparison.json";
import { Button } from "../ui/Button";
import { PageHeader } from "../ui/PageFrame";
import { DisassemblyDiffPanel } from "./DisassemblyDiffPanel";
import {
  type BenchArtifact,
  type BenchReport,
  type CandidateBenchReport,
  displayIdentity,
  formatNs,
  formatPct,
  type MetricSummary,
  parseBenchArtifact,
  reevaluateVerdict,
  type Verdict,
  verdictLabel,
} from "./model";
import { PairedChart } from "./PairedChart";

import styles from "./bench.module.css";

type ActiveTab = "overview" | "flamegraph" | "disassembly";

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

function MetricRow(props: {
  label: string;
  base?: MetricSummary | undefined;
  cand?: MetricSummary | undefined;
  format: (value: number) => string;
}) {
  return (
    <Show when={props.base && props.cand ? { base: props.base, cand: props.cand } : null}>
      {(pair) => (
        <tr>
          <td>{props.label}</td>
          <td class={styles.num}>
            {props.format(pair().base.median)} ({props.format(pair().base.iqr)})
          </td>
          <td class={styles.num}>
            {props.format(pair().cand.median)} ({props.format(pair().cand.iqr)})
          </td>
        </tr>
      )}
    </Show>
  );
}

const formatCount = (value: number) => Math.round(value).toLocaleString();

export function BenchPage() {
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

  createEffect(activeCandidate, (cand) => {
    const top = cand?.profile_explanation?.top_changes[0];
    if (top) {
      setSelectedSymbol({ symbol: top.function, baseSymbol: top.base_name });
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
          const v = activeView()?.verdict.verdict;
          return v ? verdictLabel(v) : undefined;
        })()}
        actions={
          <Show when={artifact()}>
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
                            {(p) => <td>{c.parameters[p.name] ?? "—"}</td>}
                          </For>
                          <td>{cand ? displayIdentity(cand.candidate) : "—"}</td>
                          <td class={styles.num}>
                            {typeof cand?.stats.paired_wall_pct_median === "number"
                              ? formatPct(cand.stats.paired_wall_pct_median)
                              : "n/a"}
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
        {(view) => (
          <>
            <Show when={view().rep.candidates.length > 1}>
              <div class={styles.tabBar} role="tablist" aria-label="Candidates">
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

            <Show when={tab() === "overview"}>
              <section class={styles.kpiGrid} aria-label="Benchmark summary">
                <div class={styles.kpi}>
                  <span class={styles.kpiLabel}>Verdict</span>
                  <span
                    data-testid="bench-verdict"
                    class={`${styles.pill} ${verdictClass(view().verdict.verdict)}`}
                  >
                    {verdictLabel(view().verdict.verdict)}
                  </span>
                  <span class={styles.kpiSub}>{view().verdict.reason}</span>
                </div>

                <div class={styles.kpi}>
                  <span class={styles.kpiLabel}>Paired wall change</span>
                  <strong class={styles.kpiValue} data-testid="bench-median-delta">
                    {typeof view().cand.stats.paired_wall_pct_median === "number"
                      ? formatPct(view().cand.stats.paired_wall_pct_median ?? 0)
                      : "n/a"}
                  </strong>
                  <span class={styles.kpiSub}>
                    {(() => {
                      const ci = view().cand.stats.paired_wall_pct_ci;
                      return ci
                        ? `95% CI [${formatPct(ci.low_pct)}, ${formatPct(ci.high_pct)}]`
                        : "95% CI unavailable (< 6 usable pairs)";
                    })()}
                  </span>
                </div>

                <div class={styles.kpi}>
                  <span class={styles.kpiLabel}>Baseline → Candidate</span>
                  <strong class={styles.kpiValue}>
                    {(() => {
                      const bw = view().cand.stats.baseline_wall;
                      const cw = view().cand.stats.candidate_wall;
                      return `${bw ? formatNs(bw.median) : "n/a"} → ${cw ? formatNs(cw.median) : "n/a"}`;
                    })()}
                  </strong>
                  <span class={styles.kpiSub}>
                    {displayIdentity(view().rep.baseline)} vs{" "}
                    {displayIdentity(view().cand.candidate)}
                  </span>
                </div>

                <div class={styles.kpi}>
                  <span class={styles.kpiLabel}>Measured pairs</span>
                  <strong class={styles.kpiValue}>
                    {view().cand.stats.usable_pairs} / {view().cand.stats.total_pairs}
                  </strong>
                  <span class={styles.kpiSub}>
                    {view().cand.stats.ab_pairs} AB, {view().cand.stats.ba_pairs} BA,{" "}
                    {view().rep.environment.workload_equivalence}
                  </span>
                </div>
              </section>

              <PairedChart
                stats={view().cand.stats}
                pairs={view().cand.pairs}
                thresholdPct={thresholdPct()}
              />

              <section class={styles.card}>
                <div class={styles.cardHeader}>
                  <h2>Metrics</h2>
                  <span class={styles.muted}>
                    {view().rep.environment.cpu_model}, {view().rep.environment.os}
                  </span>
                </div>
                <div class={styles.tableWrap}>
                  <table class={styles.table}>
                    <thead>
                      <tr>
                        <th>Metric</th>
                        <th class={styles.num}>Baseline median (IQR)</th>
                        <th class={styles.num}>Candidate median (IQR)</th>
                      </tr>
                    </thead>
                    <tbody>
                      <MetricRow
                        label="Wall time"
                        base={view().cand.stats.baseline_wall}
                        cand={view().cand.stats.candidate_wall}
                        format={formatNs}
                      />
                      <MetricRow
                        label="CPU time"
                        base={view().cand.stats.baseline_cpu}
                        cand={view().cand.stats.candidate_cpu}
                        format={formatNs}
                      />
                      <MetricRow
                        label="Cycles"
                        base={view().cand.stats.baseline_cycles}
                        cand={view().cand.stats.candidate_cycles}
                        format={formatCount}
                      />
                      <MetricRow
                        label="Instructions"
                        base={view().cand.stats.baseline_instructions}
                        cand={view().cand.stats.candidate_instructions}
                        format={formatCount}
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
                        {(ipc) => (
                          <tr>
                            <td>IPC</td>
                            <td class={styles.num}>{ipc().bi.toFixed(2)}</td>
                            <td class={styles.num}>{ipc().ci.toFixed(2)}</td>
                          </tr>
                        )}
                      </Show>
                    </tbody>
                  </table>
                </div>
              </section>

              <Show when={view().cand.profile_explanation}>
                {(exp) => (
                  <section class={styles.card} aria-label="Follow-up profile explanation">
                    <div class={styles.cardHeader}>
                      <h2>Top changed functions (follow-up profile)</h2>
                      <Show when={hasProfile()}>
                        <Button variant="ghost" onClick={() => setTab("flamegraph")}>
                          Open flamegraph diff
                        </Button>
                      </Show>
                    </div>
                    <p class={styles.muted}>{exp().note}</p>
                    <Show when={exp().available && exp().top_changes.length > 0}>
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
                              {(row) => (
                                <tr>
                                  <td class={styles.mono}>{row.function}</td>
                                  <td class={styles.num}>{formatNs(row.before_own_ns)}</td>
                                  <td class={styles.num}>{formatNs(row.after_own_ns)}</td>
                                  <td class={styles.num}>
                                    {row.delta_own_ns >= 0 ? "+" : "-"}
                                    {formatNs(Math.abs(row.delta_own_ns))}
                                  </td>
                                  <td class={styles.num}>
                                    {row.share_before_pct.toFixed(1)}% →{" "}
                                    {row.share_after_pct.toFixed(1)}%
                                  </td>
                                  <td class={styles.num}>
                                    <Button
                                      variant="ghost"
                                      onClick={() => openDisassembly(row.function, row.base_name)}
                                    >
                                      Disassembly
                                    </Button>
                                  </td>
                                </tr>
                              )}
                            </For>
                          </tbody>
                        </table>
                      </div>
                    </Show>
                  </section>
                )}
              </Show>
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
                <DisassemblyDiffPanel
                  caseIndex={caseIdx()}
                  candidateIndex={view().cand.candidate_index}
                  symbol={sel().symbol}
                  baseSymbol={sel().baseSymbol}
                />
              )}
            </Show>
          </>
        )}
      </Show>
    </div>
  );
}
