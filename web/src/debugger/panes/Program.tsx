import { createEffect, createMemo, createSignal, For, Show } from "solid-js";

import { isRecord } from "../../api";
import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import type { DebugSession } from "../session";

import styles from "../panes.module.css";
import own from "./Breakpoints.module.css";

/** Which signals and exceptions stop the program. Every page sees what a controller chose. */
export function SignalsPane(props: { session: DebugSession }) {
  const s = props.session;
  const off = () => !s.canControl() || s.core();
  const choice = (filter: string) => s.exceptionChoices().find((each) => each.filter === filter);
  return (
    <div class={styles.pane}>
      <div class={styles.scroll}>
        <Show
          when={s.filters().length > 0}
          fallback={<p class={styles.empty}>The debugger offers no signal filters.</p>}
        >
          <ul class={styles.list} aria-label="Signals and exceptions">
            <For each={s.filters()}>
              {(filter) => {
                // Acknowledging the checkbox refreshes the choices. Only a new saved
                // condition should replace text the user is still typing.
                const condition = createMemo(() => choice(filter.filter)?.condition ?? "");
                return (
                  <li class={own.item}>
                    <div class={own.head}>
                      <label class={styles.grow} title={filter.description}>
                        <input
                          type="checkbox"
                          checked={choice(filter.filter)?.enabled ?? filter.default}
                          disabled={off()}
                          onChange={(event) =>
                            s.editException(filter.filter, {
                              enabled: event.currentTarget.checked,
                            })
                          }
                        />{" "}
                        {filter.label}
                      </label>
                    </div>
                    <Show when={filter.supportsCondition && choice(filter.filter)?.enabled}>
                      <div class={own.fields}>
                        <input
                          class={styles.input}
                          aria-label={`Only these, for ${filter.label}`}
                          placeholder={filter.conditionDescription}
                          value={condition()}
                          disabled={off()}
                          onChange={(event) =>
                            s.editException(filter.filter, {
                              condition: event.currentTarget.value.trim(),
                            })
                          }
                        />
                      </div>
                    </Show>
                    <Show when={choice(filter.filter)?.verified === false}>
                      <p class={[own.fields, styles.error]} role="alert">
                        {choice(filter.filter)?.message}
                      </p>
                    </Show>
                  </li>
                );
              }}
            </For>
          </ul>
        </Show>
      </div>
    </div>
  );
}

interface Module {
  id: string;
  name: string;
  path: string;
  symbols: string;
  range: string;
}

const text = (value: unknown) => (typeof value === "string" ? value : "");

function parseModules(body: unknown): Module[] {
  const list = isRecord(body) && Array.isArray(body.modules) ? body.modules : [];
  return list
    .filter((each) => isRecord(each))
    .map((each) => ({
      id: String(each.id ?? ""),
      name: text(each.name),
      path: text(each.path),
      symbols: text(each.symbolStatus),
      range: text(each.addressRange),
    }));
}

const COLUMNS: Column<Module>[] = [
  { id: "name", label: "Name", value: (row) => row.name, width: "minmax(12ch, 1fr)" },
  { id: "symbols", label: "Symbols", value: (row) => row.symbols, width: "minmax(12ch, 1fr)" },
  { id: "range", label: "Addresses", value: (row) => row.range, width: "minmax(20ch, auto)" },
  { id: "path", label: "Path", value: (row) => row.path, width: "minmax(16ch, 2fr)" },
];

/** Loaded images and whether their debug information was found. */
export function ModulesPane(props: { session: DebugSession }) {
  const s = props.session;
  const [rows, setRows] = createSignal<Module[]>([]);
  const [failure, setFailure] = createSignal("");
  createEffect(
    () => [s.phase(), s.program()] as const,
    ([phase]) => {
      if (phase === "idle" || phase === "ended") {
        setRows([]);
        setFailure("");
        return;
      }
      let current = true;
      const load = async () => {
        try {
          const reply = await s.request("modules", {});
          if (current) {
            setRows(parseModules(reply.body));
            setFailure("");
          }
        } catch (error) {
          if (current) {
            setFailure(error instanceof Error ? error.message : String(error));
          }
        }
      };
      load().catch(() => {});
      return () => {
        current = false;
      };
    },
  );
  return (
    <div class={styles.pane}>
      <Show when={failure()}>
        <p class={[styles.empty, styles.error]} role="alert">
          {failure()}
        </p>
      </Show>
      <Show
        when={rows().length > 0}
        fallback={
          <Show when={!failure()}>
            <p class={styles.empty}>Modules show once a program is loaded.</p>
          </Show>
        }
      >
        <Table label="Modules" rows={rows()} columns={COLUMNS} exportName="modules" />
      </Show>
    </div>
  );
}
