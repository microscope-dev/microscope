import { createContext, useContext } from "solid-js";

import { errorMessage, isStatus } from "../auth/errors";
import { useAction } from "../auth/forms";
import { toast } from "../ui/Toast";
import type { MyInvitation, Org } from "./api";

/** The orgs you are in and the ones asking you to join, shared by every org page. */
export interface OrgsCatalog {
  orgs: () => Org[];
  invitations: () => MyInvitation[];
  /** Loads the orgs and invitations again, such as after a rename or a join. */
  reload: () => Promise<void>;
  openCreate: () => void;
}

export const CatalogContext = createContext<OrgsCatalog | null>(null);

export function useOrgsCatalog(): OrgsCatalog {
  const catalog = useContext(CatalogContext);
  if (!catalog) {
    throw new Error("useOrgsCatalog needs an OrgsShell above it");
  }
  return catalog;
}

/** The org a page is about, and a way to ask services again after something changed it. */
export interface OrgView {
  org: () => Org;
  owner: () => boolean;
  reload: () => Promise<void>;
}

// Null outside an org; Solid throws on reading a context nobody set, so it needs a default.
export const OrgContext = createContext<OrgView | null>(null);

export function useOrg(): OrgView {
  const view = useContext(OrgContext);
  if (!view) {
    throw new Error("useOrg needs an OrgDetail above it");
  }
  return view;
}

/** The org a page is about, or null on a page that is not about one. */
export const useOrgIfAny = (): OrgView | null => useContext(OrgContext);

/**
 * useAction for org pages. A 403 means services thinks this person can no longer do that, such
 * as when another owner just made them a member, and a 404 that they are no longer in the org,
 * so the org is loaded again and the page hides what they cannot do.
 */
export function useOrgAction<A extends unknown[]>(run: (...args: A) => Promise<void>) {
  const view = useOrg();
  return useAction(async (...args: A) => {
    try {
      await run(...args);
    } catch (error) {
      if (isStatus(error, 403) || isStatus(error, 404)) {
        // The reload may hide the form that failed along with its error, so say it here too.
        const why =
          error.status === 403 ? "Your role may have changed." : "The page was out of date.";
        toast({ message: `${errorMessage(error)} ${why}`, tone: "err" });
        void view.reload();
      }
      throw error;
    }
  });
}
