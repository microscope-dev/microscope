import { useNavigate } from "@solidjs/router";
import { createEffect, createSignal, Match, Show, Switch, untrack } from "solid-js";

import { errorMessage, isStatus } from "../auth/errors";
import { Field, FormError, useAction } from "../auth/forms";
import { download, type Source } from "../dashboards/Board";
import { Editor, newPanel, Session as PanelEditor } from "../dashboards/editor";
import type { Dashboard, Panel } from "../dashboards/model";
import { bytes } from "../data/parts";
import { sectionHref, sections } from "../home/sections";
import { dashboardAt, sessionPage } from "../links";
import { fetchOrgs, fetchProjects } from "../orgs/api";
import { createLoad, type Loaded } from "../profiler/async";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import type { Command } from "../ui/commands";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { BookmarkIcon, PencilIcon } from "../ui/icons";
import { Menu, type MenuEntry } from "../ui/Menu";
import { PageHeader } from "../ui/PageFrame";
import { Select } from "../ui/Select";
import { toast } from "../ui/Toast";
import {
  createDashboard,
  createSession,
  dashboardHref,
  deleteDashboard,
  fetchDashboard,
  fetchPinEstimate,
  keepSession,
  type PinEstimate,
  type Session,
  sessionName,
  unpinSession,
  updateDashboard,
} from "./saved";

import styles from "./fleet.module.css";

export { sessionName };

const retention =
  "Pinning keeps profile samples, syscalls, zones, plots and markers in the main window, not logs, traces, metrics or comparison data.";

const failed = (state: Loaded<unknown>) =>
  state.kind === "error" ? errorMessage(state.error) : null;

/** Where a new dashboard can live, and who may see it. */
interface Place {
  project: number | null;
  label: string;
}

/** Org-wide dashboards need an org owner; a project's need write access to it. */
async function placesFor({ org, project }: Source["scope"]): Promise<Place[]> {
  const [orgs, projects] = await Promise.all([fetchOrgs(), fetchProjects()]);
  const mine = org === 0 ? null : orgs.find((each) => each.id === org);
  const owner = !mine || mine.role === "owner";
  const inOrg = projects.filter(
    (each) =>
      (project === undefined || each.id === project) &&
      (mine ? each.org?.id === org : each.org === null) &&
      (each.permission === "write" || each.permission === "admin"),
  );
  return [
    ...(owner && project === undefined
      ? [{ project: null, label: "Everyone who can see this fleet" }]
      : []),
    ...inOrg.map((each) => ({ project: each.id, label: `People with access to ${each.name}` })),
  ];
}

/** Saves the workspace as a new dashboard and opens it. */
function NewDashboard(props: {
  open: boolean;
  onClose: () => void;
  listOwner: number;
  source: Source;
  dashboard: Dashboard;
}) {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [place, setPlace] = createSignal(0);
  // Loaded each time the dialog opens, for the org the workspace shows then.
  const loaded = createLoad(() => (props.open ? props.source.scope : null), placesFor);
  const places = () => {
    const state = loaded();
    return state.kind === "ready" ? state.value : [];
  };
  const canSave = () => !save.busy() && places().length > 0;
  createEffect(
    () => props.open,
    (open) => {
      if (open) {
        setName(untrack(() => props.dashboard.title));
        setPlace(0);
        save.setError(null);
      }
    },
  );
  const save = useAction(async () => {
    const chosen = places()[place()];
    if (!chosen) {
      throw new Error("Pick who can see the dashboard.");
    }
    if (name().trim() === "") {
      throw new Error("Give the dashboard a name.");
    }
    const scope = props.source.scope;
    const made = await createDashboard(scope, chosen.project, {
      ...props.dashboard,
      title: name().trim(),
    });
    toast({ message: `Saved ${name().trim()}`, tone: "ok" });
    props.onClose();
    navigate(dashboardHref(made, props.listOwner));
  });
  return (
    <Dialog open={props.open} onClose={props.onClose} title="Save as a dashboard">
      <form
        class={styles.dialogForm}
        onSubmit={(event) => {
          event.preventDefault();
          if (canSave()) {
            void save.start();
          }
        }}
      >
        <p class={styles.note}>The new dashboard keeps your panels, filters and time range.</p>
        <Field
          label="Dashboard name"
          name="dashboard-title"
          autofocus
          value={name()}
          onInput={setName}
          maxLength={100}
        />
        <Switch>
          <Match when={loaded().kind === "loading"}>
            <p class={styles.note} role="status">
              Loading visibility…
            </p>
          </Match>
          <Match when={failed(loaded())}>
            <FormError error={failed(loaded())} />
          </Match>
          <Match when={places().length === 0}>
            <p class={styles.note}>
              You need project write access or organization ownership to save a dashboard here.
            </p>
          </Match>
          <Match when={places().length === 1}>
            <div class={styles.visibility}>
              <strong>Visible to</strong>
              {places()[0]?.label}
            </div>
          </Match>
          <Match when={places().length > 1}>
            <Select
              label="Visible to"
              value={String(place())}
              options={places().map((each, index) => ({ value: String(index), label: each.label }))}
              onChange={(value) => setPlace(Number(value))}
            />
          </Match>
        </Switch>
        <FormError error={save.error()} />
        <div class={styles.actions}>
          <Button type="button" onClick={props.onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" aria-disabled={aria(!canSave())}>
            Save dashboard
          </Button>
        </div>
      </form>
    </Dialog>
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

/** Keeps an investigation and pins its data, after saying how much that holds. */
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
    <Dialog open={props.open} onClose={props.onClose} title="Pin this investigation">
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
        <Field
          label="Name"
          name="investigation-title"
          autofocus
          required={false}
          value={name()}
          onInput={setName}
          maxLength={100}
        />
        <p class={styles.note}>
          {props.session().captureId ? "Pinning keeps the capture file." : retention}
        </p>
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
              ? `Pin investigation (${bytes((estimate() as PinEstimate).estimatedBytes)})`
              : "Pin investigation"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

export function SavedControls(props: {
  live: boolean;
  editing: boolean;
  setEditing: (editing: boolean) => void;
  listOwner: number;
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  source: Source;
  id?: string;
  revision?: string;
  session?: Session;
}) {
  const navigate = useNavigate();
  const [dialog, setDialog] = createSignal<
    "new" | "conflict" | "delete" | "session" | "pin" | null
  >(null);
  const close = () => setDialog(null);
  const [revision, setRevision] = createSignal(props.revision);
  const [baseline, setBaseline] = createSignal(props.dashboard);
  const [adding, setAdding] = createSignal<Panel>();
  function finish(board: Dashboard) {
    setBaseline(board);
    props.change(board);
    props.setEditing(false);
  }
  const [session, setSession] = createSignal(props.session);
  const list = () =>
    session() ? "Investigations" : props.source.kind === "capture" ? "Captures" : "Dashboards";
  const title = () => {
    const investigation = session();
    if (investigation) return sessionName(investigation);
    if (props.source.kind === "capture") return props.source.name;
    return props.live ? "Live fleet" : props.dashboard.title;
  };
  const [latest, setLatest] = createSignal<Awaited<ReturnType<typeof fetchDashboard>>>();
  const owner = createLoad(
    () => (props.session && !props.session.isOwner ? props.session.orgId : null),
    async (org) => (await fetchOrgs()).some((each) => each.id === org && each.role === "owner"),
  );
  const canPin = () => {
    const state = owner();
    return session()?.isOwner || (state.kind === "ready" && state.value);
  };
  const investigate = useAction(async () => {
    const made = await createSession(props.source.scope, props.dashboard, props.id);
    navigate(sessionPage(made.id));
  });
  const save = useAction(async () => {
    const tag = revision();
    if (!props.id || !tag) return;
    const draft = props.dashboard;
    try {
      setRevision(await updateDashboard(props.id, tag, draft));
      if (props.dashboard === draft) finish(draft);
      else setBaseline(draft);
      toast({ message: `Saved ${draft.title}`, tone: "ok" });
    } catch (error) {
      if (!isStatus(error, 412)) throw error;
      setLatest();
      compare.setError(null);
      setDialog("conflict");
    }
  });
  const compare = useAction(async (reload: boolean) => {
    if (!props.id) return;
    const next = await fetchDashboard(props.id, props.source.scope.org);
    if (dialog() !== "conflict") return;
    if (reload) {
      finish(next.definition);
      setRevision(next.canEdit ? next.revision : undefined);
      close();
    } else setLatest(next);
  });
  const remove = useAction(async () => {
    if (!props.id) return;
    await deleteDashboard(props.id);
    navigate(sectionHref("Dashboards", props.listOwner));
  });
  const unpin = useAction(async () => {
    const current = session();
    if (!current) return;
    await unpinSession(current.id);
    setSession({ ...current, pinStatus: "none", pinnedBytes: 0 });
    toast({ message: "Unpinned. The data now follows retention.", tone: "ok" });
  });
  const editable = () => revision() && /^\d+$/u.test(props.id ?? "");
  const canCopy = () => !session() && props.source.kind === "cloud";
  const saveChanges = () => void save.start();
  const copy = () => setDialog("new");
  const startInvestigation = () => setDialog("session");
  const pin = () => setDialog("pin");
  function actions(): MenuEntry[] {
    const items: MenuEntry[] = [];
    if (canCopy())
      items.push({ kind: "item", id: "copy", label: "Duplicate dashboard", run: copy });
    items.push({
      kind: "item",
      id: "export",
      label: "Export JSON",
      run: () => download(props.dashboard),
    });
    if (editable())
      items.push(
        { kind: "separator", id: "danger" },
        {
          kind: "item",
          id: "delete",
          label: "Delete dashboard…",
          disabled: save.busy(),
          run: () => setDialog("delete"),
        },
      );
    return items;
  }
  function explore() {
    const { project = 0, service = "", environment = "", machine = 0 } = props.source.scope;
    navigate(dashboardAt({ org: props.listOwner, project, service, environment, machine }));
  }
  function badge() {
    if (props.editing) return "Editing";
    if (session()) return "Investigation";
    if (props.source.kind === "capture") return "Capture";
    if (!props.id) return "Preset";
    return editable() ? props.source.name : "View only";
  }
  usePageCommands(() => {
    const commands: Command[] = [];
    if (editable() && props.editing)
      commands.push({
        id: "dashboard.save",
        title: "Save dashboard",
        group: "Dashboard",
        keywords: "update changes",
        disabled: save.busy(),
        run: saveChanges,
      });
    if (canCopy())
      commands.push(
        {
          id: "dashboard.copy",
          title: "Duplicate dashboard",
          group: "Dashboard",
          keywords: "duplicate clone dashboard",
          run: copy,
        },
        {
          id: "dashboard.investigate",
          title: "Save investigation…",
          group: "Dashboard",
          keywords: "investigate session snapshot fixed window",
          run: startInvestigation,
        },
      );
    if (session() && session()?.pinStatus !== "pinned" && canPin())
      commands.push({
        id: "investigation.pin",
        title: "Pin investigation…",
        group: "Investigation",
        keywords: "keep retention",
        run: pin,
      });
    return commands;
  });
  return (
    <>
      <PageHeader
        // The live fleet has its own place in the sidebar.
        parents={props.live ? undefined : [{ label: list(), href: sections[list()] }]}
        title={title()}
        badge={badge()}
        actions={
          <>
            <Show
              when={props.editing}
              fallback={
                <>
                  <Show when={canCopy()}>
                    <Button variant="primary" onClick={startInvestigation}>
                      <BookmarkIcon />
                      Save investigation
                    </Button>
                  </Show>
                  <Show when={session() && props.source.kind === "cloud"}>
                    <Button onClick={explore}>Explore live data</Button>
                  </Show>
                  <Show when={!session() && (!props.id || editable())}>
                    <Button onClick={() => props.setEditing(true)}>
                      <PencilIcon />
                      Edit
                    </Button>
                  </Show>
                </>
              }
            >
              <Button onClick={() => setAdding(newPanel(props.dashboard, props.source))}>
                + Add panel
              </Button>
              <Editor
                layout
                dashboard={props.dashboard}
                source={props.source}
                change={props.change}
              />
              <Button disabled={save.busy()} onClick={() => finish(baseline())}>
                Cancel
              </Button>
              <Show
                when={canCopy()}
                fallback={
                  <Button variant="primary" onClick={() => props.setEditing(false)}>
                    Done
                  </Button>
                }
              >
                <Button
                  variant="primary"
                  disabled={save.busy()}
                  onClick={() => (editable() ? saveChanges() : copy())}
                >
                  {editable() ? "Save changes" : "Save as copy"}
                </Button>
              </Show>
            </Show>
            <Show when={adding()} keyed>
              {(panel) => (
                <PanelEditor
                  dashboard={props.dashboard}
                  source={props.source}
                  change={props.change}
                  initialPanel={panel}
                  close={() => setAdding()}
                />
              )}
            </Show>
            <NewDashboard
              open={dialog() === "new"}
              onClose={close}
              listOwner={props.listOwner}
              source={props.source}
              dashboard={props.dashboard}
            />
            <Dialog open={dialog() === "session"} onClose={close} title="Save investigation">
              <div class={styles.dialogForm}>
                <p>
                  Save a separate copy of this dashboard with a fixed time window. Pin it afterwards
                  to keep data past retention.
                </p>
                <p class={styles.note}>{retention}</p>
                <FormError error={investigate.error()} />
                <div class={styles.actions}>
                  <Button onClick={close}>Cancel</Button>
                  <Button
                    variant="primary"
                    disabled={investigate.busy()}
                    onClick={() => void investigate.start()}
                  >
                    Save investigation
                  </Button>
                </div>
              </div>
            </Dialog>
            <Dialog open={dialog() === "delete"} onClose={close} title="Delete dashboard">
              <p>Delete this dashboard for everyone? Links to it will stop working.</p>
              <FormError error={remove.error()} />
              <div class={styles.actions}>
                <Button onClick={close}>Cancel</Button>
                <Button
                  variant="danger"
                  disabled={remove.busy()}
                  onClick={() => void remove.start()}
                >
                  Delete dashboard
                </Button>
              </div>
            </Dialog>
            <Dialog open={dialog() === "conflict"} onClose={close} title="Dashboard changed">
              <p>Someone else saved first. Your draft is still here. Reloading discards it.</p>
              <Show when={latest()}>
                {(saved) => (
                  <div class={styles.actions}>
                    <label>
                      Your draft
                      <textarea
                        readonly
                        rows={16}
                        value={JSON.stringify(props.dashboard, null, 2)}
                      />
                    </label>
                    <label>
                      Saved dashboard
                      <textarea
                        readonly
                        rows={16}
                        value={JSON.stringify(saved().definition, null, 2)}
                      />
                    </label>
                  </div>
                )}
              </Show>
              <FormError error={compare.error()} />
              <div class={styles.actions}>
                <Button onClick={close}>Keep editing</Button>
                <Button disabled={compare.busy()} onClick={() => void compare.start(false)}>
                  Compare
                </Button>
                <Button disabled={compare.busy()} onClick={() => void compare.start(true)}>
                  Reload
                </Button>
                <Button onClick={() => setDialog("new")}>Save as a copy…</Button>
              </div>
            </Dialog>
            <Show when={session()}>
              {(shown) => (
                <span class={styles.pin}>
                  <Show
                    when={shown().pinStatus === "pinned"}
                    fallback={
                      <Show when={canPin()}>
                        <Button variant="primary" onClick={pin}>
                          Pin investigation
                        </Button>
                      </Show>
                    }
                  >
                    <span class={styles.badge} data-pinned>
                      Pinned · {bytes(shown().pinnedBytes)}
                    </span>
                    <Show when={canPin()}>
                      <Button disabled={unpin.busy()} onClick={() => void unpin.start()}>
                        Unpin
                      </Button>
                    </Show>
                  </Show>
                </span>
              )}
            </Show>
            <Menu
              ariaLabel="More actions"
              label="•••"
              placement="bottom-end"
              items={actions()}
              triggerClass={styles.more ?? ""}
            />
          </>
        }
      />
      <FormError error={save.error() ?? unpin.error()} />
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
}
