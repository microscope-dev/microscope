import { createEffect, createMemo, createSignal, For, Show } from "solid-js";

import { day } from "../account/api";
import { isStatus } from "../auth/errors";
import { FormError, useAction } from "../auth/forms";
import { createLoad, type Loaded, shown } from "../profiler/async";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import { int } from "../url";
import { useQuery } from "../useQuery";
import {
  type EnrollmentKey,
  ENVIRONMENT,
  fetchKeys,
  fetchOverview,
  type OwnerId,
  revokeKey,
} from "./api";
import { EnrollCommand, type Minted, NewKeyForm } from "./NewKey";
import { MachinesFrame, OwnerSelect, ownerOf, useOrgs } from "./parts";

import styles from "./machines.module.css";

const SCHEMA = { owner: int(0) };

const failure = <T,>(state: Loaded<T>) => (state.kind === "error" ? { error: state.error } : null);

const tagText = (tags: Record<string, string>) =>
  Object.entries(tags)
    .map(([key, value]) => (key === ENVIRONMENT ? value : `${key}=${value}`))
    .join(", ");

const machinesHref = (org: OwnerId, key: number) =>
  `/app/machines?${org === null ? "" : `owner=${org}&`}key=${key}`;

/** /app/machines/keys: the mse_ keys that let agents enroll, made, inspected, and revoked here. */
export function KeysPage() {
  return (
    <MachinesFrame title="Enrollment keys">
      <Keys />
    </MachinesFrame>
  );
}

function Keys() {
  const [query, setQuery] = useQuery(SCHEMA);
  const orgs = useOrgs();
  const org = createMemo(() => ownerOf(query().owner));
  const [version, setVersion] = createSignal(0);
  const [minted, setMinted] = createSignal<Minted | null>(null);
  // A key's secret belongs to its owner's page, including after Back or Forward.
  createEffect(org, () => {
    setMinted(null);
  });
  const overview = createLoad(
    () => ({ org: org(), version: version() }),
    (key) => fetchOverview(key.org),
  );
  const keys = createLoad(
    () => ({ org: org(), version: version() }),
    (key) => fetchKeys(key.org),
  );
  const owner = () => shown(overview())?.role === "owner";
  const changed = () => setVersion((count) => count + 1);
  return (
    <>
      <div class={styles.toolbar}>
        <OwnerSelect
          orgs={orgs()}
          value={org()}
          onChange={(next) => setQuery({ owner: next ?? 0 })}
        />
      </div>
      <Show when={failure(overview())}>
        {(failed) =>
          isStatus(failed().error, 404) ? (
            <EmptyState title="You are not in this organization">
              <a href="/app/machines/keys">See your own keys</a>.
            </EmptyState>
          ) : (
            <ErrorState title="Could not load the organization" error={failed().error} />
          )
        }
      </Show>
      <Show when={!isStatus(failure(overview())?.error, 404) && shown(overview())}>
        {(found) => (
          <section class={styles.section} aria-label="New key">
            <h2 class={styles.heading}>New key</h2>
            <Show
              when={owner()}
              fallback={<p class={styles.muted}>Only owners can make or revoke keys.</p>}
            >
              <p class={styles.muted}>
                Machines that enroll with a key get its tags. A key works until you revoke it.
              </p>
              <NewKeyForm
                org={org()}
                environments={found().environments}
                tags={found().tags}
                submit="Make key"
                onMinted={(key) => {
                  setMinted(key);
                  changed();
                }}
              />
            </Show>
            <Show when={minted()}>{(key) => <EnrollCommand minted={key()} />}</Show>
          </section>
        )}
      </Show>
      <Show when={!isStatus(failure(overview())?.error, 404)}>
        <section class={styles.section} aria-label="Keys">
          <h2 class={styles.heading}>Keys</h2>
          <Show
            when={shown(keys())}
            fallback={
              <Show when={failure(keys())} fallback={<LoadingState label="Loading keys…" />}>
                {(failed) => <ErrorState title="Could not load keys" error={failed().error} />}
              </Show>
            }
          >
            {(found) => (
              <Show when={found().length > 0} fallback={<EmptyState title="No keys yet" />}>
                <ul class={styles.list} aria-label="Enrollment keys">
                  <For each={found()}>
                    {(key) => (
                      <KeyRow
                        keyInfo={key}
                        org={org()}
                        owner={owner()}
                        onRevoked={() => {
                          // A revoked key's command would only fail, so it goes too.
                          if (minted()?.id === key.id) {
                            setMinted(null);
                          }
                          changed();
                        }}
                      />
                    )}
                  </For>
                </ul>
              </Show>
            )}
          </Show>
        </section>
      </Show>
    </>
  );
}

function KeyRow(props: {
  keyInfo: EnrollmentKey;
  org: OwnerId;
  owner: boolean;
  onRevoked: () => void;
}) {
  const key = () => props.keyInfo;
  const uses = () =>
    key().max_uses === null
      ? `${key().uses} ${key().uses === 1 ? "use" : "uses"}`
      : `${key().uses} of ${key().max_uses} uses`;
  return (
    <li class={styles.row} id={`key-${key().id}`} aria-label={key().name}>
      <span class={styles.grow}>
        <span>
          <strong>{key().name}</strong>
          <Show when={key().revoked_at !== null}>
            <span class={styles.danger}> revoked {day((key().revoked_at ?? 0) * 1000)}</span>
          </Show>
        </span>
        <span class={styles.muted}>{tagText(key().tags)}</span>
        <span class={styles.muted}>
          {uses()}, {key().live} online of {key().unrevoked} enrolled. Made{" "}
          {day(key().created_at * 1000)}
          {key().created_by === null ? "" : ` by ${key().created_by}`}
          {key().last_used_at === null
            ? ", never used"
            : `, last used ${day((key().last_used_at ?? 0) * 1000)}`}
          {key().expires_at === null ? "" : `, expires ${day((key().expires_at ?? 0) * 1000)}`}.
        </span>
      </span>
      <div class={styles.actions}>
        <a
          href={machinesHref(props.org, key().id)}
          aria-label={`Machines enrolled with ${key().name}`}
        >
          Machines
        </a>
        <Show when={props.owner && key().revoked_at === null}>
          <RevokeKey keyInfo={key()} onRevoked={props.onRevoked} />
        </Show>
      </div>
    </li>
  );
}

function RevokeKey(props: { keyInfo: EnrollmentKey; onRevoked: () => void }) {
  const [asking, setAsking] = createSignal(false);
  const [machines, setMachines] = createSignal(false);
  const revoke = useAction(async () => {
    const answer = await revokeKey(props.keyInfo.id, machines());
    setAsking(false);
    if (answer.revoked_machines > 0) {
      // A toast outlives the dialog, which closes with the row's re-render.
      toast({
        message: `Revoked ${answer.revoked_machines} machine${answer.revoked_machines === 1 ? "" : "s"} too.`,
        tone: "ok",
      });
    }
    props.onRevoked();
  });
  return (
    <>
      <Button
        variant="danger"
        aria-label={`Revoke ${props.keyInfo.name}`}
        onClick={() => setAsking(true)}
      >
        Revoke
      </Button>
      <Dialog
        open={asking()}
        onClose={() => setAsking(false)}
        title={`Revoke ${props.keyInfo.name}?`}
      >
        <p class={styles.muted}>
          No new machine can enroll with it. Machines it already enrolled keep running unless you
          revoke them too.
        </p>
        <label class={styles.field}>
          <span>
            <input
              type="checkbox"
              checked={machines()}
              onChange={(event) => setMachines(event.currentTarget.checked)}
            />{" "}
            Also revoke{" "}
            {props.keyInfo.unrevoked === 1
              ? "the machine"
              : `the ${props.keyInfo.unrevoked} machines`}{" "}
            it enrolled
          </span>
        </label>
        <FormError error={revoke.error()} />
        <div class={styles.actions}>
          <Button
            variant="danger"
            aria-disabled={aria(revoke.busy())}
            onClick={() => void revoke.start()}
          >
            Revoke key
          </Button>
          <Button onClick={() => setAsking(false)} data-autofocus>
            Cancel
          </Button>
        </div>
      </Dialog>
    </>
  );
}
