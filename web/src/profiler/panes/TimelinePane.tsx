import { createMemo } from "solid-js";

import { Timeline } from "../../charts/timeline/Timeline";
import { createLoad } from "../async";
import {
  NS_PER_MS,
  threadLanes,
  type TimelineAnswer,
  windowOf,
  zoneLanes,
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
 * time window that filters every other pane; Escape or the scope bar's chip clears it.
 */
export function TimelinePane(props: { session: Session }) {
  const session = props.session;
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
    const source = session.shown().capture.source;
    const [timeline, zones] = await Promise.all([
      source.query<TimelineAnswer>("profileTimeline", { ...params, buckets: BUCKETS }),
      source.query<ZonesAnswer>("profileZones", { profile: params.profile, width: BUCKETS * 2 }),
    ]);
    const threads = session.shown().capture.summary.threads;
    return [
      ...threadLanes(timeline.value, threads),
      ...zoneLanes(zones.value, zones.binary, threads),
    ];
  });
  const selection = createMemo(() => {
    const range = session.query().range;
    return range ? { x0: range.start / NS_PER_MS, x1: range.end / NS_PER_MS } : null;
  });

  return (
    <div class={styles.split}>
      <p class={styles.hint}>Drag across the lanes to filter the other panes to that time.</p>
      <Answered state={state()} label="the timeline">
        {(lanes) => (
          <div class={styles.chartBox}>
            <Timeline
              label={`Threads of ${session.shown().capture.name} over time`}
              lanes={lanes()}
              selection={selection()}
              onSelect={(range) => session.set({ range: windowOf(range) })}
            />
          </div>
        )}
      </Answered>
    </div>
  );
}
