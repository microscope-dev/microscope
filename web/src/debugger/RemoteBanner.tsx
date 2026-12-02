import { Show } from "solid-js";

import { Button } from "../ui/Button";
import type { RemoteSession } from "./remote";

import styles from "./RemoteBanner.module.css";

/** Round trips under this feel instant; over it, stepping will feel slow. */
const SLOW_MS = 150;

/** Says which machine and process a remote session is on, how far away it is, and lets go. */
export function RemoteBanner(props: {
  info: RemoteSession;
  rtt: number | null;
  ended: boolean;
  detaching: boolean;
  onDetach?: () => void;
}) {
  const rtt = () => (props.rtt === null ? "measuring" : `${Math.round(props.rtt)} ms`);
  return (
    <section class={styles.banner} aria-label="Remote session" data-ended={props.ended}>
      <span class={styles.text}>
        Remote: <strong>{props.info.hostname}</strong>, process{" "}
        <span class={styles.mono}>{props.info.pid}</span>
      </span>
      <span
        class={styles.text}
        data-slow={props.rtt !== null && props.rtt > SLOW_MS}
        data-testid="remote-rtt"
      >
        Round trip {rtt()}
      </span>
      <span class={[styles.text, styles.who]}>Started by {props.info.started_by}</span>
      <Show when={props.onDetach && !props.ended}>
        <Button
          variant="danger"
          class={styles.detach}
          disabled={props.detaching}
          onClick={() => props.onDetach?.()}
          title="Let go of the process; it keeps running"
        >
          {props.detaching ? "Detaching…" : "Detach"}
        </Button>
      </Show>
    </section>
  );
}
