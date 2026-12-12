import { createEffect, createSignal, For, Show } from "solid-js";

import { ApiError, getJson, isRecord } from "../../api";
import { Button } from "../../ui/Button";
import { bundled, marks, type PluginFile, refresh } from "./index";

import styles from "../board.module.css";

interface Directory {
  name: string;
  values(): AsyncIterable<FileSystemFileHandle | FileSystemDirectoryHandle>;
}

async function repository(signal: AbortSignal): Promise<PluginFile[]> {
  const files = await getJson("/api/visualizers", { signal, cache: "no-store" }).catch(
    (e: unknown) => {
      if (e instanceof ApiError && e.status === 404) return [];
      throw e;
    },
  );
  if (
    !Array.isArray(files) ||
    !files.every(
      (file: unknown) =>
        isRecord(file) && typeof file.name === "string" && typeof file.source === "string",
    )
  )
    throw new Error("Invalid /api/visualizers response");
  return files;
}

async function directory(dir: Directory, signal: AbortSignal) {
  const files: PluginFile[] = [];
  let remaining = 4 * 1024 * 1024;
  for await (const entry of dir.values()) {
    signal.throwIfAborted();
    if (entry.kind !== "file" || !entry.name.endsWith(".js")) continue;
    const file = await entry.getFile();
    if (file.size > 256 * 1024) continue;
    remaining -= file.size;
    if (remaining < 0) throw new Error("Visualizer directory exceeds 4 MiB");
    const source = await file.text();
    if (source.startsWith("// microscope:")) files.push({ name: entry.name.slice(0, -3), source });
  }
  return files;
}

export function Catalog(props: { local?: boolean }) {
  const picker = (window as Window & { showDirectoryPicker?: () => Promise<Directory> })
    .showDirectoryPicker;
  const [dir, watch] = createSignal<Directory>();
  const [error, fail] = createSignal("");
  const [example, choose] = createSignal("latency");
  const source = () => bundled.get(example())?.source ?? "";
  async function selectDirectory() {
    try {
      watch(await picker?.call(window));
    } catch (e) {
      if (!(e instanceof DOMException && e.name === "AbortError")) fail(String(e));
    }
  }
  createEffect(dir, (selected) => {
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    async function read() {
      try {
        const files = selected
          ? await directory(selected, signal)
          : props.local
            ? await repository(signal)
            : [];
        if (!signal.aborted) fail(refresh(files).join("\n"));
      } catch (e) {
        if (!signal.aborted) fail(String(e));
      }
      if (!signal.aborted && (selected || props.local)) timer = window.setTimeout(read, 1500);
    }
    void read();
    return () => {
      controller.abort();
      clearTimeout(timer);
      refresh([]);
    };
  });

  return (
    <details class={styles.card}>
      <summary>
        Visualizers · {marks().length - bundled.size} custom{error() && " · error"}
      </summary>
      <p>
        Save a JavaScript file in the watched directory. Select its ID under Edit panel → View.
        Changes reload automatically.
      </p>
      <div class={styles.bar}>
        <Show
          when={picker}
          fallback={
            !props.local && "Live folder access requires a browser with directory picker support."
          }
        >
          <Button onClick={selectDirectory}>Choose visualizer directory</Button>
        </Show>
        <Show when={dir()} fallback={props.local && "Watching .microscope/views"}>
          Watching {dir()?.name} <Button onClick={() => watch()}>Stop watching</Button>
        </Show>
        <For each={marks().filter((id) => !bundled.has(id))}>{(id) => <code>{id}</code>}</For>
      </div>
      <Show when={error()}>
        <pre role="alert">{error()}</pre>
      </Show>
      <div class={styles.bar}>
        <label>
          Built-in example{" "}
          <select value={example()} onChange={(e) => choose(e.currentTarget.value)}>
            <For each={[...bundled.keys()]}>{(id) => <option value={id}>{id}</option>}</For>
          </select>
        </label>
        <a
          href={`data:text/javascript;charset=utf-8,${encodeURIComponent(source())}`}
          download={`${example()}.js`}
        >
          Download {example()}.js
        </a>
      </div>
      <details>
        <summary>View source</summary>
        <pre style={{ "white-space": "pre-wrap" }}>{source()}</pre>
      </details>
    </details>
  );
}
