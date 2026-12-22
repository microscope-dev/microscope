import { Show } from "solid-js";

import { usePageCommands } from "../shell/pageCommands";
import { usePageKeys } from "../shell/pageKeys";
import { Button } from "../ui/Button";
import type { TimeRange } from "../url";
import { bounds, rangeText } from "./range";
import { zone, zoneCommand, zoneName } from "./zone";

/** A range with the name its zone had at the start. */
function text(range: TimeRange): string {
  const { from } = bounds(range, Date.now(), zone());
  return `${rangeText(range, Date.now(), zone())} ${zoneName(BigInt(from) * 1_000_000n)}`;
}

/** The time a recording or investigation shows, with a way back to all of it after zooming in. */
export function FixedRange(props: { range: TimeRange | null; zoomed: boolean; reset: () => void }) {
  const reset = () => {
    if (props.zoomed) {
      props.reset();
    }
  };
  usePageKeys("Time", [{ key: "z", title: "Zoom out", run: reset }]);
  usePageCommands(() => [zoneCommand()]);
  return (
    <>
      <Show when={props.range}>{(range) => <span>{text(range())}</span>}</Show>
      <Show when={props.zoomed}>
        <Button title="Zoom out (Z)" onClick={reset}>
          Reset zoom
        </Button>
      </Show>
    </>
  );
}
