import { createMemo, createSignal, For, Show } from "solid-js";

import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { type TimeRange, timeRange } from "../url";
import { Calendar } from "./Calendar";
import { choices, type Parsed, parseSpan, parseTime } from "./parse";
import { bounds, clockText, dateText, midnight, moving, wholeDays } from "./range";
import { localName, setUtc, utc, zone } from "./zone";

import styles from "./TimePicker.module.css";

const PROBLEMS = { unknown: "Unknown time", future: "In the future" };

const same = (a: TimeRange, b: TimeRange) => timeRange(a).equal(a, b);

/** Every way to choose a range. It mounts when the picker opens, so it starts fresh each time. */
export function Choices(props: { range: TimeRange; apply: (range: TimeRange) => void }) {
  const list = uniqueId("ranges");
  const now = Date.now();
  const [text, setText] = createSignal("");
  // Which choice the arrow keys are on. Null is the best match, or the current range.
  const [picked, setPicked] = createSignal<number | null>(null);
  // The first of two days chosen in the calendar.
  const [pending, setPending] = createSignal<number | null>(null);
  const [month, setMonth] = createSignal<number | null>(null);
  const [edited, setEdited] = createSignal<{ from: string; to: string } | null>(null);
  let start!: HTMLInputElement;
  let end!: HTMLInputElement;

  const options = createMemo(() => choices(text(), now, zone()));
  const current = () => options().findIndex((each) => same(each.range, props.range));
  const active = () => picked() ?? (text().trim() ? 0 : current());
  /** The range the fields and the calendar show. */
  const shown = createMemo((): TimeRange => {
    const day = pending();
    if (day !== null) {
      return { kind: "absolute", startMs: day, endMs: midnight(day, zone(), 1) };
    }
    return options()[active()]?.range ?? props.range;
  });
  const fields = () => {
    const typed = edited();
    if (typed) {
      return typed;
    }
    const at = zone();
    const { from, to } = bounds(shown(), now, at);
    if (wholeDays(from, to, at)) {
      return { from: dateText(from, now, at), to: dateText(to - 1, now, at) };
    }
    const time = (ms: number) => `${dateText(ms, now, at)} ${clockText(ms, to - from, at)}`;
    return { from: time(from), to: moving(shown()) ? "now" : time(to) };
  };
  const selected = () => {
    const { from, to } = bounds(shown(), now, zone());
    return { from: midnight(from, zone()), to: midnight(to - 1, zone()) };
  };
  const reset = () => {
    setPicked(null);
    setPending(null);
    setMonth(null);
    setEdited(null);
  };

  function type(event: KeyboardEvent) {
    const count = options().length;
    if (event.key === "Enter") {
      event.preventDefault();
      const choice = options()[active()];
      if (choice) {
        props.apply(choice.range);
      }
    } else if ((event.key === "ArrowDown" || event.key === "ArrowUp") && count > 0) {
      event.preventDefault();
      const from = active();
      const next = event.key === "ArrowDown" ? from + 1 : from < 0 ? count - 1 : from - 1;
      reset();
      setPicked((next + count) % count);
    }
  }

  function choose(day: number) {
    const first = pending();
    if (first === null) {
      setText("");
      reset();
      setPending(day);
      setMonth(day);
      return;
    }
    const [from, to] = [Math.min(first, day), Math.max(first, day)];
    const endMs = Math.min(now, midnight(to, zone(), 1));
    props.apply({ kind: "absolute", startMs: from, endMs });
  }

  function submit(event: SubmitEvent) {
    event.preventDefault();
    const { from, to } = fields();
    const range: Parsed = edited() ? parseSpan(from, to, now, zone()) : shown();
    if (typeof range !== "string") {
      props.apply(range);
      return;
    }
    // Blame the start unless it reads on its own.
    const good = typeof parseSpan(from, "now", now, zone()) !== "string";
    const field = good ? end : start;
    const late = good && parseSpan(to, "now", now, zone()) !== "unknown";
    field.setCustomValidity(late ? "Choose an end after the start" : PROBLEMS[range]);
    field.reportValidity();
  }
  const edit = () => {
    start.setCustomValidity("");
    end.setCustomValidity("");
    setPending(null);
    setEdited({ from: start.value, to: end.value });
  };

  return (
    <div class={styles.choices}>
      <div class={styles.top}>
        <input
          role="combobox"
          aria-label="Type a time"
          aria-expanded={aria(options().length > 0)}
          aria-controls={list}
          aria-activedescendant={options()[active()] ? `${list}-${active()}` : undefined}
          autocomplete="off"
          spellcheck={false}
          placeholder="45m, yesterday 2-3pm"
          value={text()}
          onInput={(event) => {
            setText(event.currentTarget.value);
            reset();
          }}
          onKeyDown={type}
        />
        <div role="group" aria-label="Time zone" class={styles.zones}>
          <For each={[false, true]}>
            {(universal) => (
              <button
                type="button"
                aria-pressed={aria(utc() === universal)}
                onClick={() => {
                  setUtc(universal);
                  reset();
                }}
              >
                {universal ? "UTC" : `Local (${localName(now)})`}
              </button>
            )}
          </For>
        </div>
      </div>
      <div class={styles.calendar}>
        <form onSubmit={submit}>
          <label>
            From
            <input
              ref={(input) => {
                start = input;
              }}
              autocomplete="off"
              spellcheck={false}
              value={fields().from}
              onInput={edit}
            />
          </label>
          <label>
            To
            <input
              ref={(input) => {
                end = input;
              }}
              autocomplete="off"
              spellcheck={false}
              value={fields().to}
              onInput={edit}
            />
          </label>
          <Button type="submit" variant="primary">
            Apply
          </Button>
        </form>
        <Calendar
          month={month() ?? bounds(shown(), now, zone()).to - 1}
          selected={selected()}
          now={now}
          zone={zone()}
          show={setMonth}
          choose={choose}
        />
      </div>
      <Show
        when={options().length > 0}
        fallback={
          <div class={styles.list}>
            <p role="status">
              {PROBLEMS[parseTime(text(), now, zone()) === "future" ? "future" : "unknown"]}
            </p>
          </div>
        }
      >
        <div id={list} role="listbox" aria-label="Ranges" class={styles.list}>
          <For each={options()}>
            {(choice, i) => (
              // The text box keeps focus and handles Enter.
              // oxlint-disable-next-line jsx-a11y/click-events-have-key-events
              <div
                id={`${list}-${i()}`}
                role="option"
                tabindex="-1"
                aria-selected={aria(i() === active())}
                data-current={i() === current() ? "" : undefined}
                onClick={() => props.apply(choice.range)}
              >
                <span>{choice.label}</span>{" "}
                <Show when={choice.hint}>
                  <kbd>{choice.hint}</kbd>
                </Show>
              </div>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}
