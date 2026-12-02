import { createEffect, createMemo, createSignal, For, onSettled, Show } from "solid-js";

import { type Command, matchCommands } from "./commands";
import { Dialog } from "./Dialog";
import { aria, uniqueId } from "./focus";

import styles from "./CommandPalette.module.css";

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  commands: readonly Command[];
}

/** Ctrl+K search over every command the current page offers. */
export function CommandPalette(props: CommandPaletteProps) {
  const id = uniqueId("palette");
  const [query, setQuery] = createSignal("");
  const [active, setActive] = createSignal(0);
  const results = createMemo(() => matchCommands(props.commands, query()));
  let list: HTMLDivElement | undefined;

  createEffect(
    () => props.open,
    (open) => {
      if (open) {
        setQuery("");
        setActive(0);
      }
    },
  );

  createEffect(
    () => active(),
    (at) => {
      list?.querySelector(`#${id}-option-${at}`)?.scrollIntoView({ block: "nearest" });
    },
  );

  const run = (command: Command | undefined) => {
    if (!command || command.disabled) {
      return;
    }
    props.onClose();
    // Run once the palette has closed and handed focus back, so the command can move it.
    onSettled(() => {
      command.run();
    });
  };

  const onKey = (event: KeyboardEvent) => {
    const count = results().length;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (count > 0) {
        const step = event.key === "ArrowDown" ? 1 : -1;
        setActive((at) => (at + step + count) % count);
      }
    } else if (event.key === "Enter") {
      event.preventDefault();
      run(results()[active()]);
    }
  };

  return (
    <Dialog
      open={props.open}
      onClose={props.onClose}
      title="Command palette"
      hideTitle
      variant="top"
    >
      <input
        data-autofocus
        class={styles.input}
        type="text"
        role="combobox"
        aria-label="Search commands"
        aria-expanded="true"
        aria-controls={`${id}-list`}
        aria-autocomplete="list"
        aria-activedescendant={results().length > 0 ? `${id}-option-${active()}` : undefined}
        placeholder="Search commands…"
        autocomplete="off"
        spellcheck={false}
        value={query()}
        onInput={(event) => {
          setQuery(event.currentTarget.value);
          setActive(0);
        }}
        onKeyDown={onKey}
      />
      <div
        ref={(element) => {
          list = element;
        }}
        id={`${id}-list`}
        role="listbox"
        aria-label="Commands"
        class={styles.list}
      >
        <For each={results()}>
          {(command, index) => (
            // Clicks pick an option; the input keeps keyboard focus, as a combobox expects.
            // oxlint-disable-next-line jsx-a11y/click-events-have-key-events
            <div
              id={`${id}-option-${index()}`}
              role="option"
              tabindex="-1"
              aria-selected={aria(index() === active())}
              aria-disabled={command.disabled ? "true" : undefined}
              class={styles.option}
              onClick={() => run(command)}
              onPointerMove={() => setActive(index())}
            >
              <span class={styles.group}>{command.group}</span>
              <span class={styles.title}>{command.title}</span>
              <Show when={command.shortcut}>{(shortcut) => <kbd>{shortcut()}</kbd>}</Show>
            </div>
          )}
        </For>
      </div>
      <Show when={results().length === 0}>
        <output class={styles.empty}>No commands match “{query()}”.</output>
      </Show>
    </Dialog>
  );
}
