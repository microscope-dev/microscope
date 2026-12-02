import { For, Show } from "solid-js";

import { createLoad } from "../async";
import { formatWeight, percent } from "../model";
import type { Session } from "../session";
import { Answered } from "./common";

import styles from "../profiler.module.css";

/** A line's number, own weight, and total weight. */
export type LineCost = readonly [number, number, number];

interface LinesAnswer {
  weight: number;
  files: { path: string | null; lines: LineCost[] }[];
}

/** Lines of context shown around the lines that cost something. */
const MARGIN = 3;

export interface ShownLine {
  line: number;
  text: string | null;
  own: number;
  total: number;
  /** One of the lines asked about, rather than context around them. */
  marked: boolean;
  /** Lines were skipped just before this one. */
  gap: boolean;
}

/**
 * The lines to show for a file: each costly line with a little context around it, with the
 * text when it was read. A costly line past the end of the text, as when the file changed
 * since the capture, still shows, without text. Without text, only the costly lines show.
 */
export function shownLines(
  costs: readonly LineCost[],
  text: readonly string[] | null,
): ShownLine[] {
  const byLine = new Map(costs.map(([line, own, total]) => [line, { own, total }]));
  const lines = new Set(byLine.keys());
  if (text) {
    for (const [line] of costs) {
      const last = Math.min(text.length, line + MARGIN);
      for (let at = Math.max(1, line - MARGIN); at <= last; at += 1) {
        lines.add(at);
      }
    }
  }
  return [...lines]
    .toSorted((a, b) => a - b)
    .map((line, at, all): ShownLine => {
      const cost = byLine.get(line);
      return {
        line,
        text: text && line >= 1 && line <= text.length ? (text[line - 1] ?? "") : null,
        own: cost?.own ?? 0,
        total: cost?.total ?? 0,
        marked: cost !== undefined,
        gap: at > 0 && line > (all[at - 1] ?? line) + 1,
      };
    });
}

/**
 * One file's costly lines with their source, read from microscope web. When the file cannot
 * be read, the lines still show by number, with why the text is missing.
 */
export function SourceExcerpt(props: {
  session: Session;
  path: string | null;
  lines: readonly LineCost[];
  title: string;
  weight?: number;
  unit?: string;
}) {
  const text = createLoad(
    () => props.path,
    (path) => props.session.readSource(path),
  );
  const read = () => {
    const now = text();
    return now.kind === "ready" ? now.value : null;
  };
  const why = () => {
    const now = text();
    if (props.path === null) {
      return "The debug information names no source file for these lines.";
    }
    return now.kind === "error"
      ? now.error instanceof Error
        ? now.error.message
        : String(now.error)
      : null;
  };
  const cost = (value: number) =>
    value === 0 || props.weight === undefined
      ? ""
      : `${formatWeight(value, props.unit ?? "")} ${percent(value, props.weight)}`;

  return (
    <section aria-label={`Source of ${props.path ?? "unknown file"}`}>
      <h3 class={styles.fileHead}>
        {props.title} <span class={styles.muted}>{props.path ?? "unknown file"}</span>
      </h3>
      <Show when={why()}>{(message) => <p class={styles.notice}>{message()}</p>}</Show>
      <Show when={props.weight !== undefined}>
        <div class={styles.codeLine} aria-hidden="true">
          <span class={styles.codeNum}>Line</span>
          <span class={styles.codeNum}>Self</span>
          <span class={styles.codeNum}>Total</span>
        </div>
      </Show>
      <div role="list" aria-label="Lines">
        <For each={shownLines(props.lines, read())}>
          {(line) => (
            <div
              role="listitem"
              class={styles.codeLine}
              data-hot={line.marked ? "" : undefined}
              data-gap={line.gap ? "" : undefined}
            >
              <span class={styles.codeNum}>{line.line}</span>
              <span class={styles.codeNum}>{cost(line.own)}</span>
              <span class={styles.codeNum}>{cost(line.total)}</span>
              <span class={styles.codeText}>{line.text ?? ""}</span>
            </div>
          )}
        </For>
      </div>
    </section>
  );
}

/** Where a function spends its time, line by line, beside its source. */
export function SourcePane(props: { session: Session }) {
  const session = props.session;
  const state = createLoad(
    () => {
      const name = session.query().fn;
      if (name === "") {
        return null;
      }
      const { base: _base, ...params } = session.params();
      return { ...params, function: name };
    },
    (params) =>
      session
        .shown()
        .capture.source.query<LinesAnswer>("profileLines", params)
        .then((answer) => answer.value),
  );
  const unit = () => session.shown().capture.summary.unit;

  return (
    <Show
      when={session.query().fn !== ""}
      fallback={
        <p class={styles.hint}>Open a function in Top Functions to see its cost line by line.</p>
      }
    >
      <Answered state={state()} label="the source">
        {(answer) => (
          <div
            class={styles.code}
            // A scrolling box takes focus so the keyboard can scroll it.
            // oxlint-disable-next-line jsx-a11y/no-noninteractive-tabindex
            tabindex="0"
          >
            <p class={styles.facts}>
              <span>
                Self and total time by line in <strong>{session.query().fn}</strong>
              </span>
            </p>
            <Show
              when={answer().files.length > 0}
              fallback={<p class={styles.hint}>No samples land in this function.</p>}
            >
              <For each={answer().files}>
                {(file) => (
                  <SourceExcerpt
                    session={session}
                    path={file.path}
                    lines={file.lines}
                    title={session.query().fn}
                    weight={answer().weight}
                    unit={unit()}
                  />
                )}
              </For>
            </Show>
          </div>
        )}
      </Answered>
    </Show>
  );
}
