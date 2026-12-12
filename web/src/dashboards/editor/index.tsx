import { createSignal, For, onCleanup, onSettled, Show } from "solid-js";

import { Button } from "../../ui/Button";
import { Dialog } from "../../ui/Dialog";
import type { Source } from "../Board";
import { markOf, type Dashboard, type Panel } from "../model";
import { parseDashboard } from "../validate";
import { arrange, freshId } from "./draft";
import { defaultSql, PanelForm } from "./PanelForm";

import styles from "./editor.module.css";

interface Props {
  dashboard: Dashboard;
  change: (board: Dashboard) => void;
  source: Source;
}

export function Editor(props: Props) {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Button onClick={() => setOpen(true)}>Edit</Button>
      <Show when={open()}>
        <Session
          dashboard={props.dashboard}
          source={props.source}
          change={props.change}
          close={() => setOpen(false)}
        />
      </Show>
    </>
  );
}

function Session(props: Props & { close: () => void }) {
  const original = props.dashboard;
  const history: Dashboard[] = [];
  const [draft, setDraft] = createSignal(original);
  const [json, setJson] = createSignal<string>();
  const [panel, edit] = createSignal<Panel | null>(null);
  const [error, fail] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const dirty = () => draft() !== original || panel() !== null || json() !== undefined;
  function warn(event: BeforeUnloadEvent) {
    if (dirty()) event.preventDefault();
  }
  onSettled(() => {
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  });
  function cancel() {
    fail("");
    edit(null);
    setJson(undefined);
  }
  function record(next: Dashboard) {
    history.push(draft());
    setDraft(next);
    cancel();
  }
  async function apply(text: string | File) {
    setBusy(true);
    try {
      record(await parseDashboard(typeof text === "string" ? text : await text.text()));
    } catch (reason) {
      fail(String(reason));
    } finally {
      setBusy(false);
    }
  }
  function add() {
    const base = { title: "New panel", id: freshId(draft()), width: 6 };
    edit(
      props.source.kind === "capture"
        ? { ...base, profile: "cpu", view: "flame" }
        : {
            ...base,
            sql: defaultSql,
            view: "logs",
          },
    );
  }
  let disposed = false;
  onCleanup(() => {
    disposed = true;
  });
  function close() {
    if (!disposed && !busy() && (!dirty() || window.confirm("Discard dashboard edits?")))
      props.close();
  }
  function save(copy: boolean) {
    if (
      props.dashboard !== original &&
      !window.confirm("The dashboard changed. Replace it with your draft?")
    )
      return;
    const board = draft();
    props.change(copy ? { ...board, title: `${board.title} (copy)` } : board);
    props.close();
  }
  return (
    <div class={styles.editor}>
      <Dialog open title="Edit dashboard" variant="drawer" onClose={close}>
        <small>
          {props.source.name}
          {dirty() ? " · Unsaved edits" : ""}
        </small>
        <fieldset disabled={busy()}>
          <Show when={panel()} keyed>
            {(initial) => (
              <PanelForm
                initial={initial}
                source={props.source}
                cancel={cancel}
                apply={(next) => {
                  const board = draft();
                  const panels = board.panels.includes(initial)
                    ? board.panels.map((p) => (p === initial ? next : p))
                    : [...board.panels, next];
                  void apply(JSON.stringify({ ...board, panels }));
                }}
              />
            )}
          </Show>
          <Show when={json() !== undefined}>
            <label>
              Dashboard JSON
              <textarea
                rows={20}
                spellcheck={false}
                value={json() ?? ""}
                onInput={(e) => setJson(e.currentTarget.value)}
              />
            </label>
            <div class={styles.row}>
              <Button variant="primary" onClick={() => apply(json() ?? "")}>
                Apply
              </Button>
              <Button onClick={cancel}>Cancel</Button>
            </div>
          </Show>
          <Show when={!panel() && json() === undefined}>
            <div class={styles.row}>
              <Button onClick={add}>Add panel</Button>
              <Button onClick={() => setJson(JSON.stringify(draft(), null, 2))}>Edit JSON</Button>
              <Button
                disabled={draft() === original}
                onClick={() => {
                  setDraft(history.pop() ?? original);
                  fail("");
                }}
              >
                Undo
              </Button>
            </div>
            <label>
              Import JSON{" "}
              <input
                type="file"
                accept=".json,application/json"
                onChange={(e) => {
                  const file = e.currentTarget.files?.[0];
                  e.currentTarget.value = "";
                  if (file) void apply(file);
                }}
              />
            </label>
            <strong>{draft().title}</strong>
            <For each={draft().panels}>
              {(item, index) => (
                <div class={styles.row} role="group" aria-label={item.title}>
                  <span class={styles.panel}>
                    {item.title}
                    <br />
                    <small>
                      {markOf(item.view)} · {item.width}/12
                    </small>
                  </span>
                  <Button onClick={() => edit(item)}>Edit panel</Button>
                  <Button
                    disabled={index() === 0}
                    onClick={() => record(arrange(draft(), item, "up"))}
                  >
                    Up
                  </Button>
                  <Button
                    disabled={index() === draft().panels.length - 1}
                    onClick={() => record(arrange(draft(), item, "down"))}
                  >
                    Down
                  </Button>
                  <Button onClick={() => record(arrange(draft(), item, "duplicate"))}>
                    Duplicate
                  </Button>
                  <Button variant="danger" onClick={() => record(arrange(draft(), item, "remove"))}>
                    Remove
                  </Button>
                </div>
              )}
            </For>
            <div class={styles.row}>
              <Button variant="primary" disabled={!dirty()} onClick={() => save(false)}>
                Save
              </Button>
              <Button onClick={() => save(true)}>Save as copy</Button>
              <Button onClick={close}>Cancel</Button>
            </div>
            <small>Changes stay in this session. Export JSON to keep a file.</small>
          </Show>
        </fieldset>
        <Show when={error()}>
          <p role="alert">{error()}</p>
        </Show>
      </Dialog>
    </div>
  );
}
