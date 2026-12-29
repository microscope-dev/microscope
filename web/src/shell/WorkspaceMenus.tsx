import { useNavigate } from "@solidjs/router";
import { createContext, For, Show, useContext } from "solid-js";

import type { Command } from "../ui/commands";
import { Menu, type MenuEntry, MenuGroup } from "../ui/Menu";
import { usePageCommands } from "./pageCommands";
import { BrandMark } from "./Sidebar";

export const WorkspaceNavigation = createContext<() => readonly MenuEntry[] | undefined>();

/** One menu of a workspace, such as File or Debug. */
export interface WorkspaceMenu {
  label: string;
  items: readonly MenuEntry[];
}

function menuCommands(
  menus: readonly WorkspaceMenu[],
  navigate: (href: string) => void,
): Command[] {
  return menus.flatMap((menu) =>
    menu.items.flatMap((entry): Command[] =>
      entry.kind === "separator"
        ? []
        : [
            {
              id: `menu-${menu.label}-${entry.id}`,
              group: menu.label,
              title:
                entry.kind === "item" && entry.checked !== undefined
                  ? `${entry.label} (${entry.checked ? "on" : "off"})`
                  : entry.label,
              ...(entry.kind !== "radio" && entry.shortcut ? { shortcut: entry.shortcut } : {}),
              ...(entry.kind === "item" && entry.disabled ? { disabled: true } : {}),
              run: entry.kind === "link" ? () => navigate(entry.href) : entry.run,
            },
          ],
    ),
  );
}

/** A workspace's menus, for its toolbar. Ctrl+K lists what is in them while they show. */
export function WorkspaceMenus(props: { menus: readonly WorkspaceMenu[] }) {
  const navigate = useNavigate();
  const navigation = useContext(WorkspaceNavigation);
  usePageCommands(() => menuCommands(props.menus, navigate));
  return (
    <>
      <Show when={navigation?.()}>
        <BrandMark />
      </Show>
      <MenuGroup label="Workspace menus">
        <For each={props.menus}>
          {(menu, index) => (
            <Menu
              label={menu.label}
              items={index() === 0 ? [...menu.items, ...(navigation?.() ?? [])] : menu.items}
            />
          )}
        </For>
      </MenuGroup>
    </>
  );
}
