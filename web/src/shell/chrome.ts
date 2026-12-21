import { createEffect, createSignal, onSettled } from "solid-js";

import type { Command } from "../ui/commands";
import type { MenuEntry } from "../ui/Menu";

/** One top bar menu a workspace adds, such as File or Debug. */
export interface WorkspaceMenu {
  label: string;
  items: readonly MenuEntry[];
}

interface Chrome {
  menus: readonly WorkspaceMenu[];
  commands: readonly Command[];
}

const EMPTY: Chrome = { menus: [], commands: [] };

const [chrome, setChrome] = createSignal<Chrome>(EMPTY);

export const workspaceMenus = () => chrome().menus;
export const pageCommands = () => chrome().commands;

interface Trail {
  parents?: readonly { label: string; href: string }[];
  current: string;
}

const [breadcrumbs, setTrail] = createSignal<Trail>();
export { breadcrumbs };

/** Read names from the mounted page so the shell never has to fetch a resource. */
export function useBreadcrumbs(read: () => Trail) {
  createEffect(read, (trail) => {
    setTrail(trail);
    return () => setTrail((current) => (current === trail ? undefined : current));
  });
}

/**
 * Called by a workspace to fill the top bar's menu slot and add its commands to Ctrl+K while
 * it is mounted. The slot empties when it unmounts, unless the next workspace already took it.
 */
export function useWorkspaceChrome(own: {
  menus: readonly WorkspaceMenu[];
  commands?: readonly Command[];
}): void {
  const mine: Chrome = { menus: own.menus, commands: own.commands ?? [] };
  onSettled(() => {
    setChrome(mine);
    return () => setChrome((current) => (current === mine ? EMPTY : current));
  });
}
