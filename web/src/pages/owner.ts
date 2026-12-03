import { useLocation } from "@solidjs/router";
import { createEffect, createSignal, untrack } from "solid-js";

import type { Org } from "../orgs/api";
import { int } from "../url";
import { useQuery } from "../useQuery";

const KEY = "microscope-owner";
const OWNER = { owner: int(0) };

function remembered(): number {
  try {
    return OWNER.owner.parse(localStorage.getItem(KEY) ?? "") ?? 0;
  } catch {
    return 0;
  }
}

function remember(owner: number) {
  try {
    localStorage.setItem(KEY, String(owner));
  } catch {
    // Storage can be disabled; the URL still says whose fleet it is.
  }
}

/**
 * Whose fleet Home and the Profiler hub show; 0 is Personal. A URL that names no owner opens
 * the one last shown on either page, while the person is still in that org, so someone whose
 * machines all live in an org does not land on an empty Personal every time. The org is null
 * until that is settled, so nothing loads for the wrong owner.
 */
export function useOwner(orgs: () => readonly Org[] | null): {
  org: () => number | null;
  /** The owner the picker shows, which may still be on its way into the URL. */
  shown: () => number;
  pick: (owner: number) => void;
} {
  const location = useLocation();
  const [query, setQuery] = useQuery(OWNER);
  const named = untrack(() => new URLSearchParams(location.search).has("owner"));
  const last = named ? 0 : remembered();
  // The remembered org, until the URL names it or it turns out the person left it.
  const [waiting, setWaiting] = createSignal<number | null>(last === 0 ? null : last);

  createEffect(
    () => [orgs(), query().owner] as const,
    ([list, now]) => {
      const want = waiting();
      if (want === null || list === null) {
        return;
      }
      if (now === want || !list.some((each) => each.id === want)) {
        setWaiting(null);
      } else {
        setQuery({ owner: want }, { replace: true });
      }
    },
  );
  const org = () => (waiting() === null ? query().owner : null);
  createEffect(org, (owner) => {
    if (owner !== null) {
      remember(owner);
    }
  });
  return {
    org,
    shown: () => waiting() ?? query().owner,
    pick: (owner) => {
      setWaiting(null);
      setQuery({ owner });
    },
  };
}
