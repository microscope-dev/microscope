import { useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { errorMessage } from "../auth/errors";
import { FormError, useAction } from "../auth/forms";
import { bytes } from "../data/parts";
import { fetchOrgs, fetchProjects } from "../orgs/api";
import { createLoad, type Loaded } from "../profiler/async";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria, uniqueId } from "../ui/focus";
import type { MenuEntry } from "../ui/Menu";
import { toast } from "../ui/Toast";
import {
  createDashboard,
  createSession,
  type Dashboard,
  deleteDashboard,
  fetchPinEstimate,
  keepSession,
  type PinEstimate,
  type SavedForm,
  type Session,
  unpinSession,
  updateDashboard,
} from "./saved";

import styles from "./fleet.module.css";

/** What the workspace shows: the live fleet, or a saved dashboard or session. */
export type Saved =
  | { kind: "live" }
  | { kind: "dashboard"; dashboard: Dashboard }
  | { kind: "session"; session: Session; canUnpin: boolean };

export const sessionName = (session: Session) => session.name ?? `Session ${session.id}`;

const failed = (state: Loaded<unknown>) =>
  state.kind === "error" ? errorMessage(state.error) : null;

/** Where a new dashboard can live, and who may see it. */
interface Place {
  project: number | null;
  label: string;
}

/** Org-wide dashboards need an org owner; a project's need write access to it. */
async function placesFor(org: number): Promise<Place[]> {
  const [orgs, projects] = await Promise.all([fetchOrgs(), fetchProjects()]);
  const mine = org === 0 ? null : orgs.find((each) => each.id === org);
  const owner = org === 0 || mine?.role === "owner";
  const inOrg = projects.filter(
    (each) =>
      (org === 0 ? each.org === null : each.org?.id === org) &&
      (each.permission === "write" || each.permission === "admin"),
  );
  return [
    ...(owner ? [{ project: null, label: "Everyone who can see this fleet" }] : []),
    ...inOrg.map((each) => ({ project: each.id, label: `People with access to ${each.name}` })),
  ];
}

function NameField(props: { label: string; value: string; onInput: (value: string) => void }) {
  const id = uniqueId("name");
  return (
    <span class={styles.field}>
      <label for={id}>{props.label}</label>
      <input
        id={id}
        data-autofocus
        value={props.value}
        maxlength={100}
        autocomplete="off"
        onInput={(event) => props.onInput(event.currentTarget.value)}
      />
    </span>
  );
}

/** Saves the workspace as a new dashboard and opens it. */
function NewDashboard(props: {
  open: boolean;
  onClose: () => void;
  org: number;
  form: () => SavedForm;
}) {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [place, setPlace] = createSignal(0);
  const placeId = uniqueId("place");
  // Loaded each time the dialog opens, for the org the workspace shows then.
  const loaded = createLoad(
    () => (props.open ? props.org : null),
    (org) => placesFor(org),
  );
  const places = () => {
    const state = loaded();
    return state.kind === "ready" ? state.value : null;
  };
  createEffect(
    () => props.open,
    (open) => {
      if (open) {
        setPlace(0);
      }
    },
  );
  const save = useAction(async () => {
    const chosen = places()?.[place()];
    if (!chosen) {
      throw new Error("Pick who can see the dashboard.");
    }
    if (name().trim() === "") {
      throw new Error("Give the dashboard a name.");
    }
    const made = await createDashboard(props.org, chosen.project, name().trim(), props.form());
    toast({ message: `Saved ${made.name}`, tone: "ok" });
    props.onClose();
    navigate(`/app/profiler/dashboards/${made.id}${window.location.search}`);
  });
  return (
    <Dialog open={props.open} onClose={props.onClose} title="Save as a dashboard">
      <form
        class={styles.dialogForm}
        onSubmit={(event) => {
          event.preventDefault();
          if (!save.busy() && (places()?.length ?? 0) > 0) {
            void save.start();
          }
        }}
      >
        <p class={styles.note}>The dashboard keeps this scope and these panes.</p>
        <NameField label="Name" value={name()} onInput={setName} />
        <Show when={places()} fallback={<FormError error={failed(loaded())} />}>
          {(found) => (
            <Show
              when={found().length > 0}
              fallback={
                <p class={styles.note}>
                  Saving a dashboard here needs write access to one of this fleet's projects, or
                  owning the organization.
                </p>
              }
            >
              <span class={styles.field}>
                <label for={placeId}>Who can see it</label>
                <select
                  id={placeId}
                  onChange={(event) => setPlace(Number(event.currentTarget.value))}
                >
                  <For each={found()}>
                    {(each, at) => (
                      <option value={at()} selected={at() === place()}>
                        {each.label}
                      </option>
                    )}
                  </For>
                </select>
              </span>
            </Show>
          )}
        </Show>
        <FormError error={save.error()} />
        <div class={styles.actions}>
          <Button type="button" onClick={props.onClose}>
            Cancel
          </Button>
          <Button
            type="submit"
            variant="primary"
            aria-disabled={aria(save.busy() || (places()?.length ?? 0) === 0)}
          >
            Save dashboard
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** Renames or deletes a dashboard someone may edit. */
function EditDashboard(props: {
  open: "rename" | "delete" | null;
  onClose: () => void;
  dashboard: () => Dashboard;
  onRenamed: (next: Dashboard) => void;
}) {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  createEffect(
    () => (props.open === "rename" ? props.dashboard().name : null),
    (current) => {
      if (current !== null) {
        setName(current);
      }
    },
  );
  const rename = useAction(async () => {
    if (name().trim() === "") {
      throw new Error("Give the dashboard a name.");
    }
    props.onRenamed(await updateDashboard(props.dashboard().id, { name: name().trim() }));
    props.onClose();
  });
  const remove = useAction(async () => {
    const gone = props.dashboard();
    await deleteDashboard(gone.id);
    toast({ message: `Deleted ${gone.name}`, tone: "ok" });
    props.onClose();
    navigate(`/app/profiler${gone.orgId === 0 ? "" : `?owner=${gone.orgId}`}`);
  });
  return (
    <>
      <Dialog open={props.open === "rename"} onClose={props.onClose} title="Rename dashboard">
        <form
          class={styles.dialogForm}
          onSubmit={(event) => {
            event.preventDefault();
            void rename.start();
          }}
        >
          <NameField label="Name" value={name()} onInput={setName} />
          <FormError error={rename.error()} />
          <div class={styles.actions}>
            <Button type="button" onClick={props.onClose}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" aria-disabled={aria(rename.busy())}>
              Rename
            </Button>
          </div>
        </form>
      </Dialog>
      <Dialog open={props.open === "delete"} onClose={props.onClose} title="Delete dashboard">
        <div class={styles.dialogForm}>
          <p>
            Delete <strong>{props.dashboard().name}</strong> for everyone who can see it? Links to
            it stop working.
          </p>
          <FormError error={remove.error()} />
          <div class={styles.actions}>
            <Button type="button" onClick={props.onClose}>
              Cancel
            </Button>
            <Button
              variant="danger"
              aria-disabled={aria(remove.busy())}
              onClick={() => void remove.start()}
            >
              Delete dashboard
            </Button>
          </div>
        </div>
      </Dialog>
    </>
  );
}

/** What pinning holds, as one sentence. */
export function describeEstimate(estimate: PinEstimate): string {
  const machines = `${estimate.machineCount} machine${estimate.machineCount === 1 ? "" : "s"}`;
  const used = `${bytes(estimate.orgPinnedBytes)} of ${bytes(estimate.pinCapBytes)} is pinned already`;
  return estimate.estimatedBytes === 0
    ? `Nothing was recorded in this window, so pinning holds no data. ${used}.`
    : `Pinning holds about ${bytes(estimate.estimatedBytes)} from ${machines} past retention. ${used}.`;
}

/** Keeps a session and pins its data, after saying how much that holds. */
function PinDialog(props: {
  open: boolean;
  onClose: () => void;
  session: () => Session;
  onPinned: (next: Session) => void;
}) {
  const [name, setName] = createSignal("");
  const [estimate, setEstimate] = createSignal<PinEstimate | null>(null);
  const load = useAction(async () => {
    setEstimate(null);
    setEstimate(await fetchPinEstimate(props.session().id));
  });
  createEffect(
    () => props.open,
    (open) => {
      if (open) {
        setName(untrack(() => props.session().name) ?? "");
        void load.start();
      }
    },
  );
  const pin = useAction(async () => {
    const next = await keepSession(props.session().id, name(), true);
    props.onPinned(next);
    if (next.pinAttempt === "cap_exceeded") {
      throw new Error("This would go over the organization's pinned storage limit.");
    }
    toast({
      message:
        next.pinStatus === "pinned"
          ? `Pinned ${bytes(next.pinnedBytes)}`
          : "Kept. The window has no data to pin.",
      tone: "ok",
    });
    props.onClose();
  });
  return (
    <Dialog open={props.open} onClose={props.onClose} title="Pin this session">
      <form
        class={styles.dialogForm}
        onSubmit={(event) => {
          event.preventDefault();
          // Enter in the name field submits too, so the button's disabled state is checked here.
          const known = estimate();
          if (!pin.busy() && known !== null && !known.wouldExceedCap) {
            void pin.start();
          }
        }}
      >
        <NameField label="Name" value={name()} onInput={setName} />
        <p class={styles.note} data-estimate aria-live="polite">
          {estimate()
            ? describeEstimate(estimate() as PinEstimate)
            : "Measuring what pinning holds…"}
        </p>
        <Show when={estimate()?.wouldExceedCap}>
          <p class={styles.warn}>That is over the organization's limit; an owner can raise it.</p>
        </Show>
        <FormError error={load.error() ?? pin.error()} />
        <div class={styles.actions}>
          <Button type="button" onClick={props.onClose}>
            Cancel
          </Button>
          <Button
            type="submit"
            variant="primary"
            aria-disabled={aria(
              pin.busy() || estimate() === null || estimate()?.wouldExceedCap === true,
            )}
          >
            {estimate()
              ? `Pin session (${bytes((estimate() as PinEstimate).estimatedBytes)})`
              : "Pin session"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

const item = (id: string, label: string, run: () => void): MenuEntry => ({
  kind: "item",
  id,
  label,
  run,
});

/**
 * The saved-view part of the workspace: File menu entries and a title in the scope bar, with
 * the dialogs they open. Live and saved workspaces share everything else.
 */
export function useSavedControls(props: {
  saved: Saved;
  org: () => number;
  form: () => SavedForm;
}): { items: MenuEntry[]; bar: () => JSX.Element } {
  const navigate = useNavigate();
  const [dialog, setDialog] = createSignal<"new" | "rename" | "delete" | "pin" | null>(null);
  const close = () => setDialog(null);
  const [dashboard, setDashboard] = createSignal(
    props.saved.kind === "dashboard" ? props.saved.dashboard : null,
  );
  const [session, setSession] = createSignal(
    props.saved.kind === "session" ? props.saved.session : null,
  );
  const canUnpin = props.saved.kind === "session" && props.saved.canUnpin;

  const investigate = async () => {
    try {
      const made = await createSession(props.org(), props.form());
      navigate(`/app/profiler/sessions/${made.id}`);
    } catch (error) {
      toast({ message: `Could not start a session: ${errorMessage(error)}`, tone: "err" });
    }
  };
  const saveDashboard = async () => {
    const current = dashboard();
    if (!current) {
      return;
    }
    try {
      setDashboard(await updateDashboard(current.id, props.form()));
      toast({ message: `Saved ${current.name}`, tone: "ok" });
    } catch (error) {
      toast({ message: `Could not save: ${errorMessage(error)}`, tone: "err" });
    }
  };
  const unpin = async () => {
    const current = session();
    if (!current) {
      return;
    }
    try {
      await unpinSession(current.id);
      setSession({ ...current, pinStatus: "none", pinnedBytes: 0 });
      toast({ message: "Unpinned. The data now follows retention.", tone: "ok" });
    } catch (error) {
      toast({ message: `Could not unpin: ${errorMessage(error)}`, tone: "err" });
    }
  };

  const editable = props.saved.kind === "dashboard" && props.saved.dashboard.canEdit;
  const items: MenuEntry[] = [
    ...(editable
      ? [
          item("save-dashboard", "Save dashboard", () => void saveDashboard()),
          item("rename-dashboard", "Rename dashboard…", () => setDialog("rename")),
          item("delete-dashboard", "Delete dashboard…", () => setDialog("delete")),
        ]
      : []),
    ...(props.saved.kind === "session"
      ? []
      : [
          item("new-dashboard", "Save as a new dashboard…", () => setDialog("new")),
          item("investigate", "Start an investigation session", () => void investigate()),
        ]),
    ...(props.saved.kind === "session" && (props.saved.session.isOwner || canUnpin)
      ? [
          {
            kind: "item" as const,
            id: "pin-session",
            // The menu is built once; the label follows the session as it is pinned.
            get label() {
              return session()?.pinStatus === "pinned" ? "Unpin session" : "Pin session…";
            },
            run: () => {
              if (session()?.pinStatus === "pinned") {
                void unpin();
              } else {
                setDialog("pin");
              }
            },
          },
        ]
      : []),
  ];

  const bar = () => (
    <>
      <Show when={dashboard()}>
        {(shown) => (
          <span class={styles.title} data-saved="dashboard">
            {shown().name}
            <Show when={!shown().canEdit}>
              <span class={styles.badge}>View only</span>
            </Show>
          </span>
        )}
      </Show>
      <Show when={session()}>
        {(shown) => (
          <span class={styles.title} data-saved="session">
            {sessionName(shown())}
            <Show
              when={shown().pinStatus === "pinned"}
              fallback={
                <Show when={shown().isOwner || canUnpin}>
                  <Button onClick={() => setDialog("pin")}>Pin…</Button>
                </Show>
              }
            >
              <span class={styles.badge} data-pinned>
                Pinned · {bytes(shown().pinnedBytes)}
              </span>
              <Show when={shown().isOwner || canUnpin}>
                <Button onClick={() => void unpin()}>Unpin</Button>
              </Show>
            </Show>
          </span>
        )}
      </Show>
      <NewDashboard open={dialog() === "new"} onClose={close} org={props.org()} form={props.form} />
      <Show when={dashboard()}>
        {(shown) => (
          <EditDashboard
            open={
              dialog() === "rename" || dialog() === "delete"
                ? (dialog() as "rename" | "delete")
                : null
            }
            onClose={close}
            dashboard={shown}
            onRenamed={setDashboard}
          />
        )}
      </Show>
      <Show when={session()}>
        {(shown) => (
          <PinDialog
            open={dialog() === "pin"}
            onClose={close}
            session={shown}
            onPinned={setSession}
          />
        )}
      </Show>
    </>
  );
  return { items, bar };
}
