import { createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import { fetchSessions, keepSession, type Session, unpinSession } from "../fleet/saved";
import { Section } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { toast } from "../ui/Toast";
import { fetchStorage, type Owner, type Storage, updateStorage } from "./api";
import { bytes, Input, ReadOnly, useDataAction } from "./parts";

import styles from "../orgs/orgs.module.css";

/** A whole number in a range, or a sentence saying what is wrong. */
function wholeIn(label: string, raw: string, min: number, max: number): number {
  const value = Number(raw);
  if (raw.trim() === "" || !Number.isInteger(value) || value < min || value > max) {
    throw new Error(`${label} must be a whole number from ${min} to ${max}.`);
  }
  return value;
}

function Retention(props: {
  owner: Owner;
  data: Storage;
  onSaved: (next: Storage) => void;
  onRefused: () => Promise<void>;
}) {
  const [detail, setDetail] = createSignal(untrack(() => String(props.data.detailDays)));
  const [sums, setSums] = createSignal(untrack(() => String(props.data.sumsMonths)));
  const [sessions, setSessions] = createSignal(untrack(() => String(props.data.sessionDays)));
  const save = useDataAction(props.onRefused, async () => {
    const next = await updateStorage(props.owner, {
      detailDays: wholeIn("Detail retention", detail(), 1, 365),
      sumsMonths: wholeIn("Summary retention", sums(), 1, 60),
      sessionDays: wholeIn("Session retention", sessions(), 1, 365),
    });
    props.onSaved(next);
    toast({ message: "Retention saved.", tone: "ok" });
  });
  return (
    <Section title="Retention">
      <p class={styles.muted}>
        Full detail is kept for a short time; per-minute summaries last much longer. Sessions keep
        their data until they expire, unless someone pins them.
      </p>
      <Show
        when={props.data.isOwner}
        fallback={
          <>
            <ul class={styles.list} aria-label="Retention">
              <li class={styles.row}>Full detail: {props.data.detailDays} days</li>
              <li class={styles.row}>Summaries: {props.data.sumsMonths} months</li>
              <li class={styles.row}>Sessions: {props.data.sessionDays} days</li>
            </ul>
            <ReadOnly>Only owners can change retention.</ReadOnly>
          </>
        }
      >
        <form
          novalidate
          class={styles.actions}
          onSubmit={(event) => {
            event.preventDefault();
            void save.start();
          }}
        >
          <Input
            label="Full detail (days)"
            type="number"
            min={1}
            max={365}
            value={detail()}
            onInput={setDetail}
          />
          <Input
            label="Summaries (months)"
            type="number"
            min={1}
            max={60}
            value={sums()}
            onInput={setSums}
          />
          <Input
            label="Sessions (days)"
            type="number"
            min={1}
            max={365}
            value={sessions()}
            onInput={setSessions}
          />
          <Button type="submit" variant="primary" aria-disabled={aria(save.busy())}>
            Save retention
          </Button>
        </form>
        <FormError error={save.error()} />
      </Show>
    </Section>
  );
}

function Usage(props: { data: Storage }) {
  const share = () =>
    props.data.pinCapBytes === 0
      ? 0
      : Math.min(100, Math.round((props.data.pinnedBytes / props.data.pinCapBytes) * 100));
  return (
    <Section title="Pinned sessions">
      <p class={styles.muted}>
        {props.data.pinnedSessionCount === 1
          ? "1 pinned session uses"
          : `${props.data.pinnedSessionCount} pinned sessions use`}{" "}
        {bytes(props.data.pinnedBytes)} of {bytes(props.data.pinCapBytes)}.
      </p>
      <meter
        class={styles.meter}
        aria-label="Pinned storage used"
        min={0}
        max={100}
        value={share()}
      >
        {share()}%
      </meter>
    </Section>
  );
}

const DAY = 86_400;

/** Whether a session holds its data, and until when. */
function standing(session: Session, nowMs: number): string {
  if (session.pinStatus === "pinned") {
    return `Pinned · ${bytes(session.pinnedBytes)}`;
  }
  if (session.keptAt !== null || session.expiresAt === null) {
    return "Kept · data follows retention";
  }
  const days = Math.max(0, Math.round((session.expiresAt - nowMs / 1000) / DAY));
  return days <= 1 ? "Expires within a day" : `Expires in ${days} days`;
}

/**
 * Investigation sessions with their keep and unpin controls. Services lets a session's owner and
 * the org's owners change it; everyone else sees it read only.
 */
function Sessions(props: { owner: Owner; isOwner: boolean; onChanged: () => Promise<void> }) {
  const load = useLoad(async () => (await fetchSessions(props.owner ?? 0)).sessions);
  const changed = async () => {
    await Promise.all([load.reload(), props.onChanged()]);
  };
  const act = useDataAction(changed, async (run: () => Promise<unknown>, done: string) => {
    await run();
    await changed();
    toast({ message: done, tone: "ok" });
  });
  return (
    <Section title="Investigation sessions">
      <p class={styles.muted}>
        A session expires after the retention above unless someone keeps it. Pinning holds its
        recorded data too; open a session to see how much pinning would hold before you pin it.
      </p>
      <Loaded load={load} what="sessions">
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={<p class={styles.muted}>No sessions yet. Start one from a dashboard.</p>}
          >
            <ul class={styles.list} aria-label="Investigation sessions">
              <For each={list()}>
                {(each) => (
                  <li class={styles.row}>
                    <span class={styles.grow}>
                      <a href={`/app/profiler/sessions/${each.id}`}>
                        {each.name ?? `Session ${each.id}`}
                      </a>
                      <span class={styles.muted}>
                        {standing(each, Date.now())} · by {each.ownerUsername}
                      </span>
                    </span>
                    <Show
                      when={each.isOwner || props.isOwner}
                      fallback={<span class={styles.muted}>View only</span>}
                    >
                      <Show when={each.pinStatus === "pinned"}>
                        <Button
                          aria-disabled={aria(act.busy())}
                          onClick={() => void act.start(() => unpinSession(each.id), "Unpinned.")}
                        >
                          Unpin
                        </Button>
                      </Show>
                      <Show when={each.keptAt === null && each.pinStatus !== "pinned"}>
                        <Button
                          aria-disabled={aria(act.busy())}
                          onClick={() =>
                            void act.start(() => keepSession(each.id, "", false), "Kept.")
                          }
                        >
                          Keep
                        </Button>
                      </Show>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
      <FormError error={act.error()} />
    </Section>
  );
}

/** How long recorded data is kept, and how much pinned sessions hold. */
export function StorageTab(props: { owner: Owner }) {
  const load = useLoad(() => fetchStorage(props.owner));
  return (
    <Loaded load={load} what="storage settings">
      {(data) => {
        // Saving answers with the new settings, so the page shows them without asking again.
        // A reload replaces them with what services has.
        const [current, setCurrent] = createSignal(data);
        return (
          <>
            <Retention
              owner={props.owner}
              data={current()}
              onSaved={setCurrent}
              onRefused={load.reload}
            />
            <Usage data={current()} />
            <Sessions
              owner={props.owner}
              isOwner={current().isOwner}
              onChanged={async () => {
                setCurrent(await fetchStorage(props.owner));
              }}
            />
          </>
        );
      }}
    </Loaded>
  );
}
