import type { JSX } from "@solidjs/web";
import { createEffect, createMemo, createSignal, onSettled, untrack } from "solid-js";

import { isRecord } from "../../api";
import type { Documents, Dock } from "../../dock/Dock";
import {
  activate,
  close,
  dock,
  groupsOf,
  open,
  panesOf,
  parseLayout,
  type Layout,
  type Zone,
} from "../../dock/layout";
import { toast } from "../../ui/Toast";
import type { Connection } from "../connection";
import { fetchSource, type Focus } from "../panes/Source";
import type { DebugSession } from "../session";
import type { Position, Snapshot, SourceEditor } from "./codemirror";
import { basename, directory, inventory, titleOf, type Hit } from "./finder";

// Navigation callbacks read the current dock once, without subscribing to
// changes made by their own commands.
function watchNavigation<T>(watch: () => T, run: (value: T) => void | (() => void)) {
  createEffect(watch, (value) => untrack(() => run(value)));
}
interface Place extends Focus {
  column?: number;
  snapshot?: Snapshot;
  focus?: boolean;
}
interface Visit {
  id: string;
  place: Place;
}
interface View {
  id: string;
  place: Place;
  line: number;
  temporary: boolean;
  editor?: SourceEditor;
}
type Mode = "files" | "search" | "results";
interface Panel {
  id: string;
  mode: Mode;
}
interface Popup {
  x: number;
  y: number;
  actions: [string, () => void][];
}
type Results = { title: string; hits: Hit[]; detail: string };

const report = (error: unknown) =>
  toast({ message: error instanceof Error ? error.message : String(error), tone: "err" });
const same = (a: Focus, b: Focus) => a.src === b.src && a.line === b.line;
const empty = (): Place => ({ src: "", line: 0 });

export async function navigateApi<T>(body: object, signal?: AbortSignal): Promise<T> {
  const response = await fetch("/api/navigation", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    ...(signal ? { signal } : {}),
  });
  if (!response.ok) throw new Error(await response.text());
  return response.json() as Promise<T>;
}

type Reply = { trust?: string; server: string; hits?: Hit[] };
function waitForIndex(action: object, current: () => boolean, waiting: () => void): Promise<Reply> {
  const started = performance.now();
  const poll = async (): Promise<Reply> => {
    if (!current()) throw new Error("Navigation cancelled");
    try {
      const result = await navigateApi<Reply>({ ...action, trusted: true });
      if (result.hits?.length || performance.now() - started > 6000) return result;
    } catch (error) {
      if (
        !(error instanceof Error) ||
        !error.message.includes("indexing") ||
        performance.now() - started > 6000
      )
        throw error;
    }
    waiting();
    await new Promise((done) => {
      setTimeout(done, 500);
    });
    return poll();
  };
  return poll();
}

export function createNavigation(
  s: DebugSession,
  connection: Connection,
  initial: Focus,
  link: (next: Focus) => void,
  getDock: () => Dock,
  render: (id: string) => JSX.Element,
) {
  const views = new Map<string, View>();
  const [revision, refresh] = createSignal(0);
  const update = () => refresh((n) => n + 1);
  let sequence = 0;
  let generation = 0;
  let followingView = "source";
  let active = "source";
  let key = "";
  let following = !initial.src || untrack(s.status) === "loaded";
  let interacted = Boolean(initial.src);
  let lastLink = initial;
  const [extra, setExtra] = createSignal<string[]>([]);
  const [limited, setLimited] = createSignal(false);
  const files = createMemo(() => inventory(s.loadedSources(), extra()));
  const [panel, setPanel] = createSignal<Panel | null>(null);
  const [pinned, setPinned] = createSignal(false);
  const [picker, setPicker] = createSignal<{
    id: string;
    query: string;
    previous: Element | null;
  } | null>(null);
  const [preview, setPreview] = createSignal<Hit | null>(null);
  const [popup, setPopup] = createSignal<Popup | null>(null);
  const [results, setResults] = createSignal<Results>({ title: "", hits: [], detail: "" });
  const [query, setQuery] = createSignal("");
  const [all, setAll] = createSignal(false);
  const [filter, setFilter] = createSignal("");
  const [expanded, setExpanded] = createSignal<ReadonlyMap<string, boolean>>(new Map());
  const scroll = { files: 0, search: 0, results: 0 };
  const [recent, setRecent] = createSignal<string[]>([]);
  const [find, setFind] = createSignal<{ id: string } | null>(null);
  const [back, setBack] = createSignal<Visit[]>([]);
  const [forward, setForward] = createSignal<Visit[]>([]);
  const content = new Map<string, Promise<string>>();
  const read = (path: string) => {
    const cached = content.get(path);
    if (cached) return cached;
    const pending = fetchSource(path).catch((error: unknown) => {
      content.delete(path);
      throw error;
    });
    content.set(path, pending);
    if (content.size > 32) content.delete(content.keys().next().value ?? "");
    return pending;
  };
  const make = (id: string, place: Place, temporary = false) => {
    const view: View = { id, place, line: place.line, temporary };
    views.set(id, view);
    return view;
  };
  make("source", empty());
  const view = (id: string) => {
    revision();
    return views.get(id);
  };
  const path = (id: string) => view(id)?.place.src ?? "";
  const current = () => {
    revision();
    return active;
  };
  const ids = (layout: Layout) => panesOf(layout).filter((id) => views.has(id));
  const here = (id: string) =>
    groupsOf(getDock().layout()).find((group) => group.panes.includes(id));
  const snapshot = (v: View): Place => {
    const saved = v.editor?.snapshot();
    return { src: v.place.src, line: v.line, ...(saved ? { snapshot: saved } : {}) };
  };
  const visit = (): Visit | undefined => {
    const v = views.get(active);
    return v?.place.src ? { id: v.id, place: snapshot(v) } : undefined;
  };
  const publish = (v: View) => {
    const next = { src: v.place.src, line: v.line };
    if (!same(next, lastLink)) {
      lastLink = next;
      link(next);
    }
  };
  const pin = (id: string) => {
    const v = views.get(id);
    if (v?.temporary) {
      v.temporary = false;
      update();
    }
  };
  const save = () => {
    if (!key) return;
    const layout = getDock().layout();
    const tabs = ids(layout).flatMap((id) => {
      const v = views.get(id);
      return v ? [{ id, place: snapshot(v), temporary: v.temporary }] : [];
    });
    try {
      sessionStorage.setItem(
        key,
        JSON.stringify({ tabs, layout, active, recent: recent(), pinned: pinned(), folders }),
      );
    } catch {
      /* Storage disabled. */
    }
  };
  const restore = () => {
    try {
      const saved = JSON.parse(sessionStorage.getItem(key) ?? "null") as unknown;
      if (!isRecord(saved) || !Array.isArray(saved.tabs)) return false;
      const d = getDock();
      for (const tab of saved.tabs) {
        if (
          !isRecord(tab) ||
          typeof tab.id !== "string" ||
          !/^(?:source|file-\d+)$/u.test(tab.id) ||
          !isRecord(tab.place) ||
          typeof tab.place.src !== "string" ||
          typeof tab.place.line !== "number"
        )
          continue;
        const { src, line, snapshot: savedPosition } = tab.place;
        if (!Number.isSafeInteger(line) || line < 0) continue;
        const place: Place = { src, line };
        if (isRecord(savedPosition)) {
          const { anchor, head, top, left } = savedPosition;
          if (
            typeof anchor === "number" &&
            typeof head === "number" &&
            typeof top === "number" &&
            typeof left === "number" &&
            [anchor, head, top, left].every((n) => Number.isFinite(n))
          )
            place.snapshot = { anchor, head, top, left };
        }
        make(tab.id, place, tab.temporary === true);
        sequence = Math.max(sequence, Number(tab.id.slice(5)) || 0);
      }
      const layout = parseLayout(
        saved.layout,
        new Set([...d.panes.map((p) => p.id), ...views.keys()]),
      );
      if (!layout && saved.layout !== null) return false;
      update();
      d.setLayout(layout);
      active =
        typeof saved.active === "string" && ids(layout).includes(saved.active)
          ? saved.active
          : (ids(layout)[0] ?? "source");
      d.setFocus(active);
      if (Array.isArray(saved.recent))
        setRecent(saved.recent.filter((v): v is string => typeof v === "string"));
      if (Array.isArray(saved.folders))
        for (const dir of saved.folders) if (typeof dir === "string") void scan(dir);
      if (saved.pinned === true) {
        setPinned(true);
        setPanel({ id: active, mode: "files" });
      }
      interacted = true;
      return true;
    } catch {
      return false;
    }
  };
  const choose = (id: string) => {
    if (id !== active) {
      active = id;
      if (pinned()) setPanel((prev) => (prev ? { ...prev, id } : prev));
      update();
    }
    const v = views.get(id);
    if (v) publish(v);
  };
  function targetId() {
    const available = ids(getDock().layout());
    return available.includes(active) ? active : (available[0] ?? "source");
  }
  function ensure() {
    const id = targetId();
    const d = getDock();
    if (!views.has(id)) make(id, empty());
    d.commit(open(d.layout(), id));
    d.setFocus(id);
    choose(id);
    return id;
  }
  function show(
    place: Place,
    how: "open" | "follow" | "side" | "history" | "initial" = "open",
    preferred?: string,
    explicit?: "right" | "bottom",
  ) {
    if (!place.src) return;
    setPreview(null);
    const d = getDock();
    const layout = d.layout();
    const allViews = ids(layout);
    const origin = preferred && allViews.includes(preferred) ? preferred : targetId();
    if (how !== "follow") generation += 1;
    const group = here(origin);
    const other = groupsOf(layout).find((g) => g !== group && g.panes.some((p) => views.has(p)));
    const side = how === "side" && group !== undefined;
    const dest = side ? other : group;
    const matching = allViews.filter((id) => path(id) === place.src);
    const reuse = explicit
      ? undefined
      : ((how === "follow" && matching.includes(followingView) ? followingView : undefined) ??
        matching.find((id) => id === origin && !side) ??
        matching.find((id) => dest?.panes.includes(id)) ??
        (side ? matching.find((id) => !group.panes.includes(id)) : matching[0]));
    const prior = visit();
    const deliberate = how === "open" || how === "side";
    if (deliberate && prior && !same(prior.place, place)) {
      setBack((list) => [...list.slice(-99), prior]);
      setForward([]);
    }
    if (deliberate || how === "history") {
      interacted = true;
      following = s.status() === "loaded";
      setRecent((list) => [place.src, ...list.filter((p) => p !== place.src)].slice(0, 30));
    }
    const blank = side ? undefined : allViews.find((id) => !path(id));
    const recycle = how === "follow" ? allViews.find((id) => views.get(id)?.temporary) : undefined;
    const id =
      reuse ?? blank ?? recycle ?? (allViews.length > 0 ? "file-" + String(++sequence) : "source");
    if (how === "follow") followingView = id;
    let v = views.get(id);
    const nextPlace = { ...place, focus: deliberate || how === "history" };
    if (!v) v = make(id, nextPlace, how === "follow");
    if (!reuse || place.line > 0 || place.snapshot) {
      v.place = nextPlace;
      v.line = place.line;
    } else if (deliberate)
      requestAnimationFrame(() => {
        if (active === id && !picker() && !(document.activeElement instanceof HTMLInputElement))
          v?.editor?.focus();
      });
    if (!reuse) v.temporary = how === "follow";
    if (deliberate) v.temporary = false;
    let next = layout;
    if (allViews.includes(id)) next = activate(layout, id);
    else if (side && (explicit || !other)) {
      const width = document.querySelector('[data-pane="' + origin + '"]')?.clientWidth ?? 0;
      next = dock(layout, id, origin, explicit ?? (width >= 960 ? "right" : "bottom"));
    } else if (dest) {
      const near = side ? dest.active : origin;
      next = dock(layout, id, near, "center", dest.panes[dest.panes.indexOf(near) + 1]);
    } else next = open(layout, id);
    update();
    d.commit(next);
    d.setFocus(id);
    choose(id);
    if (pinned() || panel()?.mode === "results" || panel()?.mode === "search")
      setPanel((prev) => (prev ? { ...prev, id } : prev));
    else setPanel(null);
  }
  const jump = (hit: Hit, side = false, id?: string) => {
    if (!hit.path) {
      getDock().show("breakpoints");
      requestAnimationFrame(() => {
        const input = document.querySelector<HTMLInputElement>('[data-pane="breakpoints"] input');
        if (input) {
          input.value = hit.name ?? "";
          input.dispatchEvent(new Event("input", { bubbles: true }));
          input.focus();
        }
      });
      return;
    }
    show(
      {
        src: hit.path,
        line: hit.line,
        ...(typeof hit.column === "number" ? { column: hit.column } : {}),
      },
      side ? "side" : "open",
      id,
    );
  };
  const travel = (ahead: boolean) => {
    const stack = ahead ? forward() : back();
    const to = stack.at(-1);
    if (!to) return;
    const from = visit();
    (ahead ? setForward : setBack)(stack.slice(0, -1));
    if (from) (ahead ? setBack : setForward)((list) => [...list, from]);
    show(to.place, "history", to.id);
  };
  const cursor = (id: string, line: number) => {
    const v = views.get(id);
    if (!v) return;
    if (panel()?.mode === "results" && pendingSymbol === generation) cancel();
    v.line = line;
    following = s.status() === "loaded";
    interacted = true;
    choose(id);
    update();
  };
  const pause = () => {
    const frame = s.shownFrame();
    return frame?.source?.path ? { src: frame.source.path, line: frame.line } : null;
  };
  const resume = () => {
    const stopped = pause();
    if (stopped) {
      following = true;
      show(stopped, "follow");
    }
  };
  const drift = () => {
    const stopped = pause();
    const v = view(current());
    return stopped &&
      (!v || v.place.src !== stopped.src || v.line !== stopped.line || here(v.id)?.active !== v.id)
      ? stopped
      : null;
  };
  const openPicker = (initialQuery = "", id?: string) => {
    interacted = true;
    generation += 1;
    const tab = id ?? ensure();
    setPreview(null);
    setPicker({ query: initialQuery, id: tab, previous: document.activeElement });
  };
  const dismiss = (restoreFocus = true) => {
    const last = picker()?.previous;
    setPicker(null);
    setPreview(null);
    if (restoreFocus && last instanceof HTMLElement)
      requestAnimationFrame(() => last.focus({ preventScroll: true }));
  };
  const sidebar = (mode: Mode, id?: string) => {
    interacted = true;
    setPreview(null);
    if (mode !== "results") generation += 1;
    const tab = id ?? ensure();
    choose(tab);
    setPanel({ id: tab, mode });
  };
  const context = (e: MouseEvent, actions: Popup["actions"]) => {
    e.preventDefault();
    setPopup({
      actions,
      x: Math.max(0, Math.min(e.clientX, window.innerWidth - 226)),
      y: Math.max(0, Math.min(e.clientY, window.innerHeight - actions.length * 32 - 12)),
    });
  };
  function split(id: string, zone: "right" | "bottom") {
    const v = views.get(id);
    if (v?.place.src) {
      pin(id);
      show(snapshot(v), "side", id, zone);
    }
  }
  function drop(filename: string, target: string, zone: Zone, before?: string) {
    const d = getDock();
    if (!files().some((f) => f.path === filename)) return;
    const existing = ids(d.layout()).find((id) => views.get(id)?.place.src === filename);
    const id = existing ?? "file-" + String(++sequence);
    if (!existing) make(id, { src: filename, line: 0, focus: true });
    pin(id);
    let next = dock(d.layout(), id, target, zone, before);
    if (!views.get("source")?.place.src) next = close(next, "source");
    following = false;
    interacted = true;
    d.commit(next);
    choose(id);
    d.setFocus(id);
    if (!pinned()) setPanel(null);
    update();
  }
  function menu(id: string, e: MouseEvent) {
    const src = path(id);
    if (!src) return;
    const d = getDock();
    const group = here(id);
    if (!group) return;
    const closeTabs = (tabs: readonly string[]) =>
      d.commit(tabs.reduce((next, p) => close(next, p), d.layout()));
    const actions: Popup["actions"] = [
      ["Split Right", () => split(id, "right")],
      ["Split Down", () => split(id, "bottom")],
      [
        "Copy path",
        () => {
          navigator.clipboard.writeText(src).catch(report);
        },
      ],
      ["Close", () => closeTabs([id])],
      ["Close others", () => closeTabs(group.panes.filter((p) => p !== id && views.has(p)))],
      [
        "Close to the right",
        () => closeTabs(group.panes.slice(group.panes.indexOf(id) + 1).filter((p) => views.has(p))),
      ],
    ];
    if (views.get(id)?.temporary) actions.unshift(["Keep Open", () => pin(id)]);
    context(e, actions);
  }
  const documents: Documents = {
    get: (id) => {
      const v = views.get(id);
      if (!v) return;
      return {
        id,
        get title() {
          revision();
          return v.place.src
            ? titleOf(
                v.place.src,
                Array.from(views.values(), (other) => other.place.src),
              )
            : "Source";
        },
        get description() {
          revision();
          return v.place.src;
        },
        get temporary() {
          revision();
          return v.temporary;
        },
        render: () => render(id),
      };
    },
    moved: pin,
    drop,
    menu,
    preset: (layout) => {
      let next = layout;
      for (const id of ids(getDock().layout()))
        if (id !== "source") next = open(next, id, "source");
      return groupsOf(layout).some((g) => g.active === "source")
        ? activate(next, active)
        : activate(
            next,
            groupsOf(layout).find((g) => g.panes.includes("source"))?.active ?? "source",
          );
    },
    persist: (layout) => {
      const openIds = panesOf(layout);
      const opened = ids(layout);
      for (const id of views.keys())
        if (!openIds.includes(id)) {
          if (id === "source") make("source", empty());
          else views.delete(id);
        }
      if (!openIds.includes(active)) {
        active =
          opened.find((id) => groupsOf(layout).some((g) => g.active === id)) ??
          opened[0] ??
          "source";
        const v = views.get(active);
        if (v) publish(v);
      }
      update();
      let shared = layout;
      // Strip session document IDs from the product-wide preset.
      if (!openIds.includes("source") && opened[0])
        shared = dock(shared, "source", opened[0], "center", opened[0]);
      for (const id of opened) if (id !== "source") shared = close(shared, id);
      return shared;
    },
  };

  const folders: string[] = [];
  async function scan(folder?: string) {
    const paths = s
      .loadedSources()
      .filter((f) => !f.deemphasized)
      .map((f) => f.path)
      .slice(0, 2000);
    if (!s.canControl() || (!folder && paths.length === 0)) return;
    try {
      const result = await navigateApi<{ files: string[]; limited: boolean; root: string | null }>({
        action: "discover",
        paths,
        folder,
      });
      if (folder && result.root && !folders.includes(result.root)) folders.push(result.root);
      setExtra((list) => [...new Set([...list, ...result.files])]);
      if (result.limited) setLimited(true);
    } catch (error) {
      if (folder) report(error);
    }
  }
  function addFolder() {
    const folder = window.prompt("Add source folder for this session (absolute path)");
    if (folder) void scan(folder);
  }
  async function locate(id: string) {
    const recorded = path(id);
    const local = window.prompt("Locate " + recorded + " (absolute file path)");
    if (!local) return;
    const directoryMap =
      basename(recorded) === basename(local) &&
      Boolean(directory(recorded)) &&
      window.confirm(
        "Also map other sources under " +
          directory(recorded) +
          " to " +
          directory(local) +
          " for this session?",
      );
    try {
      const { body } = await s.request("microscope/mapSource", {
        recorded,
        local,
        directory: directoryMap,
      });
      if (!isRecord(body) || typeof body.path !== "string") return;
      const resolved = body.path;
      for (const v of views.values()) {
        if (v.place.src !== recorded) continue;
        v.place = { src: resolved, line: v.line, focus: v.id === active };
        if (v.id === active) publish(v);
      }
      const remap = (list: Visit[]) =>
        list.map((entry) =>
          entry.place.src === recorded
            ? { ...entry, place: { ...entry.place, src: resolved } }
            : entry,
        );
      setBack(remap);
      setForward(remap);
      setRecent((list) => list.map((src) => (src === recorded ? resolved : src)));
      update();
      await s.refreshLoadedSources();
      void scan();
    } catch (error) {
      report(error);
    }
  }
  let scanKey = "";
  watchNavigation(
    () => [s.phase(), s.program()] as const,
    ([phase]) => {
      if (phase !== "idle") s.refreshLoadedSources().catch(() => {});
    },
  );
  watchNavigation(s.loadedSources, (list) => {
    const program = list.filter((f) => !f.deemphasized && !f.path.startsWith("<"));
    const next = program.map((p) => p.path).join("\n");
    if (next && scanKey !== next) {
      scanKey = next;
      void scan();
    }
    if (
      program.length === 0 ||
      interacted ||
      !here("source") ||
      path("source") ||
      s.status() === "stopped"
    )
      return;
    const likely = program.filter(
      (f) => f.origin === "script" || /^(?:main\.(?:rs|c|cpp|zig|go)|__main__\.py)$/u.test(f.name),
    );
    const entry = program.length === 1 ? program[0] : likely.length === 1 ? likely[0] : undefined;
    if (entry && entry.path.startsWith("/")) {
      const openEntry = (text: string) => {
        if (
          interacted ||
          path("source") ||
          !here("source") ||
          s.status() === "stopped" ||
          scanKey !== next
        )
          return;
        const line =
          text
            .split("\n")
            .findIndex((row) =>
              /^\s*(?:(?:pub|async)\s+)*(?:fn|func|int|void|auto)\s+main\s*\(/u.test(row),
            ) + 1;
        if (
          program.length === 1 ||
          line ||
          entry.origin === "script" ||
          entry.name === "__main__.py"
        )
          show({ src: entry.path, line: line || 1 }, "initial");
      };
      read(entry.path)
        .then(openEntry)
        .catch(() => openEntry(""));
    }
  });

  watchNavigation(connection.state, (state) => {
    if (state.kind !== "open" || key) return;
    if (state.hello.sessionKey)
      key = "microscope-files:" + state.hello.role + ":" + state.hello.sessionKey;
    const restored = key && restore();
    if (initial.src && (!restored || !same(visit()?.place ?? empty(), initial))) {
      queueMicrotask(() => show(initial, "initial"));
    }
  });
  watchNavigation(
    () => [getDock().layout(), getDock().focus()] as const,
    ([layout, selected]) => {
      if (
        selected &&
        ids(layout).includes(selected) &&
        here(selected)?.active === selected &&
        active !== selected
      ) {
        choose(selected);
        following = false;
        interacted = true;
      }
    },
  );
  watchNavigation(
    () => [getDock().layout(), revision(), pinned()] as const,
    () => {
      if (!key) return;
      const timer = setTimeout(save, 180);
      return () => clearTimeout(timer);
    },
  );
  watchNavigation(s.status, (status) => {
    const v = views.get(followingView);
    if (status === "ended" && following && v) {
      v.line = 0;
      if (active === v.id) publish(v);
      update();
    }
  });
  let explicitStep = false;
  watchNavigation(s.stepping, (n) => {
    if (n) explicitStep = following = true;
  });
  let lastStop = "";
  let lastPick = 0;
  watchNavigation(
    () => [s.frame(), s.stops()[0]?.seq, s.framePick()] as const,
    ([frame, seq, pick]) => {
      const explicit = pick !== lastPick;
      lastPick = pick;
      if (explicit) following = true;
      if (!frame?.source?.path) return;
      const stamp = String(seq) + ":" + frame.id + ":" + frame.source.path + ":" + frame.line;
      if (!explicit && stamp === lastStop) return;
      lastStop = stamp;
      const reveal = explicit || explicitStep || panel()?.mode !== "search";
      explicitStep = false;
      if (following && !picker() && reveal)
        show({ src: frame.source.path, line: frame.line }, "follow");
    },
  );

  // Search and semantic queries share one result list and a generation counter.
  const scope = (include: boolean) =>
    files()
      .filter((f) => include || !f.deemphasized)
      .map((f) => f.path);
  async function symbols(q: string, outline: string, include: boolean): Promise<Hit[]> {
    const paths = outline ? [outline] : scope(include);
    const allowed = new Set(paths);
    const [text, debug] = await Promise.all([
      s.canControl()
        ? navigateApi<{ hits: Hit[] }>({ action: "search", symbols: true, paths, query: q }).catch(
            () => ({ hits: [] }),
          )
        : { hits: [] },
      s.canControl()
        ? s
            .request("microscope/symbols", { query: q })
            .then((r) =>
              isRecord(r.body) && Array.isArray(r.body.symbols) ? (r.body.symbols as Hit[]) : [],
            )
            .catch(() => [])
        : [],
    ]);
    const unique = new Map<string, Hit>();
    for (const hit of [...text.hits, ...debug]) {
      if ((hit.path && !allowed.has(hit.path)) || (!hit.path && outline)) continue;
      unique.set(hit.path + ":" + hit.line + ":" + hit.name, hit);
    }
    return [...unique.values()].toSorted(
      (a, b) => Number(!a.path) - Number(!b.path) || a.line - b.line,
    );
  }
  async function search(value: string, include: boolean) {
    const ticket = ++generation;
    setPreview(null);
    setQuery(value);
    setResults({ title: "Text matches", hits: [], detail: "Searching…" });
    if (!value) {
      setResults({ title: "Text matches", hits: [], detail: "" });
      return;
    }
    try {
      const data = await navigateApi<{ hits: Hit[]; limited: boolean; skipped: number }>({
        action: "search",
        query: value,
        paths: scope(include),
      });
      if (ticket === generation)
        setResults({
          title: "Text matches",
          hits: data.hits,
          detail:
            (data.limited ? "Partial results, " : "") +
            data.hits.length +
            " matching lines" +
            (data.skipped ? ", " + data.skipped + " skipped" : ""),
        });
    } catch (error) {
      if (ticket === generation)
        setResults({
          title: "Text matches",
          hits: [],
          detail: error instanceof Error ? error.message : String(error),
        });
    }
  }
  let pendingSymbol = -1;
  async function resolve(id: string, at: Position, references = false, side = false) {
    const src = path(id);
    if (!src || !at.word || !s.canControl()) return;
    setQuery(at.word);
    following = false;
    const ticket = ++generation;
    pendingSymbol = ticket;
    const stillHere = () =>
      ticket === generation && active === id && path(id) === src && here(id)?.active === id;
    try {
      const action = { action: "resolve", path: src, line: at.line, column: at.column, references };
      const title = (references ? "References to " : "Definitions of ") + at.word;
      const display = (label: string, hits: Hit[], detail: string) => {
        if (!stillHere()) return;
        setResults({ title: label, hits, detail });
        sidebar("results", id);
      };
      display(title, [], "Checking language server…");
      let reason = "No resolved target";
      try {
        let result = await navigateApi<Reply>({ ...action, trusted: false });
        if (!stillHere()) return;
        if (
          result.trust &&
          window.confirm(
            "Trust " +
              result.trust +
              "? " +
              result.server +
              " can run project code. Start it for source navigation?",
          )
        ) {
          // Newly started servers may legally return empty results while indexing.
          // Keep the debugger usable, stop retrying as soon as the reader moves on.
          result = await waitForIndex(action, stillHere, () => {
            display(title, [], "Waiting for the language server to index this project…");
          });
        }
        if (!stillHere()) return;
        if (result.hits?.length) {
          if (!references && result.hits.length === 1 && result.hits[0]) {
            jump(result.hits[0], side, id);
            setPanel(null);
          } else display(title, result.hits, basename(result.server));
          return;
        }
        reason = result.trust
          ? "Language server not started"
          : basename(result.server) + " found no target or is indexing. Retry or search.";
      } catch (error) {
        reason = error instanceof Error ? error.message : String(error);
      }
      const found = references ? [] : await symbols(at.word, "", all());
      const exact = found.filter((hit) => hit.name?.split("::").at(-1) === at.word);
      const candidates = exact.length > 0 ? exact : found;
      if (!stillHere()) return;
      display(
        references ? "Search for “" + at.word + "”" : "Possible definitions of " + at.word,
        candidates,
        reason,
      );
      setQuery(at.word);
    } finally {
      if (pendingSymbol === ticket) pendingSymbol = -1;
    }
  }
  const symbol = (id: string, references = false, side = false) => {
    const at = view(id)?.editor?.position();
    if (at) void resolve(id, at, references, side);
  };
  function symbolMouse(id: string, at: Position, e: MouseEvent, contextMenu: boolean) {
    if (!s.canControl()) return;
    choose(id);
    if (!contextMenu) {
      void resolve(id, at, false, e.altKey);
      return;
    }
    context(e, [
      ["Go to Definition", () => void resolve(id, at)],
      ["Open Definition to Side", () => void resolve(id, at, false, true)],
      ["Find References", () => void resolve(id, at, true)],
      [
        "Search for “" + at.word + "”",
        () => {
          sidebar("search", id);
          void search(at.word, all());
        },
      ],
    ]);
  }
  const openTabs = () =>
    ids(getDock().layout())
      .filter((id) => path(id))
      .map((id) => ({ id, name: documents.get(id)?.title ?? id }));
  const selectTab = (id: string) => {
    const d = getDock();
    d.commit(activate(d.layout(), id));
    d.setFocus(id);
    choose(id);
    following = false;
    requestAnimationFrame(() => view(id)?.editor?.focus());
  };
  function cancel() {
    generation += 1;
    setPreview(null);
    setPanel(null);
  }
  const shortcuts = (e: KeyboardEvent) => {
    if (e.defaultPrevented || e.altKey) return;
    const pressed = e.key.toLowerCase();
    if (e.ctrlKey || e.metaKey) {
      if (pressed === "p" && !e.shiftKey) openPicker();
      else if (pressed === "g") openPicker(":");
      else if (pressed === "f" && e.shiftKey && s.canControl()) sidebar("search");
      else if (pressed === "f" && path(active) && document.activeElement?.closest("[data-source]"))
        setFind({ id: active });
      else return;
    } else if (pressed === "f12" && s.canControl()) symbol(active, e.shiftKey);
    else if (pressed === "escape" && popup()) setPopup(null);
    else return;
    e.preventDefault();
  };
  onSettled(() => {
    window.addEventListener("keydown", shortcuts);
    window.addEventListener("pagehide", save);
    return () => {
      window.removeEventListener("keydown", shortcuts);
      window.removeEventListener("pagehide", save);
    };
  });
  return {
    documents,
    openTabs,
    selectTab,
    view,
    path,
    current,
    choose,
    cursor,
    pin,
    split,
    read,
    files,
    limited,
    show,
    jump,
    travel,
    back,
    forward,
    pause,
    drift,
    resume,
    popup,
    setPopup,
    panel,
    setPanel,
    pinned,
    setPinned,
    sidebar,
    picker,
    openPicker,
    preview,
    setPreview,
    dismiss,
    results,
    query,
    setQuery,
    all,
    setAll,
    filter,
    setFilter: (value: string) => {
      interacted = true;
      setFilter(value);
    },
    expanded,
    setExpanded,
    scroll,
    search,
    symbols,
    symbol,
    symbolMouse,
    find,
    setFind,
    addFolder,
    locate,
    recent,
    cancel,
  };
}
export type Navigation = ReturnType<typeof createNavigation>;
