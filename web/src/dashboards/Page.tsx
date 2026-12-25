import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createMemo, createSignal, onSettled, Show } from "solid-js";

import { getJson, isRecord } from "../api";
import { sections } from "../home/sections";
import { openCaptureCommand, takeHandedOff } from "../profiler/handoff";
import { UploadDialog } from "../profiler/Upload";
import { useRuntime } from "../runtime";
import { usePageCommands } from "../shell/pageCommands";
import type { WindowNs } from "../time/drag";
import { FixedRange } from "../time/FixedRange";
import { LiveButton } from "../time/LiveButton";
import { Button } from "../ui/Button";
import { PageHeader } from "../ui/PageFrame";
import { Board, download, type Source } from "./Board";
import { adaptDashboardBuckets, runDurationNs } from "./bucket";
import captureBoard from "./capture.json";
import { Editor } from "./editor";
import { type Focus, linkedTrace, urlWithTrace } from "./focus";
import type { Dashboard } from "./model";
import comparison from "./profile-comparison.json";
import health from "./service-health.json";
import { rangeOf } from "./sql";
import { starters } from "./starters";
import { parseDashboard } from "./validate";

import styles from "./board.module.css";

function capture(name: string, index: number) {
  return {
    name,
    bytes: async () => {
      const response = await fetch(`/api/captures/${index}`);
      if (!response.ok) throw new Error(`Could not read ${name}: ${response.status}`);
      return response.arrayBuffer();
    },
  };
}

function runSource(run: Record<string, unknown>): Source {
  return {
    kind: "run",
    active: run.active === true,
    scope: {
      org: 0,
      ...(typeof run.started_at_ns === "string" ? { runStartNs: run.started_at_ns } : {}),
    },
    name: `${run.active ? "Active" : "Recorded"} run ${run.run_id}`,
    inputs: run.capture && !run.active ? [capture("profile.usprof", 0)] : [],
  };
}

/** A board for data on this machine, with the time it shows. */
function Recording(props: {
  source: Source;
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  initialFocus?: Focus | undefined;
  clearFocus?: () => void;
}) {
  const [paused, pause] = createSignal<number | null>(null);
  const [zoomed, zoom] = createSignal<WindowNs | null>(null);
  const source = createMemo((): Source => {
    const window = zoomed();
    if (!window) return props.source;
    const scope = { ...props.source.scope, fromNs: String(window.from), toNs: String(window.to) };
    return { ...props.source, scope };
  });
  const toggle = () => pause(paused() === null ? Date.now() : null);
  return (
    <>
      <div class={styles.bar}>
        <strong>{props.source.name}</strong>
        <span class={styles.space} />
        <FixedRange
          range={zoomed() && rangeOf(source().scope)}
          zoomed={zoomed() !== null}
          reset={() => zoom(null)}
        />
        <Show when={props.source.active && !zoomed()}>
          <LiveButton paused={paused()} toggle={toggle} />
        </Show>
      </div>
      <Board
        source={source()}
        dashboard={props.dashboard}
        change={props.change}
        every={props.source.active && !zoomed() && paused() === null ? 5000 : null}
        zoom={zoom}
        zoomOut={() => zoom(null)}
        {...(props.initialFocus ? { initialFocus: props.initialFocus } : {})}
        {...(props.clearFocus ? { clearFocus: props.clearFocus } : {})}
      />
    </>
  );
}

export function LocalPage() {
  const runtime = useRuntime();
  const location = useLocation();
  const navigate = useNavigate();
  const starter = starters.get(new URLSearchParams(location.search).get("starter") ?? "");
  const [uploadable, allowUpload] = createSignal(false);
  const [source, bind] = createSignal<Source>();
  const [upload, setUpload] = createSignal(false);
  const [dashboard, edit] = createSignal<Dashboard>(health as Dashboard);
  const showUpload = () => setUpload(true);
  const initialFocus = createMemo((): Focus | undefined => {
    const trace = linkedTrace(location.search);
    return trace ? { trace } : undefined;
  });
  const clearFocus = () =>
    navigate(urlWithTrace(location.pathname, location.search, location.hash, ""), {
      scroll: false,
    });
  if (runtime.mode === "local") {
    usePageCommands(() => [
      openCaptureCommand(navigate),
      ...(source() && uploadable()
        ? [
            {
              id: "capture.upload",
              title: "Upload capture…",
              group: "Quick actions",
              keywords: "share cloud recording .usprof",
              run: showUpload,
            },
          ]
        : []),
    ]);
  }
  const parents =
    runtime.mode === "cloud" ? [{ label: "Captures", href: sections.Captures }] : undefined;
  const [error, fail] = createSignal("");
  function files(selected: readonly File[]) {
    if (selected.length === 0 || selected.length > 2) {
      fail("Choose one capture or two to compare.");
      return;
    }
    allowUpload(false);
    openCaptures(
      selected
        .toSorted((a, b) => a.lastModified - b.lastModified)
        .map((file) => ({ name: file.name, bytes: () => file.arrayBuffer() })),
    );
  }
  function openCaptures(inputs: Source["inputs"]) {
    fail("");
    edit(starter ?? ((inputs.length === 2 ? comparison : captureBoard) as Dashboard));
    bind({
      kind: "capture",
      inputs,
      name: inputs.map((input) => input.name).join(" → "),
      scope: { org: 0 },
    });
  }
  async function open() {
    const selected = takeHandedOff();
    if (selected.length > 0) {
      files(selected);
      return;
    }
    if (runtime.mode !== "local") return;
    if (runtime.local.captures.length > 0) {
      allowUpload(runtime.local.role === "control");
      openCaptures(runtime.local.captures.map(capture));
      return;
    }
    const info = await getJson("/api/local");
    if (!isRecord(info) || info.target !== "run") return;
    const run = await getJson("/api/run");
    if (!isRecord(run)) throw new Error("Missing run metadata");
    const initial =
      starter ??
      (run.dashboard
        ? await parseDashboard(JSON.stringify(run.dashboard))
        : adaptDashboardBuckets(health as Dashboard, runDurationNs(run)));
    if (source()) return;
    edit(initial);
    bind(runSource(run));
  }
  // A run's profile becomes readable when the recorder closes it.
  createEffect(source, (bound) => {
    if (!bound?.active) return;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    async function check() {
      if (!document.hidden) {
        try {
          const run = await getJson("/api/run", { signal });
          if (signal.aborted) return;
          fail("");
          if (isRecord(run) && run.active === false) {
            bind(runSource(run));
            return;
          }
        } catch (reason) {
          if (signal.aborted) return;
          fail(String(reason));
        }
      }
      timer = window.setTimeout(check, 5000);
    }
    timer = window.setTimeout(check, 5000);
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  });
  onSettled(() => {
    open().catch((reason: unknown) => fail(String(reason)));
  });
  return (
    <div class={styles.page}>
      <Show when={error()}>
        <p role="alert">{error()}</p>
      </Show>
      <Show
        when={source()}
        keyed
        fallback={
          <>
            <PageHeader parents={parents} title="Open a recording" />
            <p>
              Run <code>microscope web --run DIR</code> or choose one or two .usprof files.
            </p>
          </>
        }
      >
        {(bound) => (
          <>
            <PageHeader
              parents={parents}
              title={dashboard().title}
              actions={
                <>
                  <Show when={uploadable()}>
                    <Button onClick={showUpload}>Upload</Button>
                    <UploadDialog
                      open={upload()}
                      onClose={() => setUpload(false)}
                      index={bound.inputs.length - 1}
                      name={bound.inputs.at(-1)?.name ?? bound.name}
                    />
                  </Show>
                  <Editor dashboard={dashboard()} change={edit} source={bound} />
                  <Button onClick={() => download(dashboard())}>Export JSON</Button>
                </>
              }
            />
            <Recording
              source={bound}
              dashboard={dashboard()}
              change={edit}
              initialFocus={initialFocus()}
              clearFocus={clearFocus}
            />
          </>
        )}
      </Show>
      <p>
        <label>
          Open captures{" "}
          <input
            data-capture-picker
            type="file"
            multiple
            accept=".usprof"
            onChange={(e) => files(Array.from(e.currentTarget.files ?? []))}
          />
        </label>
      </p>
    </div>
  );
}
