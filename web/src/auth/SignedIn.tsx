import { useLocation, useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, Show } from "solid-js";

import { useSession } from "../shell/account";
import { LoadingState } from "../ui/States";
import { withNext } from "./next";

/** Sends a signed-out visitor to sign in and back. Children render once someone is signed in. */
export function SignedIn(props: { children: JSX.Element }) {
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
    <Show when={session.account()} fallback={<LoadingState label="Loading…" />}>
      {props.children}
    </Show>
  );
}
