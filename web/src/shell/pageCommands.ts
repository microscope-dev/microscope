import { createEffect, createSignal } from "solid-js";

import type { Command } from "../ui/commands";

const [context, setContext] = createSignal<readonly (readonly Command[])[]>([]);

export const pageCommands = () => context().flat();

/** Nested controls contribute independently for as long as they are mounted. */
export function usePageCommands(read: () => readonly Command[]) {
  createEffect(read, (commands) => {
    setContext((all) => [...all, commands]);
    return () => setContext((all) => all.filter((each) => each !== commands));
  });
}

export function tabCommands(
  section: "Organization" | "Project",
  tabs: readonly { label: string; href: string; current: boolean }[],
  navigate: (href: string) => void,
): Command[] {
  return tabs
    .filter((tab) => !tab.current)
    .map(({ href, label }) => ({
      id: `tab:${href}`,
      group: "Go to",
      title: `${section} ${label.toLowerCase()}`,
      keywords: label === "Single sign-on" ? "sso saml" : "",
      run: () => navigate(href),
    }));
}
