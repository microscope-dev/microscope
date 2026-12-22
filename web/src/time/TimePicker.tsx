import { createEffect, createSignal, flush, Show } from "solid-js";

import { usePageCommands } from "../shell/pageCommands";
import { usePageKeys } from "../shell/pageKeys";
import { Button } from "../ui/Button";
import { Popover } from "../ui/Popover";
import type { TimeRange } from "../url";
import { Choices } from "./Choices";
import { Icon } from "./Icon";
import { LiveButton } from "./LiveButton";
import { bounds, DEFAULT_RANGE, lengthText, moving, rangeText, step, widen } from "./range";
import { utc, zone, zoneCommand } from "./zone";

import styles from "./TimePicker.module.css";

/** Chooses the time a page shows, steps through it, and follows or pauses live data. */
export function TimePicker(props: {
  range: TimeRange;
  change: (range: TimeRange) => void;
  /** When live data was paused, in epoch milliseconds. */
  paused: number | null;
  pause: (at: number | null) => void;
}) {
  const [open, setOpen] = createSignal(false);
  let controls: HTMLDivElement | undefined;
  let panel: HTMLElement | undefined;
  // What Go live returns to.
  let live = DEFAULT_RANGE;
  createEffect(
    () => props.range,
    (range) => {
      if (moving(range)) {
        live = range;
      }
    },
  );

  const now = () => props.paused ?? Date.now();
  const beside = (direction: -1 | 1) => step(props.range, direction, now(), zone());
  const go = (range: TimeRange | null) => {
    if (range) {
      props.change(range);
    }
  };
  const toggleLive = () => {
    if (moving(props.range)) {
      props.pause(props.paused === null ? Date.now() : null);
    } else {
      props.change(live);
    }
  };
  const toggle = () => {
    panel?.togglePopover();
    // The popover takes focus a moment after it opens, which would lose what is typed right away.
    flush();
    panel?.querySelector("input")?.focus();
  };
  usePageKeys("Time", [
    { key: "t", title: "Change time range", run: toggle },
    { key: ",", title: "Show earlier", run: () => go(beside(-1)) },
    { key: ".", title: "Show later", run: () => go(beside(1)) },
    { key: "z", title: "Zoom out", run: () => go(widen(props.range, now(), zone())) },
  ]);
  usePageCommands(() => [zoneCommand()]);

  const label = () => rangeText(props.range, now(), zone());
  const length = () => {
    const { from, to } = bounds(props.range, now(), zone());
    return moving(props.range) ? "" : lengthText(to - from);
  };
  return (
    <div
      ref={(element) => {
        controls = element;
      }}
      class={styles.controls}
      role="group"
      aria-label="Time"
    >
      <div class={styles.group}>
        <Button
          aria-label="Earlier"
          title="Earlier (,)"
          disabled={!beside(-1)}
          onClick={() => go(beside(-1))}
        >
          <Icon path="M14 6l-6 6 6 6" />
        </Button>
        <Popover
          title="Choose a time range"
          placement="bottom-end"
          anchor={() => controls}
          triggerClass={styles.trigger}
          panelClass={styles.panel}
          panel={(element) => {
            panel = element;
          }}
          onToggle={setOpen}
          label={
            <>
              <Icon path="M12 7v5l3 2 M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0" />
              <span>{label()}</span>{" "}
              <Show when={length()}>
                <small>{length()}</small>
              </Show>{" "}
              <Show when={utc()}>
                <small>UTC</small>
              </Show>
              <Icon path="M6 9l6 6 6-6" />
            </>
          }
        >
          <Show when={open()}>
            <Choices
              range={props.range}
              apply={(range) => {
                panel?.hidePopover();
                if (JSON.stringify(range) !== JSON.stringify(props.range)) {
                  props.change(range);
                }
              }}
            />
          </Show>
        </Popover>
        <Button
          aria-label="Later"
          title="Later (.)"
          disabled={!beside(1)}
          onClick={() => go(beside(1))}
        >
          <Icon path="M10 6l6 6-6 6" />
        </Button>
      </div>
      <LiveButton fixed={!moving(props.range)} paused={props.paused} toggle={toggleLive} />
    </div>
  );
}
