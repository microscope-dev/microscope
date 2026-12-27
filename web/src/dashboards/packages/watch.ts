import { createContext, createEffect, createMemo, createSignal, useContext } from "solid-js";

import { ApiError, getJson, isRecord } from "../../api";
import type { refresh, WasmPluginFile } from "./index";

interface Directory {
  name: string;
  values(): AsyncIterable<FileSystemFileHandle | FileSystemDirectoryHandle>;
}

const SECTION_NAME = "microscope.visualizers";
const MAX_MODULE_BYTES = 4 * 1024 * 1024;
const MAX_DIR_BYTES = 32 * 1024 * 1024;

function fromBase64(text: string): Uint8Array {
  const binary = atob(text);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.codePointAt(i) ?? 0;
  }
  return bytes;
}

async function repository(signal: AbortSignal): Promise<WasmPluginFile[]> {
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
        isRecord(file) &&
        typeof file.file === "string" &&
        typeof file.digest === "string" &&
        typeof file.wasm === "string",
    )
  ) {
    throw new Error("Invalid /api/visualizers response");
  }
  return files.map((file) => ({
    file: file.file as string,
    digest: file.digest as string,
    wasm: fromBase64(file.wasm as string),
  }));
}

async function directory(dir: Directory | File[], signal: AbortSignal): Promise<WasmPluginFile[]> {
  const files: WasmPluginFile[] = [];
  let remaining = MAX_DIR_BYTES;
  for await (const entry of dir.values()) {
    signal.throwIfAborted();
    if (!entry.name.endsWith(".wasm")) continue;
    const file =
      entry instanceof File ? entry : entry.kind === "file" ? await entry.getFile() : null;
    if (!file) continue;
    if (file.size === 0 || file.size > MAX_MODULE_BYTES) continue;
    remaining -= file.size;
    if (remaining < 0) throw new Error("Visualizer directory exceeds 32 MiB");
    const wasm = new Uint8Array(await file.arrayBuffer());
    // Skip non-visualizer Wasm files (such as view kernels) silently.
    try {
      const module = new WebAssembly.Module(wasm);
      if (WebAssembly.Module.customSections(module, SECTION_NAME).length === 0) continue;
    } catch {
      // Let refresh() report invalid Wasm modules if they aren't valid Wasm at all.
    }
    files.push({ file: entry.name, wasm });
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
        publish ??= (await import("./index")).refresh;
        if (signal.aborted || !selected) return;
        const files =
          selected === "repository" ? await repository(signal) : await directory(selected, signal);
        if (!signal.aborted) {
          const errors = publish(files);
          if (selected !== "repository" && files.length === 0) {
            errors.push(
              `No WebAssembly visualizers found. Choose .wasm files with a ${SECTION_NAME} section.`,
            );
          }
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
