import { createSignal, flush, For } from "solid-js";

import { aria } from "../ui/focus";
import { Icon } from "./Icon";
import { midnight, monthName } from "./range";
import type { Zone } from "./zone";

import styles from "./TimePicker.module.css";

const WEEKDAYS = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
/** Six weeks hold any month, so the calendar is always as tall. */
const CELLS = 42;
const ARROWS = new Map([
  ["ArrowLeft", -1],
  ["ArrowRight", 1],
  ["ArrowUp", -7],
  ["ArrowDown", 7],
]);

/** One month of days up to today. Arrow keys move between them, across months too. */
export function Calendar(props: {
  /** Any instant in the month to show. */
  month: number;
  /** The first and last selected days, as their midnights. */
  selected: { from: number; to: number };
  now: number;
  zone: Zone;
  show: (month: number) => void;
  choose: (day: number) => void;
}) {
  const [focused, setFocused] = createSignal<number | null>(null);
  let grid: HTMLDivElement | undefined;

  const today = () => midnight(props.now, props.zone);
  const shown = () => props.zone.parts(props.month);
  const month = (step: number) => props.zone.at(shown().year, shown().month + step, 1);
  const cells = () => {
    const { year, month: index } = shown();
    const blank = (props.zone.parts(month(0)).weekday + 6) % 7;
    return Array.from({ length: CELLS }, (_, i) => {
      const day = props.zone.at(year, index, 1 + i - blank);
      return props.zone.parts(day).month === index ? day : null;
    });
  };
  // Tab stops at one day: the focused one, the end of the range, or the last that can be chosen.
  const stop = () => {
    const days = cells().filter((day) => day !== null && day <= today());
    return [focused(), props.selected.to].find((day) => days.includes(day)) ?? days.at(-1);
  };

  const move = (event: KeyboardEvent) => {
    const days = ARROWS.get(event.key);
    const from = stop();
    if (days === undefined || from === undefined || from === null) {
      return;
    }
    event.preventDefault();
    const next = midnight(from, props.zone, days);
    if (next > today() || next < 0) {
      return;
    }
    setFocused(next);
    if (props.zone.parts(next).month !== shown().month) {
      props.show(next);
    }
    flush();
    grid?.querySelector<HTMLElement>(`[data-day="${next}"]`)?.focus();
  };

  return (
    <>
      <div class={styles.month}>
        <button type="button" aria-label="Previous month" onClick={() => props.show(month(-1))}>
          <Icon path="M14 6l-6 6 6 6" />
        </button>
        <strong aria-live="polite">
          {monthName(shown().month)} {shown().year}
        </strong>
        <button
          type="button"
          aria-label="Next month"
          disabled={month(1) > props.now}
          onClick={() => props.show(month(1))}
        >
          <Icon path="M10 6l6 6-6 6" />
        </button>
      </div>
      <div
        ref={(element) => {
          grid = element;
        }}
        class={styles.days}
        role="group"
        aria-label="Days"
      >
        <For each={WEEKDAYS}>{(name) => <span aria-hidden="true">{name}</span>}</For>
        <For each={cells()}>
          {(day) =>
            day === null ? (
              <span />
            ) : (
              <button
                type="button"
                data-day={day}
                data-within={
                  day >= props.selected.from && day <= props.selected.to ? "" : undefined
                }
                aria-label={`${monthName(shown().month)} ${props.zone.parts(day).day}`}
                aria-pressed={aria(day === props.selected.from || day === props.selected.to)}
                aria-current={day === today() ? "date" : undefined}
                disabled={day > today()}
                tabindex={day === stop() ? 0 : -1}
                onKeyDown={move}
                onClick={() => props.choose(day)}
              >
                {props.zone.parts(day).day}
              </button>
            )
          }
        </For>
      </div>
    </>
  );
}
