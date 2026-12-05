import type { JSX } from "@solidjs/web";
import { createSignal, For, onCleanup, onSettled, Show, untrack } from "solid-js";

import { createDock, definePanes, DockView, type Preset } from "../dock/Dock";
import { group, split } from "../dock/layout";
import { useRuntime } from "../runtime";
import { useWorkspaceChrome, type WorkspaceMenu } from "../shell/chrome";
import { Button } from "../ui/Button";
import { FilterChip } from "../ui/FilterChip";
import { ErrorState, LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { useQuery } from "../useQuery";
import { openCloud } from "./cloud";
import { EngineClient } from "./engine/client";
import { takeHandedOff } from "./handoff";
import { formatWeight } from "./model";
import { FlamePane } from "./panes/FlamePane";
import { FunctionsPane } from "./panes/FunctionsPane";
import { SourcePane } from "./panes/SourcePane";
import { SyscallLogPane } from "./panes/SyscallLogPane";
import { SyscallsPane } from "./panes/SyscallsPane";
import { TimelinePane } from "./panes/TimelinePane";
import { TreePane } from "./panes/TreePane";
import { profilerProduct } from "./product";
import { createSession, type Session } from "./session";
import { type Capture, type Input, OpenError, openInEngine } from "./source";
import { localSources, NO_SOURCES } from "./sources";
import { describeTransform, GRANULARITIES, SCHEMA, transformsOf } from "./state";
import { UploadDialog } from "./Upload";

import styles from "./profiler.module.css";

type Phase =
  | { kind: "empty" }
  | { kind: "opening"; names: readonly string[] }
  | { kind: "open"; captures: readonly Capture[] }
  | { kind: "error"; error: unknown };

/** Where a workspace's captures come from before anyone drops a file. */
export type Origin =
  | { kind: "local" }
  | { kind: "inputs"; inputs: () => Promise<Input[]> }
  | { kind: "cloud"; id: string };

const PANES: readonly { id: string; title: string; render: (session: Session) => JSX.Element }[] = [
  { id: "flamegraph", title: "Flamegraph", render: (session) => <FlamePane session={session} /> },
  {
    id: "functions",
    title: "Top Functions",
    render: (session) => <FunctionsPane session={session} />,
  },
  { id: "tree", title: "Call Tree", render: (session) => <TreePane session={session} /> },
  { id: "timeline", title: "Timeline", render: (session) => <TimelinePane session={session} /> },
  { id: "source", title: "Source", render: (session) => <SourcePane session={session} /> },
  { id: "syscalls", title: "Syscalls", render: (session) => <SyscallsPane session={session} /> },
  {
    id: "syscall-log",
    title: "Syscall Log",
    render: (session) => <SyscallLogPane session={session} />,
  },
];

const CAPTURE_PANES = definePanes<() => Session | null>(
  { product: profilerProduct, workspace: "capture" },
  PANES.map((pane) => ({
    id: pane.id,
    title: pane.title,
    // Keyed: new captures mount fresh panes rather than reuse one's loaded answers.
    render: (session) => (
      <Show when={session()} keyed>
        {(shown) => pane.render(shown)}
      </Show>
    ),
  })),
);

const PRESETS: readonly Preset[] = [
  {
    id: "overview",
    label: "Overview",
    layout: split(
      "column",
      [
        group(["timeline"]),
        split("row", [group(["flamegraph", "tree"]), group(["functions", "source"])], [0.6, 0.4]),
      ],
      [0.3, 0.7],
    ),
  },
  {
    id: "flame",
    label: "Flamegraph focus",
    layout: split("row", [group(["flamegraph"]), group(["functions", "tree"])], [0.75, 0.25]),
  },
  {
    id: "syscalls",
    label: "Syscalls",
    layout: split(
      "column",
      [
        group(["timeline"]),
        split("row", [group(["syscalls"]), group(["syscall-log"])], [0.5, 0.5]),
      ],
      [0.3, 0.7],
    ),
  },
];

const copyLink = () => {
  navigator.clipboard.writeText(window.location.href).then(
    () => toast({ message: "Link copied", tone: "ok" }),
    () => toast({ message: "Could not copy the link", tone: "err" }),
  );
};

/** Files as inputs; with two, the older is the base, as a before-and-after comparison reads. */
export function fileInputs(files: readonly File[]): Input[] {
  return files
    .toSorted((a, b) => a.lastModified - b.lastModified)
    .map((file) => ({ name: file.name, bytes: () => file.arrayBuffer() }));
}

async function download(index: number, name: string): Promise<ArrayBuffer> {
  const response = await fetch(`/api/captures/${index}`, { credentials: "same-origin" });
  if (response.status === 403) {
    throw new Error("This page cannot read the capture. Open the link microscope web printed.");
  }
  if (!response.ok) {
    throw new Error(`microscope web could not serve ${name}: ${await response.text()}`);
  }
  return response.arrayBuffer();
}

/**
 * The capture profiler: drop or pick one .usprof file to explore it, or two to compare them.
 * Captures open in a Worker running microscope-data as wasm, so nothing leaves the browser.
 */
export function CaptureWorkspace(props: { title: string; origin: Origin }) {
  const runtime = useRuntime();
  const url = useQuery(SCHEMA);
  const engine = new EngineClient();
  // Right away, not in onSettled: a workspace torn down before it settles still ends its Worker.
  onCleanup(() => engine.terminate());
  const sources = runtime.mode === "local" ? localSources() : NO_SOURCES;
  const [session, setSession] = createSignal<Session | null>(null);
  // The dock outlives the captures, so its View menu and layout stay put between files.
  const dock = createDock({ panes: CAPTURE_PANES, context: () => session, presets: PRESETS });
  const [ready, setReady] = createSignal<"loading" | "ready" | "failed">("loading");
  const [phase, setPhase] = createSignal<Phase>({ kind: "empty" });
  const [over, setOver] = createSignal(false);
  /** The most slots any open has used, so a later open closes what an earlier one left. */
  let slots = 0;
  /** Counts opens, so one that finishes after a newer one started changes nothing. */
  let opens = 0;
  let fetching: AbortController | null = null;
  let picker: HTMLInputElement | undefined;
  let pickingBase = false;

  /** The inputs now open, so Compare with… can reopen the head beside a new base. */
  let current: readonly Input[] = [];
  /** Why services answers the open capture's queries, when it does. */
  const [remote, setRemote] = createSignal<string | null>(null);
  /** The served capture that is open, by microscope web's number, so it can be uploaded. */
  const [served, setServed] = createSignal<number | null>(null);
  const [uploading, setUploading] = createSignal(false);

  const show = (captures: readonly Capture[]) => {
    setSession(createSession(captures, url, (pane) => dock.show(pane), sources));
    setPhase({ kind: "open", captures });
    for (const capture of captures.filter((each) => each.file.truncated)) {
      toast({
        message: `${capture.name} was cut short; showing its ${capture.file.chunks} complete chunks`,
        tone: "info",
      });
    }
  };

  /** Starts an open, ending any earlier one; the result says whether this one is still the latest. */
  const begin = () => {
    opens += 1;
    fetching?.abort();
    fetching = null;
    const mine = opens;
    return () => mine === opens;
  };

  const open = async (inputs: readonly Input[], servedIndex: number | null = null) => {
    if (inputs.length === 0) {
      return;
    }
    const latest = begin();
    setSession(null);
    setRemote(null);
    setServed(null);
    setPhase({ kind: "opening", names: inputs.map((each) => each.name) });
    slots = Math.max(slots, inputs.length);
    try {
      const captures = await openInEngine(engine, inputs, slots, latest);
      if (!latest()) {
        return;
      }
      current = inputs;
      setServed(servedIndex);
      show(captures);
    } catch (error) {
      if (latest()) {
        setPhase({ kind: "error", error });
      }
    }
  };

  const openFromCloud = async (id: string) => {
    const latest = begin();
    const controller = new AbortController();
    fetching = controller;
    setPhase({ kind: "opening", names: [`capture ${id}`] });
    try {
      const opened = await openCloud(id, url[0]().engine === "server", controller.signal);
      if (!latest()) {
        return;
      }
      if (opened.where === "browser") {
        await open([opened.input]);
        return;
      }
      current = [];
      setRemote(opened.reason);
      show([opened.capture]);
    } catch (error) {
      if (latest()) {
        setPhase({ kind: "error", error: new OpenError(`capture ${id}`, error) });
      }
    }
  };

  const openFiles = (files: readonly File[], asBase: boolean) => {
    const head = current.at(-1);
    const [base] = fileInputs(files.slice(0, 1));
    if (asBase && head && base) {
      void open([base, head]);
    } else if (files.length > 2) {
      toast({ message: "Drop one capture to explore, or two to compare", tone: "err" });
    } else {
      void open(fileInputs(files));
    }
  };

  const inPhase =
    <K extends Phase["kind"]>(kind: K) =>
    (): Extract<Phase, { kind: K }> | null => {
      const now = phase();
      return now.kind === kind ? (now as Extract<Phase, { kind: K }>) : null;
    };

  const pick = (base: boolean) => {
    pickingBase = base;
    picker?.click();
  };

  onSettled(() => {
    engine.ready().then(
      () => setReady("ready"),
      () => setReady("failed"),
    );
    if (props.origin.kind === "local" && runtime.mode === "local") {
      const names = runtime.local.captures;
      void open(
        names.map((name, index) => ({ name, bytes: () => download(index, name) })),
        names.length - 1,
      );
    } else if (props.origin.kind === "cloud") {
      void openFromCloud(props.origin.id);
    } else if (props.origin.kind === "inputs") {
      const latest = begin();
      const inputs = props.origin.inputs;
      void (async () => {
        try {
          const loaded = await inputs();
          if (latest()) {
            await open(loaded);
          }
        } catch (error) {
          if (latest()) {
            setPhase({ kind: "error", error });
          }
        }
      })();
    }
  });

  const menus: WorkspaceMenu[] = [
    {
      label: "File",
      items: [
        { kind: "item", id: "copy-link", label: "Copy link", run: copyLink },
        { kind: "item", id: "open-capture", label: "Open capture…", run: () => pick(false) },
        ...(runtime.mode === "local" && runtime.local.role === "control"
          ? [
              {
                kind: "item" as const,
                id: "upload-capture",
                label: "Upload to microscope.dev…",
                run: () => {
                  if (served() === null) {
                    toast({
                      message: "Only a capture microscope web was started with can be uploaded",
                      tone: "err",
                    });
                  } else {
                    setUploading(true);
                  }
                },
              },
            ]
          : []),
      ],
    },
    { label: "View", items: dock.viewItems() },
    {
      label: "Profile",
      items: [
        {
          kind: "item",
          id: "diff",
          label: "Compare with…",
          run: () => {
            if (remote()) {
              toast({
                message:
                  "This capture stays on microscope.dev, so it cannot be compared in the browser",
                tone: "err",
              });
            } else if (phase().kind === "open") {
              pick(true);
            } else {
              toast({ message: "Open a capture first", tone: "err" });
            }
          },
        },
      ],
    },
  ];
  useWorkspaceChrome({ menus });

  const onDrop = (event: DragEvent) => {
    event.preventDefault();
    setOver(false);
    const files = [...(event.dataTransfer?.files ?? [])];
    if (files.length > 0) {
      openFiles(files, false);
    }
  };

  return (
    <div
      class={styles.workspace}
      data-engine={ready()}
      onDragOver={(event) => {
        event.preventDefault();
        setOver(true);
      }}
      onDragLeave={() => setOver(false)}
      onDrop={onDrop}
    >
      <h1 class="visually-hidden">{props.title}</h1>
      <input
        ref={(element) => {
          picker = element;
        }}
        type="file"
        accept=".usprof"
        multiple
        class="visually-hidden"
        aria-label="Choose capture files"
        tabindex="-1"
        onChange={(event) => {
          const files = [...(event.currentTarget.files ?? [])];
          openFiles(files, pickingBase);
          pickingBase = false;
          event.currentTarget.value = "";
        }}
      />
      <Show when={ready() === "failed"}>
        <ErrorState
          title="The capture engine did not load"
          error="Check the connection to the server that served this page, then reload it."
        />
      </Show>
      <Show when={phase().kind === "empty" && ready() !== "failed"}>
        <div class={styles.drop} data-over={over() ? "" : undefined}>
          <p class={styles.dropTitle}>Drop a .usprof capture here</p>
          <p>Drop two to compare them. Captures open in this browser and are never uploaded.</p>
          <Button variant="primary" onClick={() => pick(false)}>
            Choose files…
          </Button>
        </div>
      </Show>
      <Show when={inPhase("opening")()}>
        {(opening) => <LoadingState label={`Opening ${opening().names.join(" and ")}…`} />}
      </Show>
      <Show when={inPhase("error")()}>
        {(failed) => {
          const error = failed().error;
          return (
            <div class={styles.body}>
              <ErrorState
                title={
                  error instanceof OpenError
                    ? `Could not open ${error.capture}`
                    : "Could not open the capture"
                }
                error={error}
              />
              <div class={styles.drop} data-over={over() ? "" : undefined}>
                <p>Drop another capture, or</p>
                <Button onClick={() => pick(false)}>Choose files…</Button>
              </div>
            </div>
          );
        }}
      </Show>
      <Show when={session()}>{(shown) => <ScopeBar session={shown()} remote={remote()} />}</Show>
      <Show when={served() !== null && runtime.mode === "local" ? runtime.local : null}>
        {(local) => (
          <UploadDialog
            open={uploading()}
            onClose={() => setUploading(false)}
            index={served() ?? 0}
            name={local().captures[served() ?? 0] ?? "capture"}
          />
        )}
      </Show>
      <Show when={session()}>
        <DockView dock={dock} label={`${props.title} panes`} />
      </Show>
    </div>
  );
}

/** The captures shown and every filter on them; each filter is one click to remove. */
function ScopeBar(props: { session: Session; remote: string | null }) {
  const session = untrack(() => props.session);
  const query = session.query;
  const summary = () => session.shown().capture.summary;
  return (
    <div class={styles.bar} role="group" aria-label="Capture scope">
      <p class={styles.captures}>
        <Show when={session.base}>
          {(base) => (
            <>
              <span class={styles.captureName}>{base().name}</span>
              <span class={styles.muted}>→</span>
            </>
          )}
        </Show>
        <span class={styles.captureName}>{session.head.name}</span>
        <span class={styles.muted}>
          {summary().samples.toLocaleString("en-US")} samples,{" "}
          {formatWeight(summary().weight, summary().unit)}
        </span>
        <Show when={props.remote}>
          {(why) => (
            <span class={styles.muted} title={why()} data-answered-by="server">
              on microscope.dev
            </span>
          )}
        </Show>
      </p>
      <Show when={session.base}>
        <label class={styles.field}>
          Show
          <select
            value={query().show}
            onChange={(event) =>
              session.set({ show: event.currentTarget.value as "diff" | "head" | "base", fg: "" })
            }
          >
            <option value="diff">Difference</option>
            <option value="head">{session.head.name} only</option>
            <option value="base">{session.base?.name} only</option>
          </select>
        </label>
      </Show>
      <label class={styles.field}>
        Group by
        <select
          value={query().g}
          onChange={(event) =>
            session.set({ g: event.currentTarget.value as (typeof GRANULARITIES)[number], fg: "" })
          }
        >
          <option value="function">Function</option>
          <option value="line">Line</option>
          <option value="address">Address</option>
          <option value="physical">Function, not inlined</option>
        </select>
      </label>
      <label class={styles.field}>
        <span class="visually-hidden">Search functions</span>
        <input
          type="search"
          placeholder="Search functions"
          value={query().q}
          onInput={(event) => session.set({ q: event.currentTarget.value }, { replace: true })}
        />
      </label>
      <div class={styles.chips}>
        <Show when={query().range}>
          {(range) => (
            <FilterChip
              name="time"
              value={`${formatWeight(range().start, "nanoseconds")}–${formatWeight(range().end, "nanoseconds")}`}
              onRemove={() => session.set({ range: null })}
            />
          )}
        </Show>
        <For each={transformsOf(query().tf)}>
          {(transform, index) => (
            <FilterChip
              name={describeTransform(transform)}
              value={transform.name}
              onRemove={() =>
                session.set({ tf: query().tf.filter((_, at) => at !== index()), fg: "" })
              }
            />
          )}
        </For>
      </div>
    </div>
  );
}

/** /app/profiler/local: the captures microscope web was given, or ones dropped on the page. */
export function LocalProfiler() {
  const dropped = takeHandedOff();
  return (
    <CaptureWorkspace
      title="Local capture"
      origin={
        dropped.length > 0
          ? { kind: "inputs", inputs: () => Promise.resolve(fileInputs(dropped)) }
          : { kind: "local" }
      }
    />
  );
}

/** /app/profiler/captures/:id: a capture uploaded to the cloud. */
export function CloudCapture(props: { id: string }) {
  return (
    <CaptureWorkspace title={`Capture ${props.id}`} origin={{ kind: "cloud", id: props.id }} />
  );
}
