import { createRouter, type RouterHistory } from "@solidjs/router";
import { createSignal, onSettled, Show } from "solid-js";

import { routes } from "./routes";
import { detectRuntime, type Runtime, RuntimeContext } from "./runtime";
import { type Account, fetchAccount } from "./shell/account";
import { Shell } from "./shell/Shell";
import { ErrorState, LoadingState } from "./ui/States";

function Routed(props: { runtime: Runtime; history?: RouterHistory }) {
  const [account, setAccount] = createSignal<Account | null>(null);
  const Router = createRouter({ routes, ...(props.history ? { history: props.history } : {}) });

  onSettled(() => {
    if (props.runtime.mode === "cloud") {
      fetchAccount().then(setAccount, () => setAccount(null));
    }
  });

  return (
    <RuntimeContext value={props.runtime}>
      <Router>
        {(section) => (
          <Shell account={account()} onSignedOut={() => setAccount(null)}>
            {section.children}
          </Shell>
        )}
      </Router>
    </RuntimeContext>
  );
}

/** Finds out which server it runs on, then mounts the router and the shell. */
export function App(props: { history?: RouterHistory }) {
  const [runtime, setRuntime] = createSignal<Runtime | null>(null);
  const [failure, setFailure] = createSignal<unknown>(null);

  const detect = () => {
    setFailure(null);
    detectRuntime().then(setRuntime, setFailure);
  };
  onSettled(detect);

  return (
    <Show
      when={runtime()}
      fallback={
        <Show when={failure()} fallback={<LoadingState label="Connecting…" />}>
          {(error) => (
            <ErrorState
              title="Could not reach the Microscope server"
              error={error()}
              onRetry={detect}
            />
          )}
        </Show>
      }
    >
      {(found) => (
        <Routed runtime={found()} {...(props.history ? { history: props.history } : {})} />
      )}
    </Show>
  );
}
