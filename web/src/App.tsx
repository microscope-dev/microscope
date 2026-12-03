import { createRouter, type RouterHistory } from "@solidjs/router";
import { createSignal, onSettled, Show, untrack } from "solid-js";

import { onUnauthorized } from "./api";
import { createProducts, type Product, ProductsContext } from "./product";
import { PRODUCTS } from "./products";
import { appRoutes } from "./routes";
import { detectRuntime, type Runtime, RuntimeContext } from "./runtime";
import { type Account, fetchAccount, type Session, SessionContext } from "./shell/account";
import { Shell } from "./shell/Shell";
import { ErrorState, LoadingState } from "./ui/States";

function Routed(props: {
  runtime: Runtime;
  products: readonly Product[];
  history?: RouterHistory;
}) {
  // The router and its routes are made once, so these never change after mount.
  const { runtime, history } = untrack(() => ({ runtime: props.runtime, history: props.history }));
  const products = createProducts(untrack(() => props.products));
  // Nobody signs in to `microscope web`, so local mode knows the answer up front.
  const local = runtime.mode === "local";
  const [account, setAccount] = createSignal<Account | null | undefined>(local ? null : undefined);
  const Router = createRouter({ routes: appRoutes(products), ...(history ? { history } : {}) });

  // Answers can come back out of order, such as the first page load's and the one after a
  // login link; only the newest question, or a sign-out after it, decides who is signed in.
  let asked = 0;
  const session: Session = {
    account,
    signedOut: () => {
      asked += 1;
      setAccount(null);
    },
    refresh: async () => {
      asked += 1;
      const mine = asked;
      let found: Account | null;
      try {
        found = await fetchAccount();
      } catch (error) {
        // Only a 401 means nobody is signed in; a failed check says nothing about it. The
        // first check still has to settle, or every page would wait on it.
        if (mine === asked && account() === undefined) {
          setAccount(null);
        }
        throw error;
      }
      if (mine === asked) {
        setAccount(found);
      }
      return found;
    },
  };

  onSettled(() => {
    if (local) {
      return;
    }
    void session.refresh().catch(() => null);
    // A 401 while signed in means the session ended, such as when its cookie expired. Asking
    // again clears the account, so the page's guard sends the person to sign in and back.
    // A page's requests fail together, so their 401s share one check.
    let checking = false;
    return onUnauthorized(() => {
      if (account() && !checking) {
        checking = true;
        void session
          .refresh()
          .catch(() => null)
          .finally(() => {
            checking = false;
          });
      }
    });
  });

  return (
    <RuntimeContext value={runtime}>
      <ProductsContext value={products}>
        <SessionContext value={session}>
          <Router>
            {(section) => (
              <Shell account={account() ?? null} onSignedOut={session.signedOut}>
                {section.children}
              </Shell>
            )}
          </Router>
        </SessionContext>
      </ProductsContext>
    </RuntimeContext>
  );
}

/**
 * Finds out which server it runs on, then mounts the router and the shell. Tests pass their
 * own products to check that a new one plugs in.
 */
export function App(props: { history?: RouterHistory; products?: readonly Product[] }) {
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
        <Routed
          runtime={found()}
          products={props.products ?? PRODUCTS}
          {...(props.history ? { history: props.history } : {})}
        />
      )}
    </Show>
  );
}
