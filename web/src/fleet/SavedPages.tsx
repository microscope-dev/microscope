import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, onSettled, Show } from "solid-js";

import { ApiError } from "../api";
import { isStatus } from "../auth/errors";
import { SignedIn } from "../auth/SignedIn";
import { profilerCapture } from "../links";
import { fetchOrgs, type Org } from "../orgs/api";
import { AppPage } from "../pages/Placeholder";
import { createLoad, type Loaded } from "../profiler/async";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { decode, encode } from "../url";
import { FleetWorkspace } from "./FleetWorkspace";
import {
  type Dashboard,
  fetchDashboard,
  fetchSession,
  lookOf,
  scopeOf,
  type Session,
} from "./saved";
import type { Saved } from "./SavedControls";
import { SCOPE } from "./scope";
import { VIEW } from "./view";

import styles from "../pages/pages.module.css";

const ALL = { ...SCOPE, ...VIEW };

/** Personal orgs are not in the org list; the URL calls them 0. */
const urlOrg = (orgs: readonly Org[], org: number) =>
  orgs.some((each) => each.id === org) ? org : 0;

/**
 * Opens a saved view. A bare link takes the saved scope and layout into the URL; a link that
 * already carries a scope, such as one copied after changing it, keeps what it carries. The
 * org is always the saved view's own, so a link never streams another fleet under its name.
 */
function Opened(props: {
  scope: unknown;
  layout: unknown;
  org: number;
  saved: Saved;
}): JSX.Element {
  const location = useLocation();
  const navigate = useNavigate();
  const [settled, setSettled] = createSignal(false);
  onSettled(() => {
    const params = new URLSearchParams(location.search);
    params.delete("org");
    if ([...params.keys()].length === 0) {
      const look = lookOf(props.layout);
      const search = encode(ALL, {
        ...scopeOf(props.scope, props.org),
        layout: look.layout,
        tree: look.tree,
        bd: look.bd,
      });
      navigate(`${location.pathname}${search}`, { replace: true, scroll: false });
    } else if (decode(SCOPE, location.search).org !== props.org) {
      const search = encode(SCOPE, { org: props.org }, location.search);
      navigate(`${location.pathname}${search}`, { replace: true, scroll: false });
    }
    setSettled(true);
  });
  // Waits for the URL to name the view's org, so the workspace never streams another one.
  const ready = () => settled() && decode(SCOPE, location.search).org === props.org;
  return (
    <Show when={ready()}>
      <FleetWorkspace saved={props.saved} />
    </Show>
  );
}

/** Says why a saved view cannot open, without saying whether it exists. */
function Refused(props: { what: string; state: Loaded<unknown> }) {
  return (
    <AppPage title={`This ${props.what} is not available`}>
      <Show
        when={props.state.kind === "error" ? props.state.error : null}
        fallback={<LoadingState label={`Opening the ${props.what}…`} />}
      >
        {(error) => (
          <Show
            when={isStatus(error(), 404)}
            fallback={<ErrorState title={`Could not open the ${props.what}`} error={error()} />}
          >
            <EmptyState title={`No such ${props.what}`}>
              <p class={styles.note}>
                It may have been deleted, or it belongs to an organization you are not in.{" "}
                <a href="/app/profiler">Back to the Profiler</a>.
              </p>
            </EmptyState>
          </Show>
        )}
      </Show>
    </AppPage>
  );
}

function Locked(props: { what: string }) {
  return (
    <AppPage title={`This ${props.what} is restricted`}>
      <EmptyState title="You cannot see this data">
        <p class={styles.note}>
          It covers a project you do not have access to. Ask an owner of the organization for
          access. <a href="/app/profiler">Back to the Profiler</a>.
        </p>
      </EmptyState>
    </AppPage>
  );
}

const ready = <T,>(state: Loaded<T>) => (state.kind === "ready" ? state.value : null);

function DashboardView(props: { id: string }) {
  const location = useLocation();
  // A built-in dashboard is the same in every org, so the link names the org, and another
  // org in the URL is another dashboard.
  const state = createLoad(
    () => ({ id: props.id, org: decode(SCOPE, location.search).org }),
    async (key) => {
      const [dashboard, orgs] = await Promise.all([fetchDashboard(key.id, key.org), fetchOrgs()]);
      return { dashboard, orgs };
    },
  );
  return (
    <Show when={ready(state())} fallback={<Refused what="dashboard" state={state()} />}>
      {(found) => (
        <Show when={!found().dashboard.locked} fallback={<Locked what="dashboard" />}>
          <Opened
            scope={found().dashboard.scope}
            layout={found().dashboard.layout}
            org={urlOrg(found().orgs, found().dashboard.orgId)}
            saved={{ kind: "dashboard", dashboard: found().dashboard as Dashboard }}
          />
        </Show>
      )}
    </Show>
  );
}

// Services lets the session's owner and the org's owners unpin it.
const canUnpin = (session: Session, orgs: readonly Org[]) =>
  session.isOwner ||
  orgs.some((each) => each.id === session.orgId && each.role === "owner") ||
  urlOrg(orgs, session.orgId) === 0;

function CaptureRedirect(props: { id: number }) {
  const navigate = useNavigate();
  onSettled(() => {
    navigate(profilerCapture(props.id), { replace: true });
  });
  return <LoadingState label="Opening capture…" />;
}

function SessionView(props: { id: number }) {
  const state = createLoad(
    () => props.id,
    async (id) => {
      const [session, orgs] = await Promise.all([fetchSession(id), fetchOrgs()]);
      return { session, orgs };
    },
  );
  return (
    <Show when={ready(state())} fallback={<Refused what="session" state={state()} />}>
      {(found) => (
        <Show when={!found().session.locked} fallback={<Locked what="session" />}>
          <Show
            when={found().session.captureId ?? null}
            fallback={
              <Opened
                scope={found().session.scope}
                layout={found().session.layout}
                org={urlOrg(found().orgs, found().session.orgId)}
                saved={{
                  kind: "session",
                  session: found().session,
                  canUnpin: canUnpin(found().session, found().orgs),
                }}
              />
            }
          >
            {(captureId) => <CaptureRedirect id={captureId()} />}
          </Show>
        </Show>
      )}
    </Show>
  );
}

/** /app/profiler/live */
export function LivePage() {
  return (
    <SignedIn>
      <FleetWorkspace />
    </SignedIn>
  );
}

/** /app/profiler/dashboards/:id */
export function DashboardPage() {
  const params = useParams<{ id: string }>();
  return (
    <SignedIn>
      <Show when={params.id} keyed>
        {(id) => <DashboardView id={id} />}
      </Show>
    </SignedIn>
  );
}

/** /app/profiler/sessions/:id */
export function SessionPage() {
  const params = useParams<{ id: string }>();
  const id = () => (/^\d{1,15}$/u.test(params.id) ? Number(params.id) : null);
  return (
    <SignedIn>
      <Show
        when={id()}
        keyed
        fallback={
          <Refused
            what="session"
            state={{ kind: "error", error: new ApiError(404, "no such session"), last: null }}
          />
        }
      >
        {(each) => <SessionView id={each} />}
      </Show>
    </SignedIn>
  );
}
