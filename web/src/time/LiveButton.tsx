import { Show } from "solid-js";

import { usePageKeys } from "../shell/pageKeys";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { clockText } from "./range";
import { zone } from "./zone";

import styles from "./TimePicker.module.css";

/** Shows whether a page follows new data. `paused` is when it stopped, in epoch milliseconds. */
export function LiveButton(props: { fixed?: boolean; paused: number | null; toggle: () => void }) {
  const live = () => !props.fixed && props.paused === null;
  const label = () => {
    if (props.fixed) {
      return "Go live";
    }
    return props.paused === null ? "Live" : `Paused ${clockText(props.paused, 60_000, zone())}`;
  };
  usePageKeys("Time", [{ key: "l", title: "Pause or go live", run: () => props.toggle() }]);
  return (
    <Button
      class={styles.live}
      aria-pressed={aria(live())}
      title={live() ? "Pause (L)" : "Go live (L)"}
      onClick={() => props.toggle()}
    >
      <Show when={!props.fixed}>
        <i aria-hidden="true" />
      </Show>
      {label()}
    </Button>
  );
}
