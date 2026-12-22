import { onSettled } from "solid-js";

import { plainKey } from "../ui/keys";
import { usePageCommands } from "./pageCommands";

export interface KeyAction {
  /** One lowercase character. */
  key: string;
  title: string;
  run: () => void;
}

/** Runs actions on single keys, and lists them in the command palette, while mounted. */
export function usePageKeys(group: string, actions: readonly KeyAction[]): void {
  usePageCommands(() =>
    actions.map(({ key, title, run }) => ({
      id: `${group}.${key}`,
      group,
      title,
      shortcut: key.toUpperCase(),
      run,
    })),
  );
  const press = (event: KeyboardEvent) => {
    const key = plainKey(event)?.toLowerCase();
    const action = event.repeat ? undefined : actions.find((each) => each.key === key);
    if (action) {
      event.preventDefault();
      action.run();
    }
  };
  onSettled(() => {
    window.addEventListener("keydown", press);
    return () => window.removeEventListener("keydown", press);
  });
}
