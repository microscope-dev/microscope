import { createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import { fetchSessions, keepSession, type Session, unpinSession } from "../fleet/saved";
import { profilerSession } from "../links";
import { Section } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { toast } from "../ui/Toast";
import { fetchStorage, type Owner, type Storage, updateStorage } from "./api";
import { bytes, ReadOnly, SavedBadge, useDataAction, useSavedFlash } from "./parts";

import styles from "../orgs/orgs.module.css";

/** A whole number in a range, or a sentence saying what is wrong. */
function wholeIn(label: string, raw: string, min: number, max: number): number {
  const value = Number(raw);
  if (raw.trim() === "" || !Number.isInteger(value) || value < min || value > max) {
    throw new Error(`${label} must be a whole number from ${min} to ${max}.`);
  }
  return value;
}

function RetentionField(props: {
  label: string;
  min: number;
  max: number;
  value: string;
  onInput: (value: string) => void;
}) {
  const id = uniqueId("retention");
  return (
    <div class={styles.fact}>
      <dt>
        <label for={id}>{props.label}</label>
      </dt>
      <dd>
        <input
          id={id}
          class={styles.input}
          type="number"
          min={props.min}
          max={props.max}
          value={props.value}
          onInput={(event) => props.onInput(event.currentTarget.value)}
        />
      </dd>
    </div>
  );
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
  const saved = useSavedFlash();
  const save = useDataAction(props.onRefused, async () => {
    saved.clear();
    const next = await updateStorage(props.owner, {
      detailDays: wholeIn("Detail retention", detail(), 1, 365),
      sumsMonths: wholeIn("Summary retention", sums(), 1, 60),
      sessionDays: wholeIn("Session retention", sessions(), 1, 365),
    });
    props.onSaved(next);
    saved.flash(true);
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
            <dl class={styles.facts} aria-label="Retention">
              <div class={styles.fact}>
                <dt>Full detail</dt>
                <dd>{props.data.detailDays} days</dd>
              </div>
              <div class={styles.fact}>
                <dt>Summaries</dt>
                <dd>{props.data.sumsMonths} months</dd>
              </div>
              <div class={styles.fact}>
                <dt>Sessions</dt>
                <dd>{props.data.sessionDays} days</dd>
              </div>
            </dl>
            <ReadOnly>Only owners can change retention.</ReadOnly>
          </>
        }
      >
        <form
          novalidate
          class={styles.formStack}
          onSubmit={(event) => {
            event.preventDefault();
            void save.start();
          }}
        >
          <dl class={styles.facts}>
            <RetentionField
              label="Full detail (days)"
              min={1}
              max={365}
              value={detail()}
              onInput={setDetail}
            />
            <RetentionField
              label="Summaries (months)"
              min={1}
              max={60}
              value={sums()}
              onInput={setSums}
            />
            <RetentionField
              label="Sessions (days)"
              min={1}
              max={365}
              value={sessions()}
              onInput={setSessions}
            />
          </dl>
          <div class={styles.formActions}>
            <Button type="submit" variant="primary" aria-disabled={aria(save.busy())}>
              Save retention
            </Button>
            <SavedBadge show={saved.saved() !== null} />
          </div>
        </form>
        <FormError error={save.error()} />
      </Show>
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
 * Pinned storage usage and investigation sessions with keep/unpin controls.
 */
function Sessions(props: { owner: Owner; storage: Storage; onChanged: () => Promise<void> }) {
  const load = useLoad(async () => (await fetchSessions(props.owner ?? 0)).sessions);
  const changed = async () => {
    await Promise.all([load.reload(), props.onChanged()]);
  };
  const act = useDataAction(changed, async (run: () => Promise<unknown>, done: string) => {
    await run();
    await changed();
    toast({ message: done, tone: "ok" });
  });
  const share = () =>
    props.storage.pinCapBytes === 0
      ? 0
      : Math.min(100, Math.round((props.storage.pinnedBytes / props.storage.pinCapBytes) * 100));

  return (
    <Section title="Investigation sessions">
      <div class={styles.quota}>
        <p class={styles.muted}>
          {props.storage.pinnedSessionCount === 1
            ? "1 pinned session uses"
            : `${props.storage.pinnedSessionCount} pinned sessions use`}{" "}
          {bytes(props.storage.pinnedBytes)} of {bytes(props.storage.pinCapBytes)}.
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
      </div>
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
                      <a href={profilerSession(each.id)}>{each.name ?? `Session ${each.id}`}</a>
                      <span class={styles.muted}>
                        {standing(each, Date.now())} · by {each.ownerUsername}
                      </span>
                    </span>
                    <Show
                      when={each.isOwner || props.storage.isOwner}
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
        const [current, setCurrent] = createSignal(data);
        return (
          <>
            <Retention
              owner={props.owner}
              data={current()}
              onSaved={setCurrent}
              onRefused={load.reload}
            />
            <Sessions
              owner={props.owner}
              storage={current()}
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
