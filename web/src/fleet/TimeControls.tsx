import { createSignal, Show } from "solid-js";

import type { Scope } from "../dashboards/sql";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { Menu, type MenuEntry } from "../ui/Menu";
import { timeRange } from "../url";

import fleet from "./fleet.module.css";
import styles from "./TimeControls.module.css";

const presets = new Map([
  [300, "Last 5 min"],
  [900, "Last 15 min"],
  [1800, "Last 30 min"],
  [3600, "Last hour"],
  [21600, "Last 6 hours"],
  [86400, "Last 24 hours"],
  [604800, "Last 7 days"],
]);
const codec = timeRange({ kind: "relative", seconds: 3600 });
const nsPerMs = 1_000_000n;
// URLs start at the epoch; services take signed 64-bit nanoseconds.
const maxMs = Number(((1n << 63n) - 1n) / nsPerMs);
const utc = (ms: number) => new Date(ms).toISOString().slice(0, -1);

function Icon(props: { path: string }) {
  return (
    <svg
      aria-hidden="true"
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.8"
      stroke-linecap="round"
      stroke-linejoin="round"
    >
      <path d={props.path} />
    </svg>
  );
}

export function TimeControls(props: {
  scope: Scope;
  change: (scope: Scope) => void;
  live: boolean;
  follow: (value: boolean) => void;
  refresh: () => void;
}) {
  const [open, setOpen] = createSignal(false);
  const [error, setError] = createSignal("");
  let from!: HTMLInputElement;
  let to!: HTMLInputElement;

  const fixed = () => props.scope.fromNs !== undefined && props.scope.toNs !== undefined;
  const seconds = () => props.scope.seconds ?? 3600;
  function bounds() {
    const { fromNs, toNs } = props.scope;
    if (fromNs !== undefined && toNs !== undefined) {
      return { start: Number(BigInt(fromNs) / nsPerMs), end: Number(BigInt(toNs) / nsPerMs) };
    }
    const end = Date.now();
    return { start: end - seconds() * 1000, end };
  }

  function label() {
    if (!fixed())
      return (
        presets.get(seconds()) ?? `Last ${codec.format({ kind: "relative", seconds: seconds() })}`
      );
    const { start, end } = bounds();
    const length = end - start < 1000 ? 23 : end - start < 60000 ? 19 : 16;
    const stamp = (ms: number) => utc(ms).slice(0, length).replace("T", " ");
    return `${stamp(start)} – ${stamp(end)} UTC`;
  }

  function relative(duration: number) {
    const scope = { ...props.scope, seconds: duration };
    delete scope.fromNs;
    delete scope.toNs;
    props.change(scope);
  }

  function toggle() {
    if (!props.live && fixed()) {
      const { start, end } = bounds();
      const duration = Math.ceil((end - start) / 1000);
      const encoded = codec.format({ kind: "relative", seconds: duration });
      relative(codec.parse(encoded) && duration * 1000 <= Date.now() ? duration : 3600);
    }
    props.follow(!props.live);
  }

  function absolute(start: number, end: number) {
    const scope = {
      ...props.scope,
      fromNs: String(BigInt(start) * nsPerMs),
      toNs: String(BigInt(end) * nsPerMs),
    };
    delete scope.seconds;
    props.follow(false);
    props.change(scope);
  }

  function adjacent(direction: -1 | 1) {
    const { start, end } = bounds();
    const shift = direction * (end - start);
    if (start >= end || start + shift < 0 || end + shift > maxMs) return null;
    return () => absolute(start + shift, end + shift);
  }

  function custom() {
    const { start, end } = bounds();
    from.valueAsNumber = Math.max(0, start);
    to.valueAsNumber = Math.min(maxMs, end);
    setError("");
    setOpen(true);
  }

  const items = (): MenuEntry[] => [
    ...Array.from(presets, ([duration, name]): MenuEntry => ({
      kind: "radio",
      id: String(duration),
      label: name,
      checked: !fixed() && seconds() === duration,
      run: () => relative(duration),
    })),
    { kind: "separator", id: "divider" },
    { kind: "item", id: "custom", label: "Custom range…", run: custom },
  ];

  return (
    <div class={styles.controls}>
      <div class={styles.group}>
        <Button
          aria-label="Previous window"
          title="Previous window"
          disabled={!adjacent(-1)}
          onClick={() => adjacent(-1)?.()}
        >
          <Icon path="M14 6l-6 6 6 6" />
        </Button>
        <Menu
          items={items()}
          label={
            <>
              <Icon path="M12 7v5l3 2 M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0" />
              <span title={label()}>{label()}</span>
              <Icon path="M6 9l6 6 6-6" />
            </>
          }
        />
        <Button
          aria-label="Next window"
          title="Next window"
          disabled={!adjacent(1)}
          onClick={() => adjacent(1)?.()}
        >
          <Icon path="M10 6l6 6-6 6" />
        </Button>
      </div>
      <Button aria-pressed={aria(props.live)} onClick={toggle}>
        <Icon path={props.live ? "M8 5v14M16 5v14" : "M7 4l12 8-12 8Z"} />
        {props.live ? "Live · 5s" : "Live"}
      </Button>
      <Button aria-label="Refresh" title="Refresh" onClick={() => props.refresh()}>
        <Icon path="M20 10a8 8 0 1 0-1 7 M20 4v6h-6" />
      </Button>
      <Dialog open={open()} onClose={() => setOpen(false)} title="Custom range · UTC">
        <form
          class={fleet.dialogForm}
          onSubmit={(event) => {
            event.preventDefault();
            if (to.valueAsNumber <= from.valueAsNumber) {
              setError("Choose an end after the start.");
              return;
            }
            absolute(from.valueAsNumber, to.valueAsNumber);
            setOpen(false);
          }}
        >
          <label class={fleet.field}>
            From
            <input
              data-autofocus
              ref={(input) => {
                from = input;
              }}
              type="datetime-local"
              required
              step="0.001"
              min={utc(0)}
              max={utc(maxMs)}
            />
          </label>
          <label class={fleet.field}>
            To
            <input
              ref={(input) => {
                to = input;
              }}
              type="datetime-local"
              required
              step="0.001"
              min={utc(0)}
              max={utc(maxMs)}
            />
          </label>
          <Show when={error()}>
            <p role="alert" class={fleet.warn}>
              {error()}
            </p>
          </Show>
          <div class={fleet.actions}>
            <Button onClick={() => setOpen(false)}>Cancel</Button>
            <Button type="submit" variant="primary">
              Apply range
            </Button>
          </div>
        </form>
      </Dialog>
    </div>
  );
}
