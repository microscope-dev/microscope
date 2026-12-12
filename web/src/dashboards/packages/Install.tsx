import { createMemo, createSignal, For, onCleanup, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { type Dashboard, markOf, type Panel } from "../model";
import { approve, exampleJson, latencyBudget, packageDigest } from "./index";

import styles from "../board.module.css";

const filename = "microscope-view.json";

async function read(file: File) {
  if (file.size > 64 * 1024) throw new Error(`${filename} exceeds 64 KiB`);
  return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
    await file.arrayBuffer(),
  );
}

// The result schema is checked again by prepare before passing any rows to the worker.
function candidate({ view, sql }: Panel) {
  if (!sql) return false;
  if (markOf(view) === latencyBudget.id || markOf(view) === "latency") return true;
  const fields = typeof view === "string" ? undefined : view.fields;
  return (
    (fields?.value ? fields.value === "ms" : /\bms\b/u.test(sql)) &&
    (Boolean(fields?.time) || /\b(?:ts|t|timestamp|time)\b/iu.test(sql))
  );
}

export function Install(props: {
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  local: boolean;
}) {
  const panels = createMemo(() => props.dashboard.panels.filter((p) => candidate(p)));
  const [preview, show] = createSignal<{ bytes: string; digest: string }>();
  const [error, fail] = createSignal("");
  const [status, report] = createSignal("");
  const [pending, setPending] = createSignal(false);
  const [watching, watch] = createSignal("");
  let timer: number | undefined;
  let generation = 0;

  function reset() {
    clearTimeout(timer);
    generation++;
    watch("");
    show();
    fail("");
    report("");
  }
  onCleanup(() => {
    generation++;
    clearTimeout(timer);
  });

  async function inspect(load: () => Promise<string>, token: number) {
    try {
      const bytes = await load();
      if (token !== generation || preview()?.bytes === bytes) return;
      show();
      const digest = await packageDigest(bytes);
      if (token !== generation) return;
      report("");
      show({ bytes, digest });
      fail(
        bytes === exampleJson ? "" : "This file differs from the reviewed example. It cannot run.",
      );
    } catch (e) {
      if (token !== generation) return;
      report("");
      show();
      fail(String(e));
    }
  }

  const picker = (
    window as Window & { showDirectoryPicker?: () => Promise<FileSystemDirectoryHandle> }
  ).showDirectoryPicker;
  async function directory() {
    reset();
    const token = generation;
    try {
      const dir = await picker?.call(window);
      if (!dir || token !== generation) return;
      watch(dir.name);
      const refresh = async () => {
        if (token !== generation || !props.local) return;
        await inspect(async () => read(await (await dir.getFileHandle(filename)).getFile()), token);
        if (token === generation) timer = window.setTimeout(refresh, 1500);
      };
      await refresh();
    } catch (e) {
      if (token === generation && !(e instanceof DOMException && e.name === "AbortError"))
        fail(String(e));
    }
  }

  function snapshot(files: FileList | null) {
    reset();
    const file = Array.from(files ?? []).find(
      (f) => f.webkitRelativePath.split("/").length === 2 && f.name === filename,
    );
    if (file) void inspect(() => read(file), generation);
    else fail(`Select a directory containing ${filename} at its root.`);
  }

  async function install(panel: Panel) {
    const reviewed = preview();
    const token = generation;
    if (!reviewed || reviewed.bytes !== exampleJson || pending()) return;
    setPending(true);
    try {
      await approve(reviewed.bytes, reviewed.digest);
      if (token !== generation || reviewed !== preview() || !props.dashboard.panels.includes(panel))
        return;
      const prior = typeof panel.view === "string" ? undefined : panel.view;
      const view = {
        mark: latencyBudget.id,
        digest: reviewed.digest,
        above: typeof prior?.above === "number" ? prior.above : 200,
        ...(prior?.fields ? { fields: prior.fields } : {}),
      };
      props.change({
        ...props.dashboard,
        panels: props.dashboard.panels.map((p) => (p === panel ? { ...p, view } : p)),
      });
      report(`Approved for this page and applied to ${panel.title}.`);
    } catch (e) {
      fail(String(e));
    } finally {
      setPending(false);
    }
  }

  return (
    <details
      class={styles.card}
      onToggle={(e) => {
        if (!e.currentTarget.open) reset();
      }}
    >
      <summary>Install a view</summary>
      <p>
        Only the reviewed latency budget example can run. Approval lasts until reload and covers
        this digest only.
      </p>
      <div class={styles.bar}>
        <Button
          onClick={() => {
            reset();
            void inspect(() => Promise.resolve(exampleJson), generation);
          }}
        >
          Preview latency budget
        </Button>
        <Show when={props.local}>
          <a
            href={`data:application/json;charset=utf-8,${encodeURIComponent(exampleJson)}`}
            download={filename}
          >
            Download {filename}
          </a>
          <Show
            when={picker}
            fallback={
              <label>
                Choose view directory (select again to refresh){" "}
                <input
                  type="file"
                  webkitdirectory
                  onChange={(e) => {
                    snapshot(e.currentTarget.files);
                    e.currentTarget.value = "";
                  }}
                />
              </label>
            }
          >
            <Button onClick={() => void directory()}>Choose view directory</Button>
          </Show>
          <Show when={watching()}>
            Watching {watching()}/{filename} <Button onClick={reset}>Stop watching</Button>
          </Show>
        </Show>
      </div>
      <Show when={preview()}>
        {(item) => (
          <>
            <code>{item().digest}</code>
            <Show when={item().bytes === exampleJson}>
              <p>
                {latencyBudget.id} · API 1 · Highlights values above the budget (default 200 ms).
                Requires time and a numeric value in ms.
              </p>
              <details>
                <summary>Review source</summary>
                <pre style={{ "white-space": "pre-wrap" }}>{latencyBudget.source}</pre>
              </details>
              <div class={styles.bar}>
                <For
                  each={panels()}
                  fallback={
                    <p>
                      No matching panel. Select a timestamp and alias the millisecond value as ms.
                    </p>
                  }
                >
                  {(panel) => (
                    <Button disabled={pending()} onClick={() => void install(panel)}>
                      Approve and use on {panel.title}
                    </Button>
                  )}
                </For>
              </div>
            </Show>
          </>
        )}
      </Show>
      <Show when={error()}>
        <p role="alert">{error()}</p>
      </Show>
      <Show when={status()}>
        <p role="status">{status()}</p>
      </Show>
    </details>
  );
}
