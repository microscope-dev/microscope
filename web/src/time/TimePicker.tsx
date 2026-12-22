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

interface RangeProps {
  range: TimeRange;
  change: (range: TimeRange) => void;
  /** When live data was paused, in epoch milliseconds. */
  paused: number | null;
}

const nowOf = (props: RangeProps) => props.paused ?? Date.now();
const beside = (props: RangeProps, direction: -1 | 1) =>
  step(props.range, direction, nowOf(props), zone());

function go(props: RangeProps, range: TimeRange | null) {
  if (range) {
    props.change(range);
  }
}

/** Chooses a time range and steps through it. */
export function RangePicker(
  props: RangeProps & {
    /** What the panel lines up with, when not these buttons. */
    anchor?: () => HTMLElement | undefined;
    /** Receives the panel, for opening it from elsewhere. */
    panel?: (panel: HTMLElement) => void;
    /** The page's keys work, so name them on hover. */
    keys?: boolean;
  },
) {
  const [open, setOpen] = createSignal(false);
  let group: HTMLDivElement | undefined;
  let panel: HTMLElement | undefined;
  const label = () => rangeText(props.range, nowOf(props), zone());
  const length = () => {
    const { from, to } = bounds(props.range, nowOf(props), zone());
    return moving(props.range) ? "" : lengthText(to - from);
  };
  return (
    <div
      ref={(element) => {
        group = element;
      }}
      class={styles.group}
    >
      <Button
        aria-label="Earlier"
        title={props.keys ? "Earlier (,)" : "Earlier"}
        disabled={!beside(props, -1)}
        onClick={() => go(props, beside(props, -1))}
      >
        <Icon path="M14 6l-6 6 6 6" />
      </Button>
      <Popover
        title="Choose a time range"
        placement="bottom-end"
        anchor={() => props.anchor?.() ?? group}
        triggerClass={styles.trigger}
        panelClass={styles.panel}
        panel={(element) => {
          panel = element;
          props.panel?.(element);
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
        title={props.keys ? "Later (.)" : "Later"}
        disabled={!beside(props, 1)}
        onClick={() => go(props, beside(props, 1))}
      >
        <Icon path="M10 6l6 6-6 6" />
      </Button>
    </div>
  );
}

/** Chooses the time a page shows, with keys to step through it, and follows or pauses live data. */
export function TimePicker(props: RangeProps & { pause: (at: number | null) => void }) {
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
    { key: ",", title: "Show earlier", run: () => go(props, beside(props, -1)) },
    { key: ".", title: "Show later", run: () => go(props, beside(props, 1)) },
    {
      key: "z",
      title: "Zoom out",
      run: () => go(props, widen(props.range, nowOf(props), zone())),
    },
  ]);
  usePageCommands(() => [zoneCommand()]);

  return (
    <div
      ref={(element) => {
        controls = element;
      }}
      class={styles.controls}
      role="group"
      aria-label="Time"
    >
      <RangePicker
        range={props.range}
        change={props.change}
        paused={props.paused}
        keys
        anchor={() => controls}
        panel={(element) => {
          panel = element;
        }}
      />
      <LiveButton fixed={!moving(props.range)} paused={props.paused} toggle={toggleLive} />
    </div>
  );
}
