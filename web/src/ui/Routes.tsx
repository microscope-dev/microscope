import { type RouteSectionProps, useLocation, useNavigate, useParams } from "@solidjs/router";
import { createEffect, createMemo, createSignal, Match, onSettled, Show, Switch } from "solid-js";

import { followEmailLink, followSignIn } from "../account";
import { documentsGroup } from "../documents";
import { parseSearch } from "../focus";
import { toHref } from "../history";
import { type Note, targetName } from "../model";
import { validateProfileLook } from "../profile/look";
import {
  accountPath,
  appPath,
  debugPath,
  debugSessionPath,
  profilerCapturePath,
  profilerPath,
} from "../routes";
import { useModel } from "../store";
import { tab as tabState } from "../tab";
import { change, useLayout, workbench } from "../workbench/store";
import { profileLayout } from "./panes";
import { lookOf, profileOf, showAddress, shownProfilePane, viewOpen } from "./profile/link";
import { orgLink } from "./SingleSignOn";
import { Workbench } from "./Workspace";

export function RootRedirect() {
  const navigate = useNavigate();
  const location = useLocation();
  onSettled(() => {
    navigate(toHref(appPath()) + location.search + location.hash, { replace: true });
  });
  return null;
}

export function EmailLink(props: { link: "confirm" | "login" | "reset" }) {
  const navigate = useNavigate();
  createEffect(
    () => props.link,
    (kind) => {
      followEmailLink(kind);
      navigate(toHref(accountPath()), { replace: true });
    },
  );
  return null;
}

export function SignedIn() {
  const navigate = useNavigate();
  onSettled(() => {
    followSignIn();
    navigate(toHref(accountPath()), { replace: true });
  });
  return null;
}

export function OrgSignIn() {
  const navigate = useNavigate();
  onSettled(() => {
    orgLink.setState({ key: new URLSearchParams(window.location.hash.slice(1)).get("key") });
    navigate(toHref(accountPath()), { replace: true });
  });
  return null;
}

export function ProfileRoute() {
  const params = useParams();
  const location = useLocation();
  const profile = createMemo(() => params.profile ?? "");
  const look = createMemo(() => validateProfileLook(parseSearch(location.search)));
  const name = useModel(
    (model) => model.profiles.find((each) => each.id === profile())?.name ?? "",
  );

  createEffect(
    () => [profile(), name(), look()] as const,
    ([id, profileName, currentLook]) => {
      change((layout) =>
        showAddress(
          layout,
          id,
          profileName,
          currentLook,
          documentsGroup(layout, tabState.getState().files),
        ),
      );
    },
  );

  const navigate = useNavigate();
  const view = createMemo(() => look().view ?? null);
  const open = useLayout((layout) => viewOpen(layout, profile(), view()));
  let was: { profile: string; view: string | null; open: boolean } | null = null;
  createEffect(
    () => ({ profile: profile(), view: view(), open: open() }),
    (next) => {
      const before = was;
      was = next;
      if (
        !before ||
        before.profile !== next.profile ||
        before.view !== next.view ||
        !before.open ||
        next.open
      ) {
        return;
      }
      const layout = workbench.getState().layout;
      const shownPane = shownProfilePane(layout);
      const pane = shownPane ? layout.panes[shownPane] : undefined;
      const shown = shownPane ? lookOf(layout, shownPane) : null;
      const of = pane ? profileOf(layout, pane) : null;
      if (shown && of) {
        navigate(toHref(profilerCapturePath(of), shown as Record<string, unknown>), {
          replace: true,
        });
      } else {
        navigate(toHref(profilerPath("captures")), { replace: true });
      }
    },
  );
  const start = () => profileLayout(profile(), name(), look());
  return <Workbench focus={null} wants="capture" start={start} />;
}

export function endedNotice(notices: readonly Note[], program: string | null): Note | undefined {
  if (!program) {
    return undefined;
  }
  const text = `ended the ${program} session`;
  return notices.findLast((notice) => notice.text === text || notice.text.startsWith(`${text}, `));
}

export function SessionRoute(props: RouteSectionProps) {
  const params = useParams();
  const session = createMemo(() => params.session ?? "");
  const state = useModel((model) => model.state);
  const notices = useModel((model) => model.notices);
  const navigate = useNavigate();

  const [seen, setSeen] = createSignal<{ program: string | null }>();
  const current = createMemo(() => state()?.session ?? null);

  createEffect(
    () => [current(), session(), state()] as const,
    ([currentId, routeSession, currentState]) => {
      if (currentId === routeSession && currentState) {
        const program = targetName(currentState);
        setSeen((previous) =>
          previous !== undefined && previous.program === program ? previous : { program },
        );
      }
    },
  );

  const followed = createMemo(() => seen() !== undefined || current() === session());

  createEffect(
    () => [seen() !== undefined, current(), session()] as const,
    ([wasSeen, currentId, routeSession]) => {
      if (wasSeen && currentId && currentId !== routeSession) {
        navigate(toHref(debugSessionPath(currentId)), { replace: true });
      }
    },
  );

  const ended = createMemo(() => endedNotice(notices(), seen()?.program ?? null));

  return (
    <Switch
      fallback={
        <Workbench focus={null} wants="debug">
          {/* oxlint-disable-next-line jsx-a11y/prefer-tag-over-role -- a styled notice, not a form output */}
          <div class="workbench-notice" role="status" data-testid="session-ended">
            <b>{followed() ? "This session ended." : "This session is not here."}</b>{" "}
            {followed() ? "" : "It ended, or the link is wrong. "}
            <Show when={ended()}>{(note) => <>{`${note().name} ${note().text}. `}</>}</Show>
            <Show
              when={current()}
              fallback={<a href={toHref(debugPath("start"))}>Start a new session in Debugger</a>}
            >
              {(id) => <a href={toHref(debugSessionPath(id()))}>Go to {targetName(state())}</a>}
            </Show>
          </div>
        </Workbench>
      }
    >
      <Match when={!state() || current() === session()}>
        <Show when={session()} keyed>
          {props.children}
        </Show>
      </Match>
      <Match when={state()?.busy}>
        {(busy) => (
          <Workbench focus={null} wants="debug">
            <div class="workbench-notice muted">{busy()}…</div>
          </Workbench>
        )}
      </Match>
    </Switch>
  );
}
