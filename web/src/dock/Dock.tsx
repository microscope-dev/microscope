import type { JSX } from "@solidjs/web";
import { createEffect, createMemo, createSignal, flush, For, Show, untrack } from "solid-js";

import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import type { MenuEntry } from "../ui/Menu";
import { EmptyState } from "../ui/States";
import { type FormFactor, useFormFactor } from "../ui/viewport";
import {
  activate,
  close,
  dock,
  type Direction,
  groupsOf,
  type Heading,
  type Layout,
  type LayoutNode,
  nudge,
  open,
  type PaneId,
  panesOf,
  parseLayout,
  type Path,
  type Rect,
  rectsOf,
  resize,
  type Zone,
} from "./layout";

import styles from "./Dock.module.css";

/** One pane a product offers its workspace. It renders with the workspace's context. */
export interface PaneDef<C> {
  id: PaneId;
  title: string;
  render: (context: C) => JSX.Element;
}

/**
 * The panes one product workspace can show. Docks take only a registry, so a pane shows only
 * where its own product listed it, and each layout is stored under its product's id.
 */
export interface PaneRegistry<C> {
  /** Names the stored layout: the product id, then the workspace name if it has several. */
  readonly key: string;
  readonly panes: readonly PaneDef<C>[];
}

export function definePanes<C>(
  scope: { product: { id: string }; workspace?: string },
  panes: readonly PaneDef<C>[],
): PaneRegistry<C> {
  const ids = new Set(panes.map((each) => each.id));
  if (ids.size !== panes.length) {
    throw new Error(`${scope.product.id} lists a pane twice`);
  }
  const key =
    scope.workspace === undefined ? scope.product.id : `${scope.product.id}-${scope.workspace}`;
  return Object.freeze({ key, panes: Object.freeze([...panes]) });
}

export interface PaneSpec {
  id: PaneId;
  title: string;
  render: () => JSX.Element;
  readonly description?: string;
  readonly temporary?: boolean;
}

export interface Preset {
  id: string;
  label: string;
  layout: Layout;
}

/** Optional document tabs live in one session, separate from a product's saved layout. */
export interface Documents {
  get: (id: PaneId) => PaneSpec | undefined;
  persist: (layout: Layout) => Layout;
  preset: (layout: Layout) => Layout;
  moved: (id: PaneId) => void;
  menu: (id: PaneId, event: MouseEvent) => void;
  drop: (path: string, target: PaneId, zone: Zone, before?: PaneId) => void;
}
export interface DockOptions<C> {
  documents?: Documents;
  panes: PaneRegistry<C>;
  /** Read when a pane renders, so it may be made after the dock. */
  context: () => C;
  /** The first preset is the default layout. Presets may only use the registry's panes. */
  presets: readonly Preset[];
  /**
   * Where the layout lives, such as the URL, so a shared link opens the same panes. Without
   * one, it is saved per workspace in local storage. read is tracked: a new value, such as
   * after Back, replaces the layout on screen.
   */
  store?: { read: () => Layout; write: (layout: Layout) => void };
}

const STORAGE_PREFIX = "microscope-dock:";

function load(workspace: string, known: ReadonlySet<PaneId>): Layout | undefined {
  try {
    const raw = localStorage.getItem(STORAGE_PREFIX + workspace);
    if (raw === null) {
      return undefined;
    }
    const stored = JSON.parse(raw) as { v?: unknown; layout?: unknown };
    if (stored.v !== 1) {
      return undefined;
    }
    // A stored null is a layout with every pane closed; anything unreadable is no layout.
    return stored.layout === null ? null : (parseLayout(stored.layout, known) ?? undefined);
  } catch {
    return undefined;
  }
}

function save(workspace: string, layout: Layout): void {
  try {
    localStorage.setItem(STORAGE_PREFIX + workspace, JSON.stringify({ v: 1, layout }));
  } catch {
    // Storage can be disabled; the layout lasts for this page only.
  }
}

/**
 * A workspace's pane layout: the split tree, which pane has focus, and the actions the View
 * menu and keyboard use. Every committed change is saved per workspace.
 */
export function createDock<C>(options: DockOptions<C>) {
  const registry = options.panes;
  const panes = registry.panes.map((each): PaneSpec => ({
    id: each.id,
    title: each.title,
    render: () => each.render(options.context()),
  }));
  const known = new Set(panes.map((each) => each.id));
  const presets = options.presets;
  for (const preset of presets) {
    const stray = panesOf(preset.layout).find((pane) => !known.has(pane));
    if (stray !== undefined) {
      throw new Error(`preset ${preset.id} names ${stray}, which ${registry.key} does not have`);
    }
  }
  const fallback = presets[0]?.layout ?? null;
  const store = options.store;
  const [layout, setLayout] = createSignal<Layout>(
    store ? untrack(() => store.read()) : (load(registry.key, known) ?? fallback),
  );
  // The pane the person last used; phones show it, and tablets show it on the left.
  const [focus, setFocus] = createSignal<PaneId | null>(null);
  const [second, setSecond] = createSignal<PaneId | null>(null);

  if (store) {
    createEffect(store.read, (next) => {
      setLayout(next);
    });
  }

  const commit = (next: Layout) => {
    setLayout(next);
    if (store) {
      store.write(next);
    } else {
      save(registry.key, options.documents ? options.documents.persist(next) : next);
    }
  };

  const applyPreset = (id: string) => {
    const preset = presets.find((each) => each.id === id);
    if (preset) {
      commit(options.documents ? options.documents.preset(preset.layout) : preset.layout);
      setFocus(null);
      setSecond(null);
    }
  };

  const show = (pane: PaneId) => {
    if (!known.has(pane)) {
      throw new Error(`${registry.key} has no pane ${pane}`);
    }
    commit(open(layout(), pane));
    setFocus(pane);
  };

  const viewItems = (): MenuEntry[] => [
    ...presets.map((preset): MenuEntry => ({
      kind: "item",
      id: `preset-${preset.id}`,
      label: `Layout: ${preset.label}`,
      run: () => applyPreset(preset.id),
    })),
    {
      kind: "item",
      id: "reset-layout",
      label: "Reset layout",
      run: () => applyPreset(presets[0]?.id ?? ""),
    },
    { kind: "separator", id: "panes" },
    ...panes.map((pane): MenuEntry => ({
      kind: "item",
      id: `show-${pane.id}`,
      label: `Show ${pane.title}`,
      run: () => show(pane.id),
    })),
  ];

  return {
    panes,
    get documents() {
      return options.documents;
    },
    presets,
    layout,
    setLayout,
    commit,
    focus,
    setFocus,
    second,
    setSecond,
    applyPreset,
    show,
    viewItems,
  };
}

export type Dock = ReturnType<typeof createDock<unknown>>;

interface HandleInfo {
  key: string;
  path: Path;
  index: number;
  dir: Direction;
  split: Rect;
  /** Where the boundary sits inside the split, as a fraction. */
  at: number;
  label: string;
}

function handlesOf(layout: Layout, title: (pane: PaneId) => string): HandleInfo[] {
  const out: HandleInfo[] = [];
  const name = (node: LayoutNode) =>
    groupsOf(node)
      .map((each) => title(each.active))
      .join(", ");
  const walk = (node: LayoutNode, rect: Rect, path: Path) => {
    if (node.kind === "group") {
      return;
    }
    let offset = 0;
    for (const [at, child] of node.children.entries()) {
      const size = node.sizes[at] ?? 0;
      const next = node.children[at + 1];
      walk(
        child,
        node.dir === "row"
          ? { x: rect.x + offset * rect.w, y: rect.y, w: size * rect.w, h: rect.h }
          : { x: rect.x, y: rect.y + offset * rect.h, w: rect.w, h: size * rect.h },
        [...path, at],
      );
      offset += size;
      if (next) {
        out.push({
          key: `${path.join(".")}:${at}`,
          path,
          index: at,
          dir: node.dir,
          split: rect,
          at: offset,
          label: `Resize ${name(child)} and ${name(next)}`,
        });
      }
    }
  };
  if (layout) {
    walk(layout, { x: 0, y: 0, w: 1, h: 1 }, []);
  }
  return out;
}

const pct = (value: number) => `${(value * 100).toFixed(4)}%`;

/** How far into a group, as a fraction of its size, an edge drop zone reaches. */
const EDGE_ZONE = 0.25;

function zoneAt(rect: Rect, x: number, y: number): Zone {
  const fx = (x - rect.x) / rect.w;
  const fy = (y - rect.y) / rect.h;
  const edges: [Zone, number][] = [
    ["left", fx],
    ["right", 1 - fx],
    ["top", fy],
    ["bottom", 1 - fy],
  ];
  const [zone, distance] = edges.reduce((best, each) => (each[1] < best[1] ? each : best));
  return distance < EDGE_ZONE ? zone : "center";
}

function zoneRect(rect: Rect, zone: Zone): Rect {
  switch (zone) {
    case "left":
      return { ...rect, w: rect.w / 2 };
    case "right":
      return { ...rect, x: rect.x + rect.w / 2, w: rect.w / 2 };
    case "top":
      return { ...rect, h: rect.h / 2 };
    case "bottom":
      return { ...rect, y: rect.y + rect.h / 2, h: rect.h / 2 };
    case "center":
      return rect;
  }
}

const HEADINGS: Record<string, Heading> = {
  ArrowLeft: "left",
  ArrowRight: "right",
  ArrowUp: "up",
  ArrowDown: "down",
};

interface Drag {
  pane: PaneId;
  pointer: number;
  startX: number;
  startY: number;
  moving: boolean;
  drop: { target: PaneId; zone: Zone; rect: Rect; before?: PaneId } | null;
}

const FULL: Rect = { x: 0, y: 0, w: 1, h: 1 };

interface StripProps {
  panes: readonly PaneId[];
  active: PaneId;
  tabId: (pane: PaneId) => string;
  onPick: (pane: PaneId) => void;
  /** Desktop tabs drag, close, and move with Alt+Shift+Arrow; tablet tabs only switch. */
  desktop: boolean;
}

/** Flushes Solid's queue so the DOM is current, then focuses an element by id. */
function focusAfter(elementId: string): void {
  flush();
  document.querySelector<HTMLElement>(`#${CSS.escape(elementId)}`)?.focus();
}

/**
 * Renders a dock. Desktop gets the full tiling layout with drag to dock and resize handles,
 * tablet gets two side-by-side panes, and phone shows one pane with a bottom switcher. Panes
 * render once and only move, so switching layouts never resets their state.
 */
export function DockView(props: { dock: Dock; label: string }): JSX.Element {
  const id = uniqueId("dock");
  const form = useFormFactor();
  const specs = props.dock.panes;
  const documents = props.dock.documents;
  const specOf = (pane: PaneId) => documents?.get(pane) ?? specs.find((each) => each.id === pane);
  const title = (pane: PaneId) => specOf(pane)?.title ?? pane;
  let area: HTMLDivElement | undefined;

  const layout = props.dock.layout;
  const groups = createMemo(() => rectsOf(layout()));
  const handles = createMemo(() => handlesOf(layout(), title));
  const openPanes = createMemo(() => panesOf(layout()));

  const primary = createMemo((): PaneId | null => {
    const chosen = props.dock.focus();
    return chosen !== null && openPanes().includes(chosen)
      ? chosen
      : (groups()[0]?.group.active ?? null);
  });
  const secondary = createMemo((): PaneId | null => {
    const first = primary();
    const chosen = props.dock.second();
    if (chosen !== null && chosen !== first && openPanes().includes(chosen)) {
      return chosen;
    }
    const actives = groups().map((each) => each.group.active);
    return (
      actives.find((each) => each !== first) ?? openPanes().find((each) => each !== first) ?? null
    );
  });

  /** Where each visible pane sits, and which tab strip labels it. */
  const placements = createMemo(() => {
    const out = new Map<PaneId, { rect: Rect; tab: string }>();
    const shape: FormFactor = form();
    if (shape === "desktop") {
      for (const { group, rect } of groups()) {
        out.set(group.active, { rect, tab: `${id}-tab-${group.active}` });
      }
    } else if (shape === "tablet") {
      const left = primary();
      const right = secondary();
      if (left !== null) {
        out.set(left, {
          rect: right === null ? FULL : { x: 0, y: 0, w: 0.5, h: 1 },
          tab: `${id}-s0-tab-${left}`,
        });
      }
      if (right !== null) {
        out.set(right, { rect: { x: 0.5, y: 0, w: 0.5, h: 1 }, tab: `${id}-s1-tab-${right}` });
      }
    } else {
      const only = primary();
      if (only !== null) {
        out.set(only, { rect: FULL, tab: `${id}-tab-${only}` });
      }
    }
    return out;
  });

  const paneElement = (pane: PaneId) =>
    document.querySelector<HTMLElement>(`#${CSS.escape(`${id}-pane-${pane}`)}`);

  createEffect(placements, (visible) => {
    requestAnimationFrame(() => {
      for (const { tab } of visible.values()) {
        document.querySelector(`#${tab}`)?.scrollIntoView({ block: "nearest", inline: "nearest" });
      }
    });
  });

  const select = (pane: PaneId) => {
    props.dock.commit(activate(layout(), pane));
    props.dock.setFocus(pane);
  };

  /** Applies a layout change and keeps the moved pane's tab focused. */
  const change = (next: Layout, pane: PaneId) => {
    documents?.moved(pane);
    props.dock.commit(next);
    props.dock.setFocus(pane);
    focusAfter(`${id}-tab-${pane}`);
  };

  const closePane = (pane: PaneId) => {
    const group = groups().find((each) => each.group.panes.includes(pane))?.group;
    const next = close(layout(), pane);
    props.dock.commit(next);
    const neighbor = group?.panes.find((each) => each !== pane) ?? panesOf(next)[0];
    if (neighbor !== undefined) {
      focusAfter(`${id}-tab-${neighbor}`);
    }
  };

  // F6 and Shift+F6 cycle focus through the visible panes, like most desktop tools.
  const onDockKey = (event: KeyboardEvent) => {
    if (event.key !== "F6") {
      return;
    }
    const visible = [...placements().keys()];
    if (visible.length === 0) {
      return;
    }
    event.preventDefault();
    const inside = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>(
      "[data-pane]",
    );
    const at = inside ? visible.indexOf(inside.dataset.pane ?? "") : -1;
    const step = event.shiftKey ? -1 : 1;
    const next = at === -1 ? (event.shiftKey ? visible.length - 1 : 0) : at + step;
    const pane = visible[(next + visible.length) % visible.length];
    if (pane !== undefined) {
      props.dock.setFocus(pane);
      paneElement(pane)?.focus();
    }
  };

  const onTabKey = (event: KeyboardEvent, strip: StripProps, pane: PaneId) => {
    const heading = HEADINGS[event.key];
    if (strip.desktop && heading && event.altKey && event.shiftKey) {
      // Alt+Shift+Arrow moves the pane to its neighbor that way, or splits it out at the edge.
      event.preventDefault();
      change(nudge(layout(), pane, heading), pane);
      return;
    }
    if (strip.desktop && event.key === "Delete") {
      event.preventDefault();
      closePane(pane);
      return;
    }
    const { panes } = strip;
    const at = panes.indexOf(pane);
    let next: number | null = null;
    if (event.key === "ArrowRight") {
      next = (at + 1) % panes.length;
    } else if (event.key === "ArrowLeft") {
      next = (at - 1 + panes.length) % panes.length;
    } else if (event.key === "Home") {
      next = 0;
    } else if (event.key === "End") {
      next = panes.length - 1;
    }
    const target = next === null ? undefined : panes[next];
    if (target !== undefined) {
      event.preventDefault();
      strip.onPick(target);
      focusAfter(strip.tabId(target));
    }
  };

  // Drag to dock. Pointer events, not HTML drag and drop, so touch pens and tests behave the same.
  const [drag, setDrag] = createSignal<Drag | null>(null);
  let dragging: Drag | null = null;

  const pointIn = (event: MouseEvent) => {
    const box = area?.getBoundingClientRect();
    if (!box || box.width === 0 || box.height === 0) {
      return null;
    }
    return { x: (event.clientX - box.left) / box.width, y: (event.clientY - box.top) / box.height };
  };

  const onTabPointerDown = (event: PointerEvent, pane: PaneId) => {
    if (event.button === 1) {
      // Suppress autoscroll on press. Close only after a completed middle-click.
      event.preventDefault();
      return;
    }
    if (event.button !== 0 || (event.target as Element).closest("[data-close]")) {
      return;
    }
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    dragging = {
      pane,
      pointer: event.pointerId,
      startX: event.clientX,
      startY: event.clientY,
      moving: false,
      drop: null,
    };
  };

  const onTabPointerMove = (event: PointerEvent) => {
    if (!dragging || event.pointerId !== dragging.pointer) {
      return;
    }
    if (!dragging.moving) {
      const moved = Math.hypot(event.clientX - dragging.startX, event.clientY - dragging.startY);
      if (moved < 5) {
        return;
      }
      dragging.moving = true;
    }
    dragging.drop = dropAt(event, dragging.pane);
    setDrag({ ...dragging });
  };
  const [external, setExternal] = createSignal<Drag["drop"]>(null);
  const preview = () => drag()?.drop ?? external();
  const dropAt = (event: MouseEvent, moving?: PaneId): Drag["drop"] => {
    const point = pointIn(event);
    const over = point
      ? groups().find(
          ({ rect }) =>
            point.x >= rect.x &&
            point.x < rect.x + rect.w &&
            point.y >= rect.y &&
            point.y < rect.y + rect.h,
        )
      : undefined;
    if (point && over) {
      const box = area?.getBoundingClientRect();
      const targets = over.group.panes.filter((p) => p !== moving);
      const tabs = targets.flatMap((p) => {
        const el = document.querySelector("#" + CSS.escape(id + "-tab-" + p));
        return el ? [{ p, rect: el.getBoundingClientRect() }] : [];
      });
      const last = tabs.at(-1);
      if (box && last && event.clientY <= last.rect.bottom) {
        const before = tabs.find((t) => event.clientX < t.rect.left + t.rect.width / 2);
        const x = (before?.rect.left ?? last.rect.right) - box.left;
        return {
          target: last.p,
          zone: "center",
          ...(before ? { before: before.p } : {}),
          rect: {
            x: x / box.width,
            y: over.rect.y,
            w: 3 / box.width,
            h: last.rect.height / box.height,
          },
        };
      }
      const zone = zoneAt(over.rect, point.x, point.y);
      return { target: over.group.active, zone, rect: zoneRect(over.rect, zone) };
    }
    return null;
  };

  const endDrag = (event: PointerEvent, apply: boolean) => {
    if (!dragging || event.pointerId !== dragging.pointer) {
      return;
    }
    const done = dragging;
    dragging = null;
    setDrag(null);
    if (apply && done.moving && done.drop) {
      change(
        dock(layout(), done.pane, done.drop.target, done.drop.zone, done.drop.before),
        done.pane,
      );
    }
  };

  const onDragKey = (event: KeyboardEvent) => {
    if (event.key === "Escape" && dragging) {
      dragging = null;
      setDrag(null);
    }
  };

  // Resize handles. The tree only changes sizes, so panes stay mounted while dragging.
  let resizing: { start: Layout; handle: HandleInfo; from: number; px: number } | null = null;

  const onHandleDown = (event: PointerEvent, handle: HandleInfo) => {
    const box = area?.getBoundingClientRect();
    if (event.button !== 0 || !box) {
      return;
    }
    event.preventDefault();
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    const row = handle.dir === "row";
    resizing = {
      start: layout(),
      handle,
      from: row ? event.clientX : event.clientY,
      px: row ? handle.split.w * box.width : handle.split.h * box.height,
    };
  };

  const onHandleMove = (event: PointerEvent) => {
    if (!resizing || resizing.px <= 0) {
      return;
    }
    const now = resizing.handle.dir === "row" ? event.clientX : event.clientY;
    const delta = (now - resizing.from) / resizing.px;
    props.dock.setLayout(
      resize(resizing.start, resizing.handle.path, resizing.handle.index, delta),
    );
  };

  const onHandleUp = () => {
    if (resizing) {
      resizing = null;
      props.dock.commit(layout());
    }
  };

  const onHandleKey = (event: KeyboardEvent, handle: HandleInfo) => {
    const back = handle.dir === "row" ? "ArrowLeft" : "ArrowUp";
    const forward = handle.dir === "row" ? "ArrowRight" : "ArrowDown";
    const step = event.shiftKey ? 0.1 : 0.02;
    if (event.key !== back && event.key !== forward) {
      return;
    }
    event.preventDefault();
    props.dock.commit(
      resize(layout(), handle.path, handle.index, event.key === back ? -step : step),
    );
  };

  // A component rather than a helper call, so resizing, which changes only a group's rect,
  // updates the frame's style and leaves the tabs' DOM alone.
  const TabStrip = (strip: StripProps) => (
    <div role="tablist" aria-label="Panes" class={styles.strip}>
      <For each={strip.panes}>
        {(pane) => (
          <button
            type="button"
            role="tab"
            id={strip.tabId(pane)}
            aria-selected={aria(pane === strip.active)}
            aria-controls={`${id}-pane-${pane}`}
            tabindex={pane === strip.active ? 0 : -1}
            class={styles.tab}
            title={specOf(pane)?.description}
            aria-label={
              specOf(pane)?.description
                ? title(pane) + " — " + specOf(pane)?.description
                : undefined
            }
            style={{ "font-style": specOf(pane)?.temporary ? "italic" : undefined }}
            onDblClick={() => documents?.moved(pane)}
            onContextMenu={(event) => documents?.menu(pane, event)}
            data-dragging={drag()?.pane === pane && drag()?.moving ? "" : undefined}
            onClick={(event) => {
              if ((event.target as Element).closest("[data-close]")) {
                closePane(pane);
              } else {
                strip.onPick(pane);
              }
            }}
            onAuxClick={(event) => {
              if (strip.desktop && event.button === 1) {
                event.preventDefault();
                closePane(pane);
              }
            }}
            onKeyDown={(event) => onTabKey(event, strip, pane)}
            onPointerDown={(event) => (strip.desktop ? onTabPointerDown(event, pane) : undefined)}
            onPointerMove={onTabPointerMove}
            onPointerUp={(event) => endDrag(event, true)}
            onPointerCancel={(event) => endDrag(event, false)}
          >
            <span class={styles.tabLabel}>{title(pane)}</span>
            <Show when={strip.desktop}>
              <span
                data-close
                aria-hidden="true"
                class={styles.close}
                title="Close (Delete or middle-click)"
              >
                ×
              </span>
            </Show>
          </button>
        )}
      </For>
    </div>
  );

  const pickTablet = (slot: 0 | 1, pane: PaneId) => {
    const left = primary();
    const right = secondary();
    if (slot === 0) {
      props.dock.setFocus(pane);
      if (pane === right) {
        props.dock.setSecond(left);
      }
    } else {
      props.dock.setSecond(pane);
      if (pane === left) {
        props.dock.setFocus(right);
      }
    }
    props.dock.commit(activate(layout(), pane));
  };

  return (
    <section
      ref={(element) => {
        // F6 and Escape work from anywhere in the dock, so they listen on the whole region.
        element.addEventListener("keydown", (event) => {
          onDockKey(event);
          onDragKey(event);
        });
      }}
      class={styles.dock}
      data-form={form()}
      aria-label={props.label}
    >
      <div
        class={styles.area}
        onDragOver={(e) => {
          if (documents && e.dataTransfer?.types.includes("application/x-microscope-source")) {
            e.preventDefault();
            setExternal(dropAt(e));
          }
        }}
        onDragLeave={(e) => {
          if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setExternal(null);
        }}
        onDrop={(e) => {
          setExternal(null);
          const path = e.dataTransfer?.getData("application/x-microscope-source");
          const to = dropAt(e);
          if (path && to && documents) {
            e.preventDefault();
            documents.drop(path, to.target, to.zone, to.before);
          }
        }}
        ref={(element) => {
          area = element;
        }}
      >
        <Show
          when={openPanes().length > 0}
          fallback={
            <div class={styles.empty}>
              <EmptyState title="Every pane is closed">
                <Button
                  variant="primary"
                  onClick={() => props.dock.applyPreset(props.dock.presets[0]?.id ?? "")}
                >
                  Reset layout
                </Button>
              </EmptyState>
            </div>
          }
        >
          <Show when={form() === "desktop"}>
            <For each={groups()} keyed={(placed) => placed.group.panes[0]}>
              {(placed) => (
                <div
                  class={styles.frame}
                  style={{
                    left: pct(placed().rect.x),
                    top: pct(placed().rect.y),
                    width: pct(placed().rect.w),
                    height: pct(placed().rect.h),
                  }}
                >
                  <TabStrip
                    panes={placed().group.panes}
                    active={placed().group.active}
                    tabId={(pane) => `${id}-tab-${pane}`}
                    onPick={select}
                    desktop
                  />
                </div>
              )}
            </For>
            <For each={handles()} keyed={(handle) => handle.key}>
              {(handle) => (
                <div
                  role="separator"
                  tabindex="0"
                  aria-label={handle().label}
                  aria-orientation={handle().dir === "row" ? "vertical" : "horizontal"}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={Math.round(handle().at * 100)}
                  class={styles.handle}
                  data-dir={handle().dir}
                  style={
                    handle().dir === "row"
                      ? {
                          left: pct(handle().split.x + handle().at * handle().split.w),
                          top: pct(handle().split.y),
                          height: pct(handle().split.h),
                        }
                      : {
                          top: pct(handle().split.y + handle().at * handle().split.h),
                          left: pct(handle().split.x),
                          width: pct(handle().split.w),
                        }
                  }
                  onPointerDown={(event) => onHandleDown(event, handle())}
                  onPointerMove={onHandleMove}
                  onPointerUp={onHandleUp}
                  onPointerCancel={onHandleUp}
                  onKeyDown={(event) => onHandleKey(event, handle())}
                />
              )}
            </For>
          </Show>
          <Show when={form() === "tablet"}>
            <For each={[0, 1] as const}>
              {(slot) => {
                const shown = () => (slot === 0 ? primary() : secondary());
                return (
                  <Show when={shown()}>
                    {(pane) => (
                      <div
                        class={styles.frame}
                        style={{
                          left: slot === 0 ? "0%" : "50%",
                          top: "0%",
                          width: secondary() === null ? "100%" : "50%",
                          height: "100%",
                        }}
                      >
                        <TabStrip
                          panes={openPanes()}
                          active={pane()}
                          tabId={(each) => `${id}-s${slot}-tab-${each}`}
                          onPick={(each) => pickTablet(slot, each)}
                          desktop={false}
                        />
                      </div>
                    )}
                  </Show>
                );
              }}
            </For>
          </Show>
          <For each={openPanes()}>
            {(pane) => {
              const spec = untrack(() => specOf(pane));
              if (!spec) return null;
              const place = () => placements().get(spec.id);
              return (
                <Show when={openPanes().includes(spec.id)}>
                  <div
                    id={`${id}-pane-${spec.id}`}
                    role="tabpanel"
                    tabindex="0"
                    aria-labelledby={place()?.tab}
                    aria-label={place() ? undefined : spec.title}
                    data-pane={spec.id}
                    hidden={!place()}
                    class={styles.pane}
                    style={
                      place()
                        ? {
                            // Inset by the frame's 1px border.
                            left: `calc(${pct(place()?.rect.x ?? 0)} + 1px)`,
                            top: `calc(${pct(place()?.rect.y ?? 0)} + var(--dock-strip))`,
                            width: `calc(${pct(place()?.rect.w ?? 1)} - 2px)`,
                            height: `calc(${pct(place()?.rect.h ?? 1)} - var(--dock-strip) - 1px)`,
                          }
                        : {}
                    }
                    onFocusIn={() => {
                      if (form() !== "tablet") {
                        props.dock.setFocus(spec.id);
                      }
                    }}
                  >
                    {spec.render()}
                  </div>
                </Show>
              );
            }}
          </For>
          <Show when={preview()}>
            {(drop) => (
              <div
                class={styles.preview}
                data-zone={drop().zone}
                aria-hidden="true"
                style={{
                  left: pct(drop().rect.x),
                  top: pct(drop().rect.y),
                  width: pct(drop().rect.w),
                  height: pct(drop().rect.h),
                }}
              />
            )}
          </Show>
        </Show>
      </div>
      <Show when={form() === "phone" && openPanes().length > 0}>
        <div role="tablist" aria-label="Panes" class={styles.switcher}>
          <For each={openPanes()}>
            {(pane) => (
              <button
                type="button"
                role="tab"
                id={`${id}-tab-${pane}`}
                aria-selected={aria(pane === primary())}
                aria-controls={`${id}-pane-${pane}`}
                tabindex={pane === primary() ? 0 : -1}
                class={styles.switch}
                onClick={() => select(pane)}
                onKeyDown={(event) => {
                  const list = openPanes();
                  const at = list.indexOf(pane);
                  const step = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
                  const next = list[(at + step + list.length) % list.length];
                  if (step !== 0 && next !== undefined) {
                    event.preventDefault();
                    select(next);
                    focusAfter(`${id}-tab-${next}`);
                  }
                }}
              >
                {title(pane)}
              </button>
            )}
          </For>
        </div>
      </Show>
    </section>
  );
}
