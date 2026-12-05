import { createEffect, createMemo, For, Show } from "solid-js";

import { devicePixelRatioNow } from "../../charts/canvas";
import { rampIndex } from "../../charts/heatmap";
import { chartColors, themeVersion } from "../../charts/theme";
import { extentOf } from "../../charts/timeseries";
import { TimeSeries } from "../../charts/TimeSeries";
import { formatChange, formatWeight, percent, shareChange } from "../../profiler/model";
import { aria, uniqueId } from "../../ui/focus";
import { closeSteps, type FleetByMachine, formatValue, highest, poolMax, windowOf } from "../model";
import { SCOPE } from "../scope";
import { DEFAULT_BREAKDOWN } from "../view";
import { Streamed, toggleFilter, type Workspace } from "./common";

import styles from "./panes.module.css";

const NS_PER_MS = 1_000_000;
const HOST = "host.name";

/** The most machines the list draws; the rest are the ones nearest the median. */
const MOST_MACHINES = 200;

/** Each bucket's mean over the machines that reported in it. */
export function fleetMean(answer: FleetByMachine): Float64Array {
  return Float64Array.from(answer.timesMs, (_, at) => {
    let sum = 0;
    let count = 0;
    for (const machine of answer.machines) {
      const value = machine.values[at] ?? Number.NaN;
      if (Number.isFinite(value)) {
        sum += value;
        count += 1;
      }
    }
    return count > 0 ? sum / count : Number.NaN;
  });
}

/** The machine with the highest value over the window. */
export function peakMachine(answer: FleetByMachine) {
  let peak = answer.machines[0];
  for (const machine of answer.machines) {
    if (peak && machine.overall > peak.overall) {
      peak = machine;
    }
  }
  return peak ?? null;
}

const has = (answer: FleetByMachine) =>
  answer.machines.some((machine) => machine.values.some((value) => value > 0));

/** The window's machines as one strip: the fleet's mean, its busiest machine, and gaps. */
export function OverTimePane(props: { ws: Workspace }) {
  const ws = props.ws;
  const peak = createMemo(() => {
    const answer = ws.live.byMachine();
    return answer ? peakMachine(answer) : null;
  });
  const series = createMemo(() => {
    const answer = ws.live.byMachine();
    if (!answer) {
      return [];
    }
    const line = (id: string, label: string, values: ArrayLike<number>, color: number) => {
      const { xs, ys } = closeSteps(answer.timesMs, values, answer.bucketNs);
      return { id, label, xs, ys, kind: "step" as const, color };
    };
    const top = peak();
    if (answer.machines.length === 1 && top) {
      return [line("peak", top.hostname, top.values, 1)];
    }
    return [
      line("mean", "fleet mean", fleetMean(answer), 1),
      ...(top ? [line("peak", `peak: ${top.hostname}`, top.values, 3)] : []),
    ];
  });
  const gaps = createMemo(() =>
    (ws.live.byMachine()?.gaps ?? []).map((gap) => ({
      x0: gap.startTime / NS_PER_MS,
      x1: gap.endTime / NS_PER_MS,
    })),
  );
  // The axis spans the chosen window even where nothing was recorded, and reaches the end
  // of the last bucket, which may run past the window.
  const domain = createMemo(() => {
    const window = windowOf(ws.scope().range, ws.live.byMachineAtNs());
    const data = extentOf(series());
    return data ? { x0: Math.min(window.x0, data.x0), x1: Math.max(window.x1, data.x1) } : window;
  });
  // The chart's zoom is the scope's window, so a brush is a URL change that Back undoes.
  const view = () => {
    const range = ws.scope().range;
    return range.kind === "absolute" ? { x0: range.startMs, x1: range.endMs } : null;
  };
  const brushed = (next: { x0: number; x1: number } | null) => {
    if (next === null) {
      ws.setScope({ range: SCOPE.range.fallback });
      return;
    }
    const startMs = Math.floor(next.x0);
    const endMs = Math.max(Math.ceil(next.x1), startMs + 1);
    ws.setScope({ range: { kind: "absolute", startMs, endMs } });
  };
  return (
    <Streamed ws={ws} value={ws.live.byMachine()} has={has} failed={ws.live.failed("by_machine")}>
      {(answer) => (
        <>
          <p class={styles.legend}>
            <Show
              when={answer().machines.length > 1}
              fallback={
                <Show when={peak()}>
                  {(top) => (
                    <span class={styles.key} data-color="1">
                      {top().hostname}
                    </span>
                  )}
                </Show>
              }
            >
              <span class={styles.key} data-color="1">
                fleet mean
              </span>
              <Show when={peak()}>
                {(top) => (
                  <span class={styles.key} data-color="3">
                    peak host ({top().hostname})
                  </span>
                )}
              </Show>
            </Show>
            <Show when={gaps().length > 0}>
              <span class={styles.gapKey}>
                {gaps().length === 1 ? "1 gap" : `${gaps().length} gaps`} in the data
              </span>
            </Show>
            <span class={styles.hint}>UTC · Drag to zoom</span>
          </p>
          <div class={styles.chart}>
            <TimeSeries
              label="Fleet over time"
              series={series()}
              sync="fleet"
              domain={domain()}
              view={view()}
              onView={brushed}
              yMin={0}
              bands={gaps()}
              formatY={(value) => formatValue(value, answer().unit)}
            />
          </div>
        </>
      )}
    </Streamed>
  );
}

/** Strips hidden in a tab have no width; this keeps them under every browser's canvas limit. */
const MOST_COLUMNS = 4096;

/** One machine's buckets as a row of colored cells, on the fleet's shared scale. */
function Strip(props: { values: ArrayLike<number>; max: number; scaleLabel: string }) {
  let canvas: HTMLCanvasElement | undefined;
  createEffect(
    () => [props.values, props.max, themeVersion()] as const,
    ([values, max]) => {
      const ctx = canvas?.getContext("2d");
      if (!canvas || !ctx) {
        return;
      }
      // At most a cell a device pixel; CSS stretches it with hard edges, so strips line up.
      const pixels = Math.round(canvas.clientWidth * devicePixelRatioNow());
      const cells = poolMax(values, pixels > 0 ? pixels : MOST_COLUMNS);
      canvas.width = cells.length;
      canvas.height = 1;
      const colors = chartColors();
      for (let at = 0; at < cells.length; at += 1) {
        const step = rampIndex(cells[at] ?? Number.NaN, max, colors.heat.length, false);
        ctx.fillStyle = step < 0 ? colors.grid : (colors.heat[step] ?? colors.grid);
        ctx.fillRect(at, 0, 1, 1);
      }
    },
  );
  return (
    <canvas
      class={styles.strip}
      aria-hidden="true"
      title={`Activity over time (peak ${props.scaleLabel})`}
      ref={(element) => {
        canvas = element;
      }}
    />
  );
}

/** Machines furthest from the fleet's median first; pick one to slice to it. */
export function MachinesPane(props: { ws: Workspace }) {
  const ws = props.ws;
  const picked = (hostname: string) =>
    ws.scope().filter.some((each) => each.key === HOST && each.value === hostname);
  return (
    <Streamed ws={ws} value={ws.live.byMachine()} has={has} failed={ws.live.failed("by_machine")}>
      {(answer) => {
        const max = createMemo(() => highest(answer().machines));
        const unit = () => answer().unit;
        return (
          <div class={styles.list}>
            <p class={styles.summary}>
              {answer().machines.length === 1
                ? "1 machine"
                : `${answer().machines.length} machines`}
              , median {formatValue(answer().median, unit())}. Pick one to filter to it.
            </p>
            <ul class={styles.rows} aria-label="Machines, furthest from the median first">
              <For each={answer().machines.slice(0, MOST_MACHINES)} keyed={(m) => m.machineId}>
                {(machine) => (
                  <li>
                    <button
                      type="button"
                      class={styles.row}
                      aria-pressed={aria(picked(machine().hostname))}
                      onClick={() => toggleFilter(ws, HOST, machine().hostname)}
                    >
                      <span class={styles.name}>
                        {machine().hostname}
                        <Show when={machine().environment}>
                          <span class={styles.tag}>{machine().environment}</span>
                        </Show>
                      </span>
                      <span class={styles.value}>{formatValue(machine().overall, unit())}</span>
                      <Strip
                        values={machine().values}
                        max={max()}
                        scaleLabel={formatValue(max(), unit())}
                      />
                    </button>
                  </li>
                )}
              </For>
            </ul>
          </div>
        );
      }}
    </Streamed>
  );
}

/** Where the time goes along one dimension; pick a value to filter to it. */
export function BreakdownPane(props: { ws: Workspace }) {
  const ws = props.ws;
  const selectId = uniqueId("breakdown");
  const dimension = () => ws.view().bd;
  const choices = createMemo(() => {
    const seen = ws.dimensions();
    const known = [...Object.keys(seen?.indexed ?? {}), ...Object.keys(seen?.adhoc ?? {})];
    const first = [DEFAULT_BREAKDOWN, "service.version", HOST, "deployment.environment"];
    return [...new Set([...first, dimension(), ...known.toSorted()])];
  });
  const answer = () => {
    const now = ws.live.breakdown();
    return now && now.dimension === dimension() ? now : null;
  };
  const label = (value: string) =>
    dimension() === "service.version" ? (ws.dimensions()?.versions[value] ?? value) : value;
  const picked = (value: string) =>
    ws.scope().filter.some((each) => each.key === dimension() && each.value === value);
  return (
    <div class={styles.pane}>
      <div class={styles.toolbar}>
        <label for={selectId}>Group by</label>
        <select
          id={selectId}
          onChange={(event) => {
            ws.setView({ bd: event.currentTarget.value });
          }}
        >
          <For each={choices()}>
            {(each) => (
              <option value={each} selected={each === dimension()}>
                {each}
              </option>
            )}
          </For>
        </select>
      </div>
      <Streamed
        ws={ws}
        value={answer()}
        has={(now) => now.rows.length > 0}
        failed={ws.live.failed("breakdown")}
      >
        {(now) => (
          <ul class={styles.rows} aria-label={`Time by ${dimension()}`}>
            <For each={now().rows} keyed={(row) => row.value}>
              {(row) => (
                <li>
                  <button
                    type="button"
                    class={styles.row}
                    aria-pressed={aria(picked(row().value))}
                    onClick={() => toggleFilter(ws, dimension(), row().value)}
                  >
                    <span class={styles.name}>{label(row().value)}</span>
                    <span class={styles.value}>
                      {formatWeight(row().total, now().unit)} · {percent(row().total, now().total)}
                      <Show when={row().baseTotal !== undefined && now().baseTotal !== null}>
                        {" "}
                        <span class={styles.change}>
                          {formatChange(
                            shareChange(
                              row().total,
                              now().total,
                              row().baseTotal ?? 0,
                              now().baseTotal ?? 0,
                            ),
                          )}
                        </span>
                      </Show>
                    </span>
                    <span class={styles.share} aria-hidden="true">
                      <span style={{ width: `${Math.min(100, row().share * 100)}%` }} />
                    </span>
                  </button>
                </li>
              )}
            </For>
          </ul>
        )}
      </Streamed>
    </div>
  );
}
