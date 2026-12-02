import { For, Show } from "solid-js";

import type { Column } from "../../table/rows";
import { Table } from "../../table/Table";
import { Button } from "../../ui/Button";
import { createLoad } from "../async";
import { formatWeight } from "../model";
import type { Session } from "../session";
import { Answered } from "./common";
import { SourceExcerpt } from "./SourcePane";

import styles from "../profiler.module.css";

interface Token {
  kind: string;
  text: string;
}

export interface LogLine {
  event: number;
  time: number;
  tid: number;
  pid: number;
  tokens: Token[];
  durationNs: number | null;
  failed: boolean;
  call: boolean;
}

interface LogAnswer {
  total: number;
  lines: LogLine[];
}

interface CallAnswer {
  arguments: { name: string; tokens: Token[] }[];
  stack: string[];
  stackEnds: string | null;
  result: Token[];
  site: { function: string; path: string; line: number } | null;
}

/** The most lines one query returns; the filter narrows the rest. */
const LIMIT = 2000;

const text = (tokens: readonly Token[]) => tokens.map((token) => token.text).join("");

const COLUMNS: readonly Column<LogLine>[] = [
  {
    id: "time",
    label: "Time",
    value: (row) => row.time,
    format: (value) => formatWeight(Number(value), "nanoseconds"),
    align: "end",
    width: "minmax(72px, 1fr)",
  },
  { id: "tid", label: "Thread", value: (row) => row.tid, align: "end", width: "minmax(56px, 1fr)" },
  { id: "call", label: "Call", value: (row) => text(row.tokens), width: "minmax(160px, 5fr)" },
  {
    id: "duration",
    label: "Took",
    value: (row) => row.durationNs,
    format: (value) => (value === null ? "" : formatWeight(Number(value), "nanoseconds")),
    align: "end",
    width: "minmax(64px, 1fr)",
  },
];

/** Every syscall in order, strace style; opening one shows its arguments and stack. */
export function SyscallLogPane(props: { session: Session }) {
  const session = props.session;
  const state = createLoad(
    () => ({ ...session.syscalls(), offset: 0, limit: LIMIT }),
    (params) =>
      session
        .shown()
        .capture.source.query<LogAnswer>("syscallLog", params)
        .then((answer) => answer.value),
  );

  return (
    <div class={styles.split}>
      <Answered state={state()} label="the syscall log">
        {(answer) => (
          <>
            <p class={styles.hint}>
              <Show
                when={answer().total > answer().lines.length}
                fallback={`${answer().total.toLocaleString("en-US")} lines. `}
              >
                First {answer().lines.length.toLocaleString("en-US")} of{" "}
                {answer().total.toLocaleString("en-US")} lines; filter to see the rest.{" "}
              </Show>
              Press Enter on a line for its arguments and stack.
            </p>
            <Table
              label="Syscall log"
              rows={answer().lines}
              columns={COLUMNS}
              exportName="syscall-log"
              onActivate={(row) => row.call && session.set({ ev: String(row.event) })}
            />
          </>
        )}
      </Answered>
      {/* An object, since event 0 is falsy and would never show. */}
      <Show when={/^\d+$/u.test(session.query().ev) ? { event: Number(session.query().ev) } : null}>
        {(open) => <CallDetail session={session} event={open().event} />}
      </Show>
    </div>
  );
}

function CallDetail(props: { session: Session; event: number }) {
  const session = props.session;
  const state = createLoad(
    () => ({ profile: session.shown().capture.id, event: props.event }),
    (params) =>
      session
        .shown()
        .capture.source.query<CallAnswer>("syscallCall", params)
        .then((answer) => answer.value),
  );
  return (
    <section class={styles.sandwich} aria-label={`Syscall ${props.event}`}>
      <header class={styles.sandwichHead}>
        <h2 class={styles.sandwichTitle}>Call {props.event}</h2>
        <Button variant="ghost" onClick={() => session.set({ ev: "" })}>
          Close
        </Button>
      </header>
      <Answered state={state()} label="the call">
        {(call) => (
          <div
            class={styles.code}
            // A scrolling box takes focus so the keyboard can scroll it.
            // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
            tabindex="0"
          >
            <dl class={styles.facts}>
              <For each={call().arguments}>
                {(argument) => (
                  <div>
                    <dt>{argument.name}</dt>
                    <dd>{text(argument.tokens)}</dd>
                  </div>
                )}
              </For>
              <div>
                <dt>returned</dt>
                <dd>{text(call().result) || "nothing yet"}</dd>
              </div>
            </dl>
            <h3 class={styles.partTitle}>Stack</h3>
            <ol aria-label="Stack" class={styles.stack}>
              <For each={call().stack}>{(frame) => <li>{frame}</li>}</For>
            </ol>
            <Show when={call().stackEnds}>{(why) => <p class={styles.hint}>{why()}</p>}</Show>
            <Show when={call().site}>
              {(site) => (
                <SourceExcerpt
                  session={session}
                  path={site().path}
                  lines={[[site().line, 0, 0]]}
                  title={`${site().function} made this call`}
                />
              )}
            </Show>
          </div>
        )}
      </Answered>
    </section>
  );
}
