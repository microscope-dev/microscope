import { createEffect, createMemo, createSignal, For, onSettled, Show, untrack } from "solid-js";

import { aria, uniqueId } from "../../ui/focus";
import { SearchIcon, SidebarIcon } from "../../ui/icons";
import { DebugIcon } from "../Icon";
import { basename, directory, fileTree, findFiles, treeRows, type Hit } from "./finder";
import type { Navigation } from "./navigation";

import styles from "./Browser.module.css";

interface Props {
  nav: Navigation;
  id: string;
}
const modifier = /Mac/u.test(navigator.platform) ? "⌘" : "Ctrl+";

export function StoppedLine(props: { nav: Navigation }) {
  return (
    <Show when={props.nav.drift()}>
      {(stop) => (
        <button
          class={styles.paused}
          type="button"
          onClick={props.nav.resume}
          title="Back to the stopped line"
        >
          ↩ Paused at {basename(stop().src)}:{stop().line}
        </button>
      )}
    </Show>
  );
}
export function SourceMenu(props: { nav: Navigation }) {
  const close = () => props.nav.setPopup(null);
  const outside = (e: MouseEvent) => {
    if (!(e.target as Element).closest("[data-source-menu]")) close();
  };
  onSettled(() => {
    document.addEventListener("pointerdown", outside);
    return () => document.removeEventListener("pointerdown", outside);
  });
  return (
    <Show when={props.nav.popup()}>
      {(menu) => (
        <div
          class={styles.menu}
          data-source-menu=""
          role="menu"
          tabindex="-1"
          aria-label="Source actions"
          style={{ left: menu().x + "px", top: menu().y + "px" }}
          ref={(el) => {
            requestAnimationFrame(() => el.querySelector("button")?.focus());
          }}
          onKeyDown={(e) => {
            if (e.key === "ArrowUp" || e.key === "ArrowDown") {
              e.preventDefault();
              const items = [...e.currentTarget.querySelectorAll("button")];
              const i = items.indexOf(e.target as HTMLButtonElement);
              items[(i + (e.key === "ArrowUp" ? -1 : 1) + items.length) % items.length]?.focus();
            }
          }}
        >
          <For each={menu().actions}>
            {(entry) => (
              <button
                type="button"
                role="menuitem"
                onClick={() => {
                  close();
                  entry[1]();
                }}
              >
                {entry[0]}
              </button>
            )}
          </For>
        </div>
      )}
    </Show>
  );
}

export function SourceBar(props: Props) {
  const { nav, id } = props;
  const path = () => nav.path(id);
  const label = createMemo(() => nav.files().find((f) => f.path === path())?.label ?? path());
  const files = () => nav.panel()?.id === id && nav.panel()?.mode === "files";
  const open = () => nav.openPicker("", id);
  return (
    <div class={styles.bar}>
      <button
        type="button"
        title="Back"
        aria-label="Back"
        disabled={nav.back().length === 0}
        onClick={() => nav.travel(false)}
      >
        <DebugIcon name="back" />
      </button>
      <button
        type="button"
        title="Forward"
        aria-label="Forward"
        disabled={nav.forward().length === 0}
        onClick={() => nav.travel(true)}
      >
        <DebugIcon name="forward" />
      </button>
      <button
        type="button"
        aria-label="Files"
        title="Files"
        aria-expanded={aria(files() || !path())}
        onClick={() => (files() ? nav.cancel() : nav.sidebar("files", id))}
      >
        <SidebarIcon />
        <span>Files</span>
      </button>
      <button type="button" class={styles.path} title={path()} onClick={open}>
        <bdi>
          <Show when={directory(label())}>
            {(parent) => <span class={styles.parent}>{parent().replaceAll("/", " / ")} / </span>}
          </Show>
          {basename(label())}
        </bdi>
      </button>
      <Show when={nav.view(id)?.temporary}>
        <button
          type="button"
          class={styles.keep}
          aria-label="Keep Open"
          title="Keep Open"
          onClick={() => nav.pin(id)}
        >
          <DebugIcon name="pin" />
          <span>Keep Open</span>
        </button>
      </Show>
      <button
        type="button"
        class={styles.openFile}
        aria-keyshortcuts="Control+p Meta+p"
        title={`Open file (${modifier}P)`}
        onClick={open}
      >
        <SearchIcon />
        <span>Open file</span> <kbd>{modifier}P</kbd>
      </button>
      <Show when={nav.openTabs().length > 1}>
        <label class={styles.openTabs} title="Open tabs">
          <DebugIcon name="down" />
          <select
            aria-label="Open tabs"
            value={id}
            onChange={(e) => nav.selectTab(e.currentTarget.value)}
          >
            <For each={nav.openTabs()}>
              {(tab) => (
                <option value={tab.id} selected={tab.id === id}>
                  {tab.name}
                </option>
              )}
            </For>
          </select>
        </label>
      </Show>
    </div>
  );
}

export function SidePanel(props: Props & { control: boolean }) {
  const { nav, id } = props;
  const mode = () => (nav.panel()?.id === id ? (nav.panel()?.mode ?? "files") : "files");
  const selected = () => nav.files().find((f) => f.path === nav.path(id));
  const tree = createMemo(() => {
    const filter = nav.filter().toLowerCase();
    return fileTree(
      nav
        .files()
        .filter((f) => !filter || (f.norm.includes(filter) && (!f.deemphasized || nav.all()))),
    );
  });
  const rows = createMemo(() =>
    treeRows(
      tree(),
      nav.expanded(),
      (selected()?.section ?? "") ? "/" + selected()?.section + "/" + selected()?.label : "",
      nav.filter(),
    ),
  );
  const scope = () => nav.files().some((f) => f.deemphasized);
  const go = (hit: Hit, side = false) => nav.jump(hit, side, id);
  let box: HTMLDivElement | undefined;
  // Keyboard previews share Quick Open's temporary editor. Only Enter or a
  // gutter click commits a visit, so comparing matches leaves history intact.
  function browseResults(e: KeyboardEvent) {
    if (!box || e.isComposing || nav.picker()) return;
    if (e.key === "Escape" && nav.preview()) {
      nav.setPreview(null);
      nav.view(id)?.editor?.focus();
    } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      const buttons = [...box.querySelectorAll<HTMLButtonElement>("[data-match]")];
      if (buttons.length === 0) return;
      const at = buttons.findIndex((b) => b === e.target);
      const index =
        e.key === "ArrowDown" ? (at + 1) % buttons.length : (at <= 0 ? buttons.length : at) - 1;
      const button = buttons[index];
      button?.focus();
      const hit = nav.results().hits[Number(button?.dataset.match)];
      nav.setPreview(hit?.path ? hit : null);
    } else return;
    e.preventDefault();
  }
  createEffect(mode, (next) => {
    requestAnimationFrame(() => {
      if (!box) return;
      box.scrollTop = nav.scroll[next];
      if (next === "files")
        box.querySelector('[aria-current="true"]')?.scrollIntoView({ block: "nearest" });
    });
  });
  function changeScope(value: boolean) {
    nav.setAll(value);
    if (mode() === "search") void nav.search(nav.query(), value);
  }
  const groups = createMemo(() => {
    const grouped = new Map<string, Hit[]>();
    for (const hit of nav.results().hits) {
      const list = grouped.get(hit.path) ?? [];
      list.push(hit);
      grouped.set(hit.path, list);
    }
    return [...grouped];
  });
  return (
    <aside class={styles.aside} aria-label="Source navigation">
      <div class={styles.tabs}>
        <button
          type="button"
          aria-pressed={aria(mode() === "files")}
          onClick={() => nav.sidebar("files", id)}
        >
          Files
        </button>
        <Show when={props.control}>
          <button
            type="button"
            aria-pressed={aria(mode() === "search")}
            onClick={() => {
              nav.sidebar("search", id);
              void nav.search(nav.query(), nav.all());
            }}
          >
            Search
          </button>
        </Show>
        <button
          type="button"
          class={styles.pin}
          title={nav.pinned() ? "Unpin sidebar" : "Keep sidebar open"}
          aria-pressed={aria(nav.pinned())}
          onClick={() => nav.setPinned((v) => !v)}
        >
          <DebugIcon name="pin" />
          <span class="visually-hidden">{nav.pinned() ? "Unpin" : "Pin"}</span>
        </button>
        <Show when={nav.path(id)}>
          <button type="button" aria-label="Close sidebar" onClick={nav.cancel}>
            <DebugIcon name="close" />
          </button>
        </Show>
      </div>
      <Show when={mode() === "files"}>
        <div class={styles.filter}>
          <SearchIcon />
          <input
            aria-label="Filter files"
            type="search"
            placeholder="Filter files"
            value={nav.filter()}
            onInput={(e) => nav.setFilter(e.currentTarget.value)}
            onKeyDown={(e) => {
              const path = rows().find((r) => r.path)?.path;
              if (path && e.key === "Enter") go({ path, line: 0 }, e.ctrlKey || e.metaKey);
            }}
          />
        </div>
      </Show>
      <Show when={mode() === "search"}>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            const value = e.currentTarget.querySelector("input")?.value ?? "";
            void nav.search(value, nav.all());
          }}
        >
          <input
            ref={(el) => {
              requestAnimationFrame(() => el.focus());
            }}
            type="search"
            onKeyDown={browseResults}
            aria-label="Search text"
            placeholder="Literal text, then Enter"
            value={nav.query()}
            onInput={(e) => nav.setQuery(e.currentTarget.value)}
          />
        </form>
      </Show>
      <Show when={mode() === "search" || (mode() === "files" && nav.filter() && scope())}>
        <label>
          <input
            type="checkbox"
            checked={nav.all()}
            onChange={(e) => changeScope(e.currentTarget.checked)}
          />{" "}
          Dependencies and runtime
        </label>
      </Show>
      <div
        ref={(el) => {
          box = el;
        }}
        class={styles.list}
        onScroll={(e) => {
          nav.scroll[mode()] = e.currentTarget.scrollTop;
        }}
      >
        <Show
          when={mode() === "files"}
          fallback={
            <>
              <strong>{nav.results().title}</strong>
              <p role="status">{nav.results().detail}</p>
              <Show when={mode() === "results"}>
                <button
                  type="button"
                  onClick={() => {
                    nav.sidebar("search", id);
                    void nav.search(nav.query(), nav.all());
                  }}
                >
                  Search for “{nav.query()}”
                </button>
              </Show>
              <For each={groups()}>
                {(group) => (
                  <>
                    <p class={styles.group} title={group[0]}>
                      {nav.files().find((f) => f.path === group[0])?.label ?? group[0]}
                    </p>
                    <For each={group[1]}>
                      {(hit) => (
                        <button
                          type="button"
                          data-match={nav.results().hits.indexOf(hit)}
                          onKeyDown={browseResults}
                          title={hit.text ?? hit.name}
                          onClick={(e) => go(hit, e.metaKey || e.ctrlKey)}
                        >
                          <span class={styles.line}>
                            {hit.path ? hit.line + "  " : "Break in function "}
                          </span>
                          <span class={styles.ellipsis}>{hit.text ?? hit.name}</span>
                        </button>
                      )}
                    </For>
                  </>
                )}
              </For>
            </>
          }
        >
          <Show when={rows().length === 0}>
            <p>{nav.filter() ? "No matching files" : "No source files yet"}</p>
          </Show>
          <For each={rows()} keyed={(row) => row.id}>
            {(row) => (
              <button
                type="button"
                title={row().path ?? row().name}
                class={[styles.entry, !row().depth && styles.root]}
                style={{ "padding-left": 6 + Math.max(0, row().depth - 1) * 12 + "px" }}
                draggable={aria(Boolean(row().path))}
                onDragStart={(e) => {
                  if (row().path)
                    e.dataTransfer?.setData("application/x-microscope-source", row().path ?? "");
                }}
                aria-current={row().path === nav.path(id) ? "true" : undefined}
                aria-expanded={row().path ? undefined : aria(row().open)}
                onClick={(e) => {
                  const item = row();
                  if (item.path) go({ path: item.path, line: 0 }, e.ctrlKey || e.metaKey);
                  else nav.setExpanded((map) => new Map(map).set(item.id, !item.open));
                }}
              >
                <Show when={!row().path}>
                  <DebugIcon name={row().open ? "down" : "forward"} />
                </Show>
                <Show when={row().depth > 0}>
                  <DebugIcon name={row().path ? "file" : "folder"} />
                </Show>
                <span class={styles.ellipsis}>{row().name}</span>
              </button>
            )}
          </For>
          <Show when={nav.limited()}>
            <p>Partial folder listing</p>
          </Show>
        </Show>
      </div>
      <Show when={props.control}>
        <button type="button" onClick={nav.addFolder}>
          <DebugIcon name="add" />
          Add source folder…
        </button>
      </Show>
    </aside>
  );
}

const key = (h: Hit) => h.path + ":" + h.line + ":" + (h.name ?? "");
export function Picker(props: Props & { control: boolean }) {
  const { nav, id } = props;
  const [query, setQuery] = createSignal(untrack(() => nav.picker()?.query ?? ""));
  const [include, setInclude] = createSignal(false);
  const [symbolHits, setSymbols] = createSignal<Hit[]>([]);
  const [pending, setPending] = createSignal(false);
  const [selected, select] = createSignal("");
  const symbols = () => query().startsWith("#") || query().startsWith("@");
  const hits = createMemo(() =>
    symbols()
      ? symbolHits()
      : findFiles(nav.files(), query(), nav.path(id), nav.recent(), include()),
  );
  const index = createMemo(() =>
    Math.max(
      0,
      hits().findIndex((h) => key(h) === selected()),
    ),
  );
  const listId = uniqueId("files");
  let input: HTMLInputElement | undefined;
  let root: HTMLDivElement | undefined;
  const change = (value: string) => {
    select("");
    setQuery(value);
    nav.setPreview(null);
    if (input) {
      input.value = value;
      input.focus();
    }
  };
  const choose = (hit: Hit, side: boolean) => {
    nav.dismiss(false);
    nav.jump(hit, side, id);
  };
  createEffect(
    () => [query(), include()] as const,
    ([q, all]) => {
      if (!q.startsWith("#") && !q.startsWith("@")) {
        setPending(false);
        return;
      }
      let live = true;
      setSymbols([]);
      setPending(true);
      const timer = setTimeout(() => {
        nav
          .symbols(q.slice(1), q.startsWith("@") ? nav.path(id) : "", all)
          .then((list) => {
            if (live) {
              setSymbols(list);
              setPending(false);
            }
            return list;
          })
          .catch(() => {
            if (live) setPending(false);
          });
      }, 120);
      return () => {
        clearTimeout(timer);
        live = false;
      };
    },
  );
  createEffect(
    () => [hits(), index()] as const,
    ([list, at]) => {
      const hit = list[at];
      if (hit && untrack(selected) !== key(hit)) select(key(hit));
      document
        .querySelector("#" + CSS.escape(listId + "-" + at))
        ?.scrollIntoView({ block: "nearest" });
    },
  );
  const outside = (e: PointerEvent) => {
    if (!root?.contains(e.target as Node) && !(e.target as Element).closest(".ms-bp-gutter"))
      nav.dismiss(false);
  };
  onSettled(() => {
    input?.focus();
    document.addEventListener("pointerdown", outside);
    return () => document.removeEventListener("pointerdown", outside);
  });
  const step = (delta: number) => {
    const list = hits();
    const next = list[(index() + list.length + delta) % list.length];
    if (next) {
      select(key(next));
      nav.setPreview(next.path ? next : null);
    }
  };
  return (
    <div
      class={styles.picker}
      ref={(el) => {
        root = el;
      }}
      role="dialog"
      aria-label="Quick Open"
    >
      <input
        ref={(el) => {
          input = el;
        }}
        aria-label="Open file"
        onKeyDown={(e) => {
          if (e.isComposing) return;
          if (e.key === "Escape") nav.dismiss();
          else if (e.key === "ArrowDown") step(1);
          else if (e.key === "ArrowUp") step(-1);
          else if (e.key === "Enter" && e.target === input) {
            const hit = hits()[index()];
            if (hit && !pending()) choose(hit, e.ctrlKey || e.metaKey);
          } else return;
          e.preventDefault();
        }}
        role="combobox"
        aria-expanded="true"
        aria-controls={listId}
        aria-autocomplete="list"
        aria-activedescendant={hits().length > 0 ? listId + "-" + index() : undefined}
        placeholder="File name or path:line"
        value={query()}
        onInput={(e) => change(e.currentTarget.value)}
      />
      <div class={styles.tabs}>
        <button
          type="button"
          aria-pressed={aria(!symbols() && !query().startsWith(":"))}
          onClick={() => change("")}
        >
          Files
        </button>
        <button
          type="button"
          aria-pressed={aria(query().startsWith(":"))}
          onClick={() => change(":")}
        >
          : Line
        </button>
        <Show when={props.control}>
          <button
            type="button"
            aria-pressed={aria(query().startsWith("@"))}
            onClick={() => change("@")}
          >
            @ Outline
          </button>
          <button
            type="button"
            aria-pressed={aria(query().startsWith("#"))}
            onClick={() => change("#")}
          >
            # Symbols
          </button>
        </Show>
      </div>
      <div class={styles.list} id={listId} role="listbox" aria-label="Matches">
        <For each={hits()}>
          {(hit, i) => (
            <button
              type="button"
              role="option"
              id={listId + "-" + i()}
              aria-selected={aria(index() === i())}
              title={hit.path}
              onClick={(e) => choose(hit, e.metaKey || e.ctrlKey)}
            >
              <DebugIcon name={symbols() ? "thread" : "file"} />
              <b class={styles.ellipsis}>
                {hit.name ?? basename(hit.path)}
                {hit.line ? ":" + hit.line : ""}
              </b>
              <span class={styles.ellipsis}>
                {hit.path
                  ? symbols()
                    ? directory(hit.path) + "/" + basename(hit.path)
                    : hit.text
                  : "Break in function…"}
              </span>
            </button>
          )}
        </For>
      </div>
      <Show when={hits().length === 0}>
        <p role="status">{pending() ? "Finding symbols…" : "No matches"}</p>
        <Show when={props.control && !pending()}>
          <button type="button" onClick={nav.addFolder}>
            <DebugIcon name="add" />
            Add source folder…
          </button>
        </Show>
      </Show>
      <div class={styles.footer}>
        <label>
          <input
            type="checkbox"
            checked={include()}
            onChange={(e) => setInclude(e.currentTarget.checked)}
          />{" "}
          Dependencies and runtime
        </label>
        <span>{modifier}Enter to side</span>
      </div>
    </div>
  );
}
