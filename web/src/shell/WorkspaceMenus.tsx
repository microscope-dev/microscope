import { useNavigate } from "@solidjs/router";
import { For } from "solid-js";

import type { Command } from "../ui/commands";
import { Menu, type MenuEntry, MenuGroup } from "../ui/Menu";
import { usePageCommands } from "./pageCommands";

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
              title: entry.label,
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
  usePageCommands(() => menuCommands(props.menus, navigate));
  return (
    <MenuGroup label="Workspace menus">
      <For each={props.menus}>{(menu) => <Menu label={menu.label} items={menu.items} />}</For>
    </MenuGroup>
  );
}
