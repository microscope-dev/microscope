import { createContext, createEffect, createMemo, createSignal, useContext } from "solid-js";

import { ApiError, getJson, isRecord } from "../../api";
import type { PluginFile, refresh } from "./index";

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

async function directory(dir: Directory | File[], signal: AbortSignal) {
  const files: PluginFile[] = [];
  let remaining = 4 * 1024 * 1024;
  for await (const entry of dir.values()) {
    signal.throwIfAborted();
    if (!entry.name.endsWith(".js")) continue;
    const file =
      entry instanceof File ? entry : entry.kind === "file" ? await entry.getFile() : null;
    if (!file) continue;
    if (file.size > 256 * 1024) continue;
    remaining -= file.size;
    if (remaining < 0) throw new Error("Visualizer directory exceeds 4 MiB");
    const source = await file.text();
    if (source.startsWith("// microscope:")) files.push({ name: entry.name.slice(0, -3), source });
  }
  return files;
}

export function createWatcher(localRepository: () => boolean, username: () => string | undefined) {
  const picker = (window as Window & { showDirectoryPicker?: () => Promise<Directory> })
    .showDirectoryPicker;
  const [dir, watch] = createSignal<Directory | File[]>();
  const [error, fail] = createSignal("");
  let generation = 0;
  function stop() {
    generation++;
    watch();
    fail("");
  }
  createEffect(username, () => stop);
  async function selectDirectory() {
    if (!picker) return;
    const current = ++generation;
    try {
      const folder = await picker.call(window);
      if (current === generation) watch(folder);
    } catch (e) {
      if (current === generation && !(e instanceof DOMException && e.name === "AbortError"))
        fail(String(e));
    }
  }
  const source = createMemo(() => dir() ?? (localRepository() ? ("repository" as const) : null));
  createEffect(source, (selected) => {
    if (!selected) return;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    let publish: typeof refresh | undefined;
    async function read() {
      try {
        // Keep the renderer bundle out of the shell until there's a source to watch.
        publish ??= (await import("./index")).refresh;
        if (signal.aborted || !selected) return;
        const files =
          selected === "repository" ? await repository(signal) : await directory(selected, signal);
        if (!signal.aborted) {
          const errors = publish(files);
          if (selected !== "repository" && files.length === 0)
            errors.push(
              "No visualizers found. Choose .js files under 256 KiB that start with // microscope:",
            );
          fail(errors.join("\n"));
        }
      } catch (e) {
        if (!signal.aborted) {
          publish?.([]);
          fail(String(e));
        }
      }
      if (!signal.aborted && !Array.isArray(selected)) timer = window.setTimeout(read, 1500);
    }
    void read();
    return () => {
      controller.abort();
      clearTimeout(timer);
      publish?.([]);
    };
  });

  return {
    source,
    error,
    stop,
    selectDirectory: picker ? selectDirectory : undefined,
    loadFiles: (files: File[]) => watch(files),
  };
}

export const WatcherContext = createContext<ReturnType<typeof createWatcher>>();
export function useWatcher() {
  const watcher = useContext(WatcherContext);
  if (!watcher) throw new Error("Missing visualizer watcher");
  return watcher;
}
