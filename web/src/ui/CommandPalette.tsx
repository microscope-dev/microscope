import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { SymbolIcon } from "../home/SymbolIcon";
import { visitTypes } from "../home/visited";
import { type Option, useSearch } from "../shell/search";
import { type Command, commandIndex } from "./commands";
import { Dialog } from "./Dialog";
import { aria, uniqueId } from "./focus";
import { SearchIcon } from "./icons";

import styles from "./CommandPalette.module.css";

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  commands: readonly Command[];
  cloud?: ((href: string) => void) | undefined;
}

const examples = [
  [">", "Commands only"],
  ["sql:", "Look up SQL tables, fields, functions and examples"],
  ["machine:", "Find a host, address or node"],
  ["dashboard:", "Find a dashboard"],
  ["investigation:", "Find an investigation"],
  ["capture:", "Find an uploaded capture"],
  ["project:", "Find a project"],
  ["organization:", "Find an organization"],
  ["org:", "Filter by organization"],
  ["env:", "Filter by environment"],
  ["tag:", "Filter machines by key=value"],
  ["service:", "Find a service"],
  ["process:", "Find a process"],
  ["symbol:", "Find a function"],
  ["request:", "Find a request by operation name"],
  ["trace:", "Find a trace ID"],
] as const;

function Highlight(props: { title: string; query: string }) {
  const parts = createMemo(() => {
    const words = props.query
      .split(/\s+/u)
      .filter(Boolean)
      .map((word) => word.replaceAll(/[.*+?^${}()|[\]\\]/gu, "\\$&"));
    return words.length > 0
      ? props.title.split(new RegExp(`(${words.join("|")})`, "iu"))
      : [props.title];
  });
  return <>{parts().map((text, index) => (index % 2 ? <mark>{text}</mark> : text))}</>;
}

const isBrowse = (item: Option) => item.id.startsWith("browse:");

export function CommandPalette(props: CommandPaletteProps) {
  const id = uniqueId("palette");
  const [query, setQuery] = createSignal("");
  const [selected, select] = createSignal<string>();
  const text = () => query().trim();
  const cloud = () => (props.open ? props.cloud : undefined);
  const search = useSearch(cloud, text);
  const match = createMemo(() => commandIndex(props.commands));
  const history = createMemo(() => commandIndex(search.recent()));
  let input: HTMLInputElement | undefined;
  let list: HTMLDivElement | undefined;

  function change(value: string) {
    select();
    setQuery(value);
    if (list) list.scrollTop = 0;
    input?.focus();
  }

  const results = createMemo(() => {
    const value = text();
    const rows: { item: Option; heading: string }[] = [];
    function add(heading: string, items: readonly Option[]) {
      for (const [at, item] of items.entries())
        rows.push({ item, heading: at === 0 ? heading : "" });
    }
    if (!props.open) return rows;
    if (search.sql()) {
      const catalog = search.catalog();
      if (catalog.kind === "ready")
        add(
          "SQL catalog · select to copy",
          catalog
            .value(value.slice(4))
            .slice(0, 24)
            .map((row) => row.command),
        );
      return rows;
    }
    if (value.startsWith("?")) {
      add(
        "Choose a filter",
        examples.slice(0, cloud() ? examples.length : 2).map(([prefix, title]) => ({
          id: prefix,
          title,
          group: prefix,
          run: () => change(prefix),
        })),
      );
      return rows;
    }
    const commandsOnly = value.startsWith(">");
    if (!value && cloud()) {
      add("Recent", search.recent().slice(0, 4));
      add(
        "Quick actions",
        props.commands
          .filter(
            (c) =>
              c.group !== "Go to" &&
              !c.disabled &&
              !["Account", "Theme", "Mode", "Font", "Density"].includes(c.group),
          )
          .slice(0, 5),
      );
      add(
        "Browse",
        (["dashboard", "session", "capture", "machine", "project"] as const).map((kind) => {
          const { icon, label } = visitTypes[kind];
          return {
            id: `browse:${kind}`,
            title: icon,
            icon,
            group: "Filter",
            run: () => change(`${label.toLowerCase()}:`),
          };
        }),
      );
      return rows;
    }
    const filters = search.filters();
    const typed = cloud() && !commandsOnly && Object.keys(filters).length > 1;
    const ranked: { command: Option; total: number }[] = typed
      ? []
      : match()(commandsOnly ? value.slice(1) : value);
    if (cloud() && !commandsOnly) {
      const recent = new Set(search.recent().map((item) => item.id));
      const resources = new Map<string, Option>();
      if (!typed) for (const { command } of history()(value)) resources.set(command.id, command);
      for (const item of search.matches()) resources.set(item.id, item);
      const q = filters.q.toLowerCase();
      for (const command of resources.values()) {
        const title = command.title.toLowerCase();
        const score =
          command.identifier === q || title === q
            ? 5
            : title.startsWith(q)
              ? 4
              : title.includes(` ${q}`)
                ? 3
                : title.includes(q)
                  ? 2
                  : 1;
        ranked.push({ command, total: score + (recent.has(command.id) ? 0.25 : 0) });
      }
      ranked.sort((a, b) => b.total - a.total);
    }
    if (ranked[0] && value && !commandsOnly && !typed) {
      add("Best match", [ranked[0].command]);
      ranked.shift();
    }
    const groups = new Map<string, Option[]>();
    for (const { command } of ranked) {
      const group = command.kind ? command.group : "Commands";
      const items = groups.get(group) ?? [];
      items.push(command);
      groups.set(group, items);
    }
    for (const [label, items] of groups) {
      const kind = items[0]?.kind;
      const limit =
        kind && kind !== "live" && !filters.kind
          ? 4
          : label === "Commands" && !commandsOnly && cloud()
            ? 7
            : items.length;
      add(label, items.slice(0, limit));
      if (items.length > limit) {
        const prefix = kind ? `type:${kind} ` : ">";
        add("", [
          {
            id: `more:${label}`,
            title: `More ${label.toLowerCase()} results`,
            group: "Filter",
            run: () => change(prefix + query()),
          },
        ]);
      }
    }
    return rows;
  });
  // Preserve the selected result, not its old position, when another source arrives.
  const active = createMemo(() =>
    selected() === undefined ? 0 : results().findIndex((row) => row.item.id === selected()),
  );

  createEffect(
    () => props.open,
    (open) => {
      if (open) {
        setQuery("");
        select();
      }
    },
  );

  createEffect(
    () => active(),
    (at) => {
      list?.querySelector(`#${id}-option-${at}`)?.scrollIntoView({ block: "nearest" });
    },
  );

  const run = (command: Command | undefined) => {
    if (!command || command.disabled) return;
    if (text().startsWith("?") || command.group === "Filter") return command.run();
    props.onClose();
    // Run once the palette has closed and handed focus back, so the command can move it.
    onSettled(() => {
      command.run();
    });
  };

  const onKey = (event: KeyboardEvent) => {
    if (event.isComposing) return;
    let { key } = event;
    if (event.ctrlKey && !event.altKey && !event.metaKey && !event.shiftKey) {
      if (key.toLowerCase() === "n") key = "ArrowDown";
      if (key.toLowerCase() === "p") key = "ArrowUp";
    }
    const horizontal = key === "ArrowLeft" || key === "ArrowRight";
    if (horizontal || key === "ArrowDown" || key === "ArrowUp") {
      const rows = results();
      const current = rows[active()];
      if (horizontal && (!current || !isBrowse(current.item))) return;
      event.preventDefault();
      if (!current) return;
      const options = horizontal ? rows.filter(({ item }) => isBrowse(item)) : rows;
      const at = horizontal ? options.indexOf(current) : active();
      const step = key === "ArrowDown" || key === "ArrowRight" ? 1 : -1;
      select(options[(at + step + options.length) % options.length]?.item.id);
    } else if (key === "Enter") {
      event.preventDefault();
      run(results()[active()]?.item);
    }
  };

  return (
    <Dialog open={props.open} onClose={props.onClose} title="Search" hideTitle variant="top">
      <div class={styles.bar}>
        <SearchIcon />
        <input
          ref={(element) => {
            input = element;
          }}
          data-autofocus
          class={styles.input}
          type="text"
          role="combobox"
          aria-label="Search commands"
          aria-expanded="true"
          aria-controls={`${id}-list`}
          aria-autocomplete="list"
          aria-activedescendant={results()[active()] ? `${id}-option-${active()}` : undefined}
          placeholder={cloud() ? "Search resources and commands…" : "Search commands…"}
          maxlength={160}
          autocomplete="off"
          spellcheck={false}
          value={query()}
          onInput={(event) => change(event.currentTarget.value)}
          onKeyDown={onKey}
        />
        <button type="button" onClick={() => props.onClose()} aria-label="Esc: Close search">
          Esc
        </button>
      </div>
      <div
        ref={(element) => {
          list = element;
        }}
        id={`${id}-list`}
        role="listbox"
        aria-label="Search results"
        class={styles.list}
      >
        <For each={results()}>
          {({ item: command, heading }, index) => (
            <>
              <Show when={heading}>
                <div class={styles.heading} aria-hidden="true">
                  {heading}
                </div>
              </Show>
              {/* The combobox owns keyboard focus and handles Enter. */}
              {/* oxlint-disable-next-line jsx-a11y/click-events-have-key-events */}
              <div
                id={`${id}-option-${index()}`}
                role="option"
                data-browse={isBrowse(command) ? "" : undefined}
                tabindex="-1"
                aria-selected={aria(index() === active())}
                aria-disabled={command.disabled ? "true" : undefined}
                class={styles.option}
                onClick={() => run(command)}
                onPointerMove={() => select(command.id)}
              >
                <Show
                  when={command.icon}
                  fallback={<span class={styles.arrow} aria-hidden="true" />}
                >
                  {(icon) => <SymbolIcon name={icon()} />}
                </Show>
                <span
                  class={styles.title}
                  title={[command.title, command.detail].filter(Boolean).join(" · ")}
                >
                  <Highlight
                    title={command.title}
                    query={search.sql() ? text().slice(4) : search.filters().q.replace(/^>/u, "")}
                  />
                  <Show when={command.detail}>
                    <small>{command.detail}</small>
                  </Show>
                </span>
                <Show when={command.owner}>
                  <span class={styles.owner}>{command.owner}</span>
                </Show>
                <Show
                  when={
                    text() || command.kind || !["Quick actions", "Filter"].includes(command.group)
                  }
                >
                  <span class={styles.group}>{command.group}</span>
                </Show>
                <Show when={command.shortcut}>{(shortcut) => <kbd>{shortcut()}</kbd>}</Show>
              </div>
            </>
          )}
        </For>
      </div>
      <Show when={results().length === 0 && !search.pending() && search.failed().length === 0}>
        <output class={styles.empty}>
          {cloud() ? "No results" : "No commands match"} “{query()}”.
        </output>
      </Show>
      <div class={styles.footer}>
        <span>↑↓ Navigate　↵ {search.sql() ? "Copy" : "Open"}</span>
        <output>
          {search.failed().length > 0
            ? `${search.failed().join(" & ")} unavailable`
            : search.pending()
              ? "Searching…"
              : ""}
        </output>
        <button type="button" onClick={() => change(text().startsWith("?") ? "" : "?")}>
          {text().startsWith("?") ? "Back" : "? Search tips"}
        </button>
      </div>
    </Dialog>
  );
}
