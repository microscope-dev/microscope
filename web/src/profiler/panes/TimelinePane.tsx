import { onCleanup } from "solid-js";

import { Visualization } from "../../dashboards/Visualization";
import { createTimeSelection } from "../../time/drag";
import { Sandbox } from "../../visualize/sandbox";
import { createLoad } from "../async";
import {
  threadSpans,
  type TimelineAnswer,
  timelineRows,
  zoneSpans,
  type ZonesAnswer,
} from "../lanes";
import type { Session } from "../session";
import { profileQuery, transformsOf } from "../state";
import { Answered } from "./common";

import styles from "../profiler.module.css";

/** Buckets across the capture; enough for a wide screen without bloating the answer. */
const BUCKETS = 600;

/**
 * Each thread over the whole capture: on-CPU, off-CPU, syscalls, and zones. Dragging brushes a
 * time window for the capture drill-downs.
 */
export function TimelinePane(props: { session: Session }) {
  const session = props.session;
  const sandbox = new Sandbox("/visualizer-frame");
  onCleanup(() => sandbox.dispose());

  // The whole capture always shows, so the brush can widen as well as narrow.
  const whole = () =>
    profileQuery({
      profile: session.shown().capture.id,
      base: null,
      granularity: session.query().g,
      transforms: transformsOf(session.query().tf),
      range: null,
    });
  const state = createLoad(whole, async (params) => {
    const { source, summary } = session.captureFor(params);
    const [timeline, zones] = await Promise.all([
      source.query<TimelineAnswer>("profileTimeline", { ...params, buckets: BUCKETS }),
      source.query<ZonesAnswer>("profileZones", { profile: params.profile, width: BUCKETS * 2 }),
    ]);
    const { threads } = summary;
    return timelineRows([
      ...threadSpans(timeline.value, threads),
      ...zoneSpans(zones.value, zones.binary, threads),
    ]);
  });

  const selection = createTimeSelection({
    select: ({ from, to }) => {
      const start = Math.max(0, Number(from));
      const end = Number(to);
      session.set({ range: end > start ? { start, end } : null });
    },
    widen: () => session.set({ range: null }),
  });

  const rangeHint = () => {
    const range = session.query().range;
    return range ? `Filtered window: ${range.start}–${range.end} ns` : undefined;
  };

  return (
    <div class={styles.split}>
      <p class={styles.hint}>Drag across the lanes to filter the capture details to that time.</p>
      <Answered state={state()} label="the timeline">
        {(rows) => (
          <div
            class={styles.chartBox}
            role="region"
            aria-label={`Threads of ${session.shown().capture.name} over time`}
          >
            <Visualization
              sandbox={sandbox}
              data={rows()}
              view="timeline"
              selection={selection}
              viewportHeight={240}
              hint={rangeHint()}
              select={() => {}}
            />
          </div>
        )}
      </Answered>
    </div>
  );
}
