import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, createSignal, For, onSettled, Show } from "solid-js";

import { withNext } from "../auth/next";
import { AppPage } from "../pages/Placeholder";
import { useSession } from "../shell/account";
import { ErrorState, LoadingState } from "../ui/States";

import styles from "./account.module.css";

const PAGES = [
  { href: "/app/account", label: "Overview" },
  { href: "/app/account/security", label: "Security" },
  { href: "/app/account/tokens", label: "CLI tokens" },
  { href: "/app/account/preferences", label: "Preferences" },
  { href: "/app/account/data/services", label: "Data" },
] as const;

/** Data has a tab in its path, so any of its tabs marks its link current. */
const current = (path: string, href: string) =>
  path === href || (href.startsWith("/app/account/data/") && path.startsWith("/app/account/data/"));

/**
 * The frame of every account page: a title, links between the pages, and a guard that sends a
 * signed-out visitor to sign in and back. The page itself only renders once someone is signed in.
 */
export function AccountFrame(props: { title: string; children: JSX.Element }) {
  const session = useSession();
  const location = useLocation();
  const navigate = useNavigate();

  createEffect(
    () => ({ account: session.account(), here: `${location.pathname}${location.search}` }),
    ({ account, here }) => {
      if (account === null) {
        navigate(withNext("/app/login", here), { replace: true });
      }
    },
  );

  return (
    <AppPage title={props.title}>
      <nav class={styles.tabs} aria-label="Account pages">
        <For each={PAGES}>
          {(page) => (
            <a
              href={page.href}
              class={styles.tab}
              aria-current={current(location.pathname, page.href) ? "page" : undefined}
            >
              {page.label}
            </a>
          )}
        </For>
      </nav>
      <Show when={session.account()} fallback={<LoadingState label="Loading…" />}>
        {props.children}
      </Show>
    </AppPage>
  );
}

/** A titled block on an account page. */
export function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class={styles.section} aria-label={props.title}>
      <h2 class={styles.heading}>{props.title}</h2>
      {props.children}
    </section>
  );
}

/**
 * Loads something once the page has mounted. `reload` fetches again after a change; the old
 * value stays on screen until the new one arrives. Only the latest fetch is kept, so answers
 * that arrive out of order never put older data back, and every reload resolves once the
 * latest one has landed.
 */
export function useLoad<T>(fetch: () => Promise<T>) {
  const [value, setValue] = createSignal<{ data: T } | null>(null);
  const [error, setError] = createSignal<unknown>(null);
  let asked = 0;
  let latest: Promise<void> = Promise.resolve();
  const settled = async (waited: Promise<void>): Promise<void> => {
    await waited;
    if (waited !== latest) {
      await settled(latest);
    }
  };
  const reload = async () => {
    asked += 1;
    const mine = asked;
    latest = (async () => {
      try {
        const data = await fetch();
        if (mine === asked) {
          setValue({ data });
          setError(null);
        }
      } catch (failure) {
        if (mine === asked) {
          setError(failure);
        }
      }
    })();
    await settled(latest);
  };
  onSettled(() => {
    void reload();
  });
  return { loaded: value, error, reload };
}

/**
 * Shows what useLoad loaded, a spinner until then, or the error with a retry. The children
 * render once and read the data through an accessor, so a reload keeps their own state. A
 * reload that fails shows its error under the old data, which may be out of date.
 */
export function Loaded<T>(props: {
  load: ReturnType<typeof useLoad<T>>;
  what: string;
  children: (data: () => T) => JSX.Element;
}) {
  return (
    <Show
      when={props.load.loaded()}
      fallback={
        <Show
          when={props.load.error()}
          fallback={<LoadingState label={`Loading ${props.what}…`} />}
        >
          {(error) => (
            <ErrorState
              title={`Could not load ${props.what}`}
              error={error()}
              onRetry={() => void props.load.reload()}
            />
          )}
        </Show>
      }
    >
      {(box) => (
        <>
          {props.children(() => box().data)}
          <Show when={props.load.error()}>
            {(error) => (
              <ErrorState
                title={`Could not reload ${props.what}`}
                error={error()}
                onRetry={() => void props.load.reload()}
              />
            )}
          </Show>
        </>
      )}
    </Show>
  );
}
