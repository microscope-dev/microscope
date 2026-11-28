import type { Kinds } from "./kinds";
import type { Layout } from "./layout";
import { type Loaded, loadLayout, saveLayout } from "./saved";
import { workbench } from "./store";

export type LayoutSlot = "debug" | "fleet" | "capture";

const NAMED = "microscope-layouts";

function slotKey(slot: LayoutSlot): string {
  return `microscope-layout-${slot}`;
}

export function lastLayout(kinds: Kinds<string>, slot: LayoutSlot = "debug"): Loaded | null {
  const text = get(slotKey(slot));
  return text === null ? null : known(loadLayout(text), kinds);
}

export function keepSaving(slot: LayoutSlot = "debug"): () => void {
  return workbench.subscribe((state, previous) => {
    if (state.layout !== previous.layout) {
      set(slotKey(slot), saveLayout(state.layout));
    }
  });
}

export function layoutNames(): string[] {
  return Object.keys(named());
}

export function saveNamed(name: string, layout: Layout): void {
  set(NAMED, JSON.stringify({ ...named(), [name]: saveLayout(layout) }));
}

export function loadNamed(name: string, kinds: Kinds<string>): Loaded {
  const text = named()[name];
  return text === undefined
    ? { ok: false, why: `no layout is named ${name}` }
    : known(loadLayout(text), kinds);
}

export function deleteNamed(name: string): void {
  const { [name]: _, ...rest } = named();
  set(NAMED, JSON.stringify(rest));
}

function known(loaded: Loaded, kinds: Kinds<string>): Loaded {
  if (!loaded.ok) {
    return loaded;
  }
  const unknown = Object.values(loaded.layout.panes).find((pane) => !kinds.has(pane.kind));
  return unknown ? { ok: false, why: `this page has no ${unknown.kind} pane` } : loaded;
}

function named(): Record<string, string> {
  try {
    const value: unknown = JSON.parse(get(NAMED) ?? "{}");
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
      return {};
    }
    return Object.fromEntries(
      Object.entries(value).filter(
        (entry): entry is [string, string] => typeof entry[1] === "string",
      ),
    );
  } catch {
    return {};
  }
}

function get(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function set(key: string, value: string): void {
  try {
    localStorage.setItem(key, value);
  } catch {}
}
