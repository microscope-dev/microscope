import type { JSX } from "@solidjs/web";
import {
  createContext,
  createSignal,
  For,
  Match,
  onSettled,
  Show,
  Switch,
  useContext,
} from "solid-js";

import { aria, place, type Placement, uniqueId } from "./focus";

import styles from "./Menu.module.css";

export type MenuEntry =
  | {
      kind: "item";
      id: string;
      label: string;
      shortcut?: string;
      disabled?: boolean;
      /** A toggle when present, including when unchecked. */
      checked?: boolean;
      run: () => void;
    }
  | {
      kind: "link";
      id: string;
      label: string;
      href: string;
      shortcut?: string;
    }
  | { kind: "radio"; id: string; label: string; checked: boolean; run: () => void }
  | { kind: "separator"; id: string };

interface Opener {
  trigger: HTMLElement;
  active: boolean;
  open: (focus: "first" | "last") => void;
}

/** Lets the mouse and arrow keys switch between menus in an open menu bar. */
const MenuGroupContext = createContext<{ members: Set<Opener> } | null>(null);

export function MenuGroup(props: { label: string; children: JSX.Element; class?: string }) {
  return (
    <MenuGroupContext value={{ members: new Set() }}>
      <div role="group" aria-label={props.label} class={[styles.group, props.class]}>
        {props.children}
      </div>
    </MenuGroupContext>
  );
}

export interface MenuProps {
  /** Visible trigger content. */
  label: JSX.Element;
  /** Accessible name when the visible label is not text, such as an icon. */
  ariaLabel?: string;
  /** Names the trigger on hover, when its label is hidden. */
  title?: string | undefined;
  items: readonly MenuEntry[];
  placement?: Placement;
  triggerClass?: string;
}

export function Menu(props: MenuProps) {
  const id = uniqueId("menu");
  const group = useContext(MenuGroupContext);
  const [open, setOpen] = createSignal(false);
  let trigger: HTMLButtonElement | undefined;
  let panel: HTMLDivElement | undefined;
  let pendingFocus: "first" | "last" = "first";

  const items = () => [...(panel?.querySelectorAll<HTMLElement>("[data-menu-item]") ?? [])];

  const focusAt = (index: number) => {
    const all = items();
    const count = all.length;
    if (count > 0) {
      all[((index % count) + count) % count]?.focus();
    }
  };

  const show = (focus: "first" | "last") => {
    pendingFocus = focus;
    if (panel && !panel.matches(":popover-open")) {
      panel.showPopover();
    }
    focusAt(focus === "first" ? 0 : -1);
  };

  const hide = (restore: boolean) => {
    if (panel?.matches(":popover-open")) {
      panel.hidePopover();
    }
    if (restore) {
      trigger?.focus();
    }
  };

  const opener: Opener = {
    get trigger() {
      return trigger as HTMLElement;
    },
    get active() {
      // A press-and-drag can reach the next button before the first click completes.
      return this.trigger.matches(":active") || panel?.matches(":popover-open") === true;
    },
    open: (focus) => show(focus),
  };

  onSettled(() => {
    group?.members.add(opener);
    return () => group?.members.delete(opener);
  });

  const neighbor = (step: 1 | -1) => {
    if (!group) {
      return;
    }
    const members = [...group.members].toSorted((a, b) =>
      a.trigger.compareDocumentPosition(b.trigger) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1,
    );
    const at = members.indexOf(opener);
    const target = members[(at + step + members.length) % members.length];
    if (target && target !== opener) {
      hide(false);
      target.trigger.focus();
      target.open("first");
    }
  };

  const onTriggerEnter = (event: PointerEvent) => {
    if (!group || event.pointerType !== "mouse") {
      return;
    }
    if ([...group.members].some((member) => member !== opener && member.active)) {
      show("first");
    }
  };

  const onTriggerKey = (event: KeyboardEvent) => {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      show(event.key === "ArrowDown" ? "first" : "last");
    }
  };

  const onPanelKey = (event: KeyboardEvent) => {
    const all = items();
    const at = all.indexOf(document.activeElement as HTMLElement);
    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        focusAt(at + 1);
        break;
      case "ArrowUp":
        event.preventDefault();
        focusAt(at - 1);
        break;
      case "Home":
        event.preventDefault();
        focusAt(0);
        break;
      case "End":
        event.preventDefault();
        focusAt(-1);
        break;
      case "ArrowRight":
        event.preventDefault();
        neighbor(1);
        break;
      case "ArrowLeft":
        event.preventDefault();
        neighbor(-1);
        break;
      case "Escape":
        event.preventDefault();
        hide(true);
        break;
      case "Tab":
        hide(false);
        break;
      default:
        if (event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey) {
          const key = event.key.toLowerCase();
          const order = [...all.slice(at + 1), ...all.slice(0, at + 1)];
          order.find((item) => item.dataset.label?.toLowerCase().startsWith(key))?.focus();
        }
    }
  };

  const activate = (entry: MenuEntry) => {
    if (
      entry.kind === "separator" ||
      entry.kind === "link" ||
      (entry.kind === "item" && entry.disabled)
    ) {
      return;
    }
    hide(true);
    entry.run();
  };

  const bindPanel = (element: HTMLDivElement) => {
    panel = element;
    element.addEventListener("beforetoggle", (event) => {
      if ((event as ToggleEvent).newState === "open" && trigger) {
        place(element, trigger, props.placement ?? "bottom-start");
      }
    });
    element.addEventListener("toggle", (event) => {
      const opened = (event as ToggleEvent).newState === "open";
      setOpen(opened);
      if (opened && !element.contains(document.activeElement)) {
        focusAt(pendingFocus === "first" ? 0 : -1);
      }
      pendingFocus = "first";
    });
  };

  return (
    <>
      <button
        ref={(element) => {
          trigger = element;
        }}
        type="button"
        id={`${id}-trigger`}
        class={[styles.trigger, props.triggerClass]}
        aria-haspopup="menu"
        aria-expanded={aria(open())}
        aria-controls={id}
        aria-label={props.ariaLabel}
        title={props.title}
        popovertarget={id}
        onPointerEnter={onTriggerEnter}
        onKeyDown={onTriggerKey}
      >
        {props.label}
      </button>
      <div
        ref={bindPanel}
        id={id}
        popover="auto"
        role="menu"
        tabindex="-1"
        aria-labelledby={`${id}-trigger`}
        class={styles.panel}
        onKeyDown={onPanelKey}
      >
        <For each={props.items}>
          {(entry) => (
            <Switch>
              <Match when={entry.kind === "separator"}>
                <hr class={styles.separator} />
              </Match>
              <Match when={entry.kind === "link" ? entry : false}>
                {(link) => (
                  <a
                    href={link().href}
                    data-menu-item
                    data-label={link().label}
                    tabindex="-1"
                    role="menuitem"
                    class={styles.item}
                    onClick={() => hide(false)}
                  >
                    <span class={styles.check} aria-hidden="true" />
                    <span class={styles.label}>{link().label}</span>
                    <Show when={link().shortcut}>
                      {(shortcut) => <kbd class={styles.shortcut}>{shortcut()}</kbd>}
                    </Show>
                  </a>
                )}
              </Match>
              <Match when={entry.kind === "item" || entry.kind === "radio"}>
                <button
                  type="button"
                  data-menu-item
                  data-label={"label" in entry ? entry.label : ""}
                  tabindex="-1"
                  role={
                    entry.kind === "radio"
                      ? "menuitemradio"
                      : "checked" in entry
                        ? "menuitemcheckbox"
                        : "menuitem"
                  }
                  aria-checked={"checked" in entry ? aria(entry.checked) : undefined}
                  aria-disabled={entry.kind === "item" && entry.disabled ? "true" : undefined}
                  class={styles.item}
                  onClick={() => activate(entry)}
                >
                  <span class={styles.check} aria-hidden="true">
                    {"checked" in entry && entry.checked ? "✓" : ""}
                  </span>
                  <span class={styles.label}>{"label" in entry ? entry.label : ""}</span>
                  <Show when={entry.kind === "item" && entry.shortcut}>
                    {(shortcut) => <kbd class={styles.shortcut}>{shortcut()}</kbd>}
                  </Show>
                </button>
              </Match>
            </Switch>
          )}
        </For>
      </div>
    </>
  );
}
