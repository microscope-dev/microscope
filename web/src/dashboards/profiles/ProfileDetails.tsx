import { createMemo, createSignal, For, Show, untrack } from "solid-js";

import { calleesOf, callersOf } from "../../fleet/tree";
import { machinePage } from "../../links";
import { createLoad } from "../../profiler/async";
import { type CallTree, formatChange, formatWeight, shareChange } from "../../profiler/model";
import { Answered, loadTree } from "../../profiler/panes/common";
import { FunctionsPane } from "../../profiler/panes/FunctionsPane";
import { SandwichView } from "../../profiler/panes/Sandwich";
import { SourcePane } from "../../profiler/panes/SourcePane";
import { SyscallLogPane } from "../../profiler/panes/SyscallLogPane";
import { SyscallsPane } from "../../profiler/panes/SyscallsPane";
import { TimelinePane } from "../../profiler/panes/TimelinePane";
import { createSession } from "../../profiler/session";
import { localSources, NO_SOURCES } from "../../profiler/sources";
import { GRANULARITIES, type Granularity } from "../../profiler/state";
import { useRuntime } from "../../runtime";
import { Button } from "../../ui/Button";
import type { Frame } from "../model";
import type { createProfiles } from "./index";

import styles from "../../profiler/profiler.module.css";

type Profiles = ReturnType<typeof createProfiles>;
type Analysis = NonNullable<ReturnType<Profiles["analysis"]>>;

function FunctionDetails(props: { tree: CallTree; name: string; unit: string }) {
  const callers = createMemo(() => callersOf(props.tree, props.name));
  const callees = createMemo(() => calleesOf(props.tree, props.name));
  return (
    <div style={{ display: "flex", height: "360px" }}>
      <SandwichView
        name={props.name}
        callers={{ kind: "ready", value: callers() }}
        callees={{ kind: "ready", value: callees() }}
        unit={props.unit}
      >
        <span>Inclusive {formatWeight(callees().weight, props.unit)}</span>
        <Show when={props.tree.baseWeight !== null}>
          <span>
            Baseline {formatWeight(callees().baseWeight ?? 0, props.unit)} (
            {formatChange(
              shareChange(
                callees().weight,
                props.tree.weight,
                callees().baseWeight ?? 0,
                props.tree.baseWeight ?? 0,
              ),
            )}
            )
          </span>
        </Show>
      </SandwichView>
    </div>
  );
}

const VIEWS = ["Function", "Top functions", "Timeline", "Syscalls", "Syscall log"] as const;
const TRANSFORMS = { focus: "Focus on", drop: "Hide stacks through", merge: "Merge away" };

function CaptureDetails(props: {
  source: Extract<Analysis["source"], { kind: "capture" }>;
  tree: CallTree;
  name: string;
}) {
  const runtime = useRuntime();
  const [view, setView] = createSignal<(typeof VIEWS)[number]>("Function");
  const session = createSession(
    props.source.captures,
    props.name,
    props.source.range,
    runtime.mode === "local" ? localSources() : NO_SOURCES,
    props.source.showAllFrames,
  );
  const { head, base, query, set } = session;
  const capture = () => session.shown().capture;
  const unit = head.summary.unit;
  const initial = JSON.stringify(untrack(session.params));
  const tree = createLoad(
    () => (view() === "Function" ? session.params() : null),
    (params) =>
      JSON.stringify(params) === initial ? Promise.resolve(props.tree) : loadTree(session, params),
  );
  return (
    <>
      <div class={styles.toolbar}>
        <Show when={base}>
          <label class={styles.field}>
            Capture
            <select
              value={query().show}
              onChange={(e) => {
                const show = e.currentTarget.value as ReturnType<typeof query>["show"];
                set({ show, thread: null, range: show === "base" ? null : props.source.range });
              }}
            >
              <option value="diff">
                {head.name} compared with {base?.name} (whole capture)
              </option>
              <option value="head">{head.name}</option>
              <option value="base">{base?.name}</option>
            </select>
          </label>
        </Show>
        <Button
          aria-pressed={query().allFrames ? "true" : "false"}
          variant={query().allFrames ? "primary" : "default"}
          onClick={() => set({ allFrames: !query().allFrames })}
        >
          Show all frames
        </Button>
        <label class={styles.field}>
          Thread in {capture().name}
          <select
            value={query().thread ?? ""}
            onChange={(e) => {
              const row = e.currentTarget.value;
              set({ thread: row === "" ? null : Number(row) });
            }}
          >
            <option value="">All threads</option>
            <For each={capture().summary.threads}>
              {(row) => (
                <option value={row.row}>
                  {row.name} (PID {row.pid}, TID {row.tid}, {row.samples} samples)
                </option>
              )}
            </For>
          </select>
        </label>
        <label class={styles.field}>
          Granularity
          <select
            value={query().g}
            onChange={(e) => set({ g: e.currentTarget.value as Granularity })}
          >
            <For each={GRANULARITIES}>{(g) => <option value={g}>{g}</option>}</For>
          </select>
        </label>
        <Show when={query().range}>
          {(range) => (
            <Button onClick={() => set({ range: null })}>
              Clear {range().start}–{range().end} ns
            </Button>
          )}
        </Show>
        <For each={query().tf}>
          {(item, i) => (
            <Button onClick={() => set({ tf: query().tf.filter((_, at) => at !== i()) })}>
              Remove {item.key}: {item.value}
            </Button>
          )}
        </For>
      </div>
      <Show when={base && query().show === "diff" && query().thread !== null}>
        <p>Thread details use {head.name} only. Choose all threads to compare.</p>
      </Show>
      <div class={styles.toolbar}>
        <For each={VIEWS}>
          {(label) => (
            <Button
              aria-pressed={view() === label ? "true" : "false"}
              variant={view() === label ? "primary" : "default"}
              onClick={() => setView(label)}
            >
              {label}
            </Button>
          )}
        </For>
      </div>
      <Show when={view() === "Function"}>
        <div class={styles.toolbar}>
          <For each={Object.entries(TRANSFORMS)}>
            {([key, label]) => (
              <Button
                title={`${label} ${query().fn}`}
                onClick={() => {
                  set({ tf: [...query().tf, { key, value: query().fn }] });
                  if (key !== "focus") setView("Top functions");
                }}
              >
                {label}
              </Button>
            )}
          </For>
        </div>
        <Answered state={tree()} label="the call tree">
          {(answer) => <FunctionDetails tree={answer()} name={query().fn} unit={unit} />}
        </Answered>
        <SourcePane session={session} />
      </Show>
      <Show when={view() === "Top functions"}>
        <FunctionsPane
          session={session}
          onSelect={(fn) => {
            set({ fn });
            setView("Function");
          }}
        />
      </Show>
      <Show when={view() === "Timeline"}>
        <TimelinePane session={session} />
      </Show>
      <Show when={view() === "Syscalls" || view() === "Syscall log"}>
        <label class={styles.field}>
          Syscall filter
          <input
            type="search"
            placeholder="trace=read,write"
            value={query().filter}
            onChange={(e) => set({ filter: e.currentTarget.value.trim() })}
          />
        </label>
        <Show when={view() === "Syscalls"} fallback={<SyscallLogPane session={session} />}>
          <SyscallsPane session={session} onLog={() => setView("Syscall log")} />
        </Show>
      </Show>
    </>
  );
}

function FleetDetails(props: {
  source: Extract<Analysis["source"], { kind: "fleet" }>;
  tree: CallTree;
  name: string;
  unit: string;
}) {
  const [compare, setCompare] = createSignal(false);
  const { baseline } = props.source;
  const state = createLoad(
    () => compare() || null,
    (_, signal) => props.source.compare(signal),
  );
  return (
    <>
      <Show
        when={!baseline}
        fallback={
          <p>
            Compared with{" "}
            {baseline?.kind === "shift"
              ? baseline.offset_secs === 3600
                ? "one hour earlier"
                : `${baseline.offset_secs} seconds earlier`
              : baseline?.kind === "rest_of_group"
                ? "the rest of the group"
                : "the previous version"}
          </p>
        }
      >
        <label>
          <input
            type="checkbox"
            checked={compare()}
            onChange={(event) => setCompare(event.currentTarget.checked)}
          />{" "}
          Compare with one hour earlier
        </label>
      </Show>
      <Show
        when={compare()}
        fallback={<FunctionDetails tree={props.tree} name={props.name} unit={props.unit} />}
      >
        <Answered state={state()} label="the comparison">
          {(tree) => <FunctionDetails tree={tree()} name={props.name} unit={props.unit} />}
        </Answered>
      </Show>
      <p>Open a capture for thread and source details.</p>
    </>
  );
}

export function ProfileDetails(props: { profiles: Profiles; frame: Frame }) {
  const runtime = useRuntime();
  return (
    <Show when={props.frame} keyed>
      {(frame) => {
        const analysis = props.profiles.analysis(frame);
        if (!analysis) return <p>Select a frame in the current profile.</p>;
        const { tree, source, result } = analysis;
        const key = tree.keys[tree.key[result.frames.indexOf(frame)] ?? 0];
        const stack: Frame[] = [];
        let cursor: Frame | undefined = frame;
        while (cursor) {
          stack.push(cursor);
          cursor = cursor.parent === null ? undefined : result.frames[cursor.parent];
        }
        const machine = source.kind === "fleet" ? source.machine : undefined;
        return (
          <section aria-label="Profile details" style={{ "overflow-wrap": "anywhere" }}>
            <ol aria-label="Selected stack">
              <For each={stack.toReversed()}>{(item) => <li>{item.name}</li>}</For>
            </ol>
            <p>
              Self {formatWeight(frame.self, result.unit)}, inclusive{" "}
              {formatWeight(frame.inclusive, result.unit)}
              <Show when={frame.baseline !== undefined}>
                , baseline {formatWeight(frame.baseline ?? 0, result.unit)}
              </Show>
            </p>
            <p>
              {key?.module} {key?.file}
              {key?.line ? `:${key.line}` : ""}
            </p>
            {runtime.mode === "local" ? (
              <a href="/app/debug/start">Start debugging</a>
            ) : machine === undefined ? null : (
              <a href={machinePage(machine)}>Open machine {machine}</a>
            )}
            {source.kind === "capture" ? (
              <CaptureDetails source={source} tree={tree} name={frame.name} />
            ) : (
              <FleetDetails source={source} tree={tree} name={frame.name} unit={result.unit} />
            )}
          </section>
        );
      }}
    </Show>
  );
}
