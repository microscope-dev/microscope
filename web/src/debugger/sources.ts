import { isRecord } from "../api";
import type { Source } from "./sessionTypes";

export interface LoadedSource extends Source {
  path: string;
  name: string;
  origin?: string;
  deemphasized: boolean;
}

export interface LabeledSource {
  source: LoadedSource;
  label: string;
}

const baseName = (path: string) => path.split("/").at(-1) ?? path;

function parseLoadedSource(value: unknown): LoadedSource | null {
  if (!isRecord(value) || typeof value.path !== "string" || value.path === "") {
    return null;
  }
  const path = value.path;
  return {
    path,
    name: typeof value.name === "string" && value.name !== "" ? value.name : baseName(path),
    ...(typeof value.origin === "string" && value.origin !== "" ? { origin: value.origin } : {}),
    deemphasized: value.presentationHint === "deemphasize",
  };
}

export function parseLoadedSources(body: unknown): LoadedSource[] {
  const list = isRecord(body) && Array.isArray(body.sources) ? body.sources : [];
  const byPath = new Map<string, LoadedSource>();
  for (const raw of list) {
    const parsed = parseLoadedSource(raw);
    if (parsed) {
      byPath.set(parsed.path, parsed);
    }
  }
  return sortSources([...byPath.values()]);
}

function sourceRank(source: LoadedSource): number {
  if (!source.deemphasized) {
    return source.origin === "script" ? 0 : 1;
  }
  return source.origin === "node_modules" ? 2 : 3;
}

/** Program scripts first, then native program sources, then node_modules, then runtime sources. */
export function sortSources(sources: readonly LoadedSource[]): LoadedSource[] {
  return [...sources].toSorted((a, b) => {
    const rank = sourceRank(a) - sourceRank(b);
    return rank === 0 ? a.path.localeCompare(b.path) : rank;
  });
}

export interface LoadedSourceEvent {
  reason: string;
  source: unknown;
}

/** A launch can replay the entire loadedSources list as individual DAP events. */
export function mergeLoadedSources(
  current: readonly LoadedSource[],
  events: readonly LoadedSourceEvent[],
): readonly LoadedSource[] {
  const byPath = new Map(current.map((source) => [source.path, source]));
  let changed = false;
  for (const event of events) {
    const source = parseLoadedSource(event.source);
    if (!source) continue;
    if (event.reason === "removed") {
      if (byPath.delete(source.path)) changed = true;
    } else if (event.reason === "new" || event.reason === "changed") {
      const old = byPath.get(source.path);
      if (
        old?.name === source.name &&
        old.origin === source.origin &&
        old.deemphasized === source.deemphasized
      )
        continue;
      byPath.set(source.path, source);
      changed = true;
    }
  }
  return changed ? sortSources([...byPath.values()]) : current;
}

/** Longest directory prefix shared by all given paths (including trailing `/`), or `""`. */
function commonDirPrefix(paths: readonly string[]): string {
  if (paths.length === 0) {
    return "";
  }
  const split = paths.map((path) => path.split("/").slice(0, -1));
  let prefix = split[0] ?? [];
  for (const parts of split.slice(1)) {
    let shared = 0;
    while (shared < prefix.length && shared < parts.length && prefix[shared] === parts[shared]) {
      shared += 1;
    }
    prefix = prefix.slice(0, shared);
    if (prefix.length === 0) {
      break;
    }
  }
  if (prefix.length === 0 || (prefix.length === 1 && prefix[0] === "")) {
    return "";
  }
  return `${prefix.join("/")}/`;
}

function tailSegments(path: string, count: number): string {
  const parts = path.split("/").filter((part) => part !== "");
  return parts.length <= count ? path : parts.slice(-count).join("/");
}

/**
 * Formats source picker labels so files in subdirectories keep folder context and duplicate
 * basenames (such as many `mod.rs` files) are disambiguated with their parent directories.
 */
export function labelSources(
  sources: readonly LoadedSource[],
  allProgramSources: readonly LoadedSource[] = sources.filter((each) => !each.deemphasized),
): LabeledSource[] {
  const rootPrefix = commonDirPrefix(allProgramSources.map((each) => each.path));
  const initial = sources.map((source) => {
    if (rootPrefix !== "" && source.path.startsWith(rootPrefix)) {
      return { source, label: source.path.slice(rootPrefix.length), depth: 0 };
    }
    // Outside the program root (e.g. runtime / system headers): start with parent/file context.
    return { source, label: tailSegments(source.path, 2), depth: 2 };
  });

  // Disambiguate any colliding labels by adding more leading path segments.
  for (let pass = 0; pass < 8; pass += 1) {
    const counts = new Map<string, number>();
    for (const item of initial) {
      counts.set(item.label, (counts.get(item.label) ?? 0) + 1);
    }
    let changed = false;
    for (const item of initial) {
      if ((counts.get(item.label) ?? 0) > 1) {
        const nextDepth = Math.max(item.depth + 1, item.label.split("/").length + 1);
        const wider = tailSegments(item.source.path, nextDepth);
        if (wider !== item.label) {
          item.label = wider;
          item.depth = nextDepth;
          changed = true;
        }
      }
    }
    if (!changed) {
      break;
    }
  }

  return initial.map(({ source, label }) => ({ source, label }));
}
