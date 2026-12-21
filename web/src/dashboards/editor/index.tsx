import { createSignal, For, onCleanup, onSettled, Show, untrack } from "solid-js";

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

export function Editor(props: Props & { layout?: boolean }) {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Button onClick={() => setOpen(true)}>{props.layout ? "Edit layout" : "Edit"}</Button>
      <Show when={open()}>
        <Session
          dashboard={props.dashboard}
          source={props.source}
          change={props.change}
          layout={props.layout ?? false}
          close={() => setOpen(false)}
        />
      </Show>
    </>
  );
}

export function newPanel(board: Dashboard, source: Source): Panel {
  const base = { title: "New panel", id: freshId(board), width: 6 };
  return source.kind === "capture"
    ? { ...base, profile: "cpu", view: "flame" }
    : { ...base, sql: defaultSql, view: "logs" };
}

export function Session(
  props: Props & { close: () => void; initialPanel?: Panel; layout?: boolean },
) {
  const original = untrack(() => props.dashboard);
  const history: Dashboard[] = [];
  const [draft, setDraft] = createSignal(original);
  const [json, setJson] = createSignal<string>();
  const [panel, edit] = createSignal<Panel | null>(props.initialPanel ?? null);
  const [error, fail] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [panelDirty, setPanelDirty] = createSignal(false);
  const dirty = () => draft() !== original || panelDirty() || json() !== undefined;
  function warn(event: BeforeUnloadEvent) {
    if (dirty()) event.preventDefault();
  }
  onSettled(() => {
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  });
  function cancel() {
    fail("");
    setPanelDirty(false);
    edit(null);
    setJson(undefined);
  }
  function record(next: Dashboard) {
    history.push(draft());
    setDraft(next);
    cancel();
  }
  async function apply(input: string | File | Dashboard) {
    setBusy(true);
    try {
      const next = await parseDashboard(input instanceof File ? await input.text() : input);
      if (disposed) return;
      if (props.initialPanel) save(false, next);
      else record(next);
    } catch (reason) {
      fail(String(reason));
    } finally {
      setBusy(false);
    }
  }
  let disposed = false;
  onCleanup(() => {
    disposed = true;
  });
  function close() {
    if (
      !disposed &&
      !busy() &&
      (!dirty() ||
        window.confirm(props.initialPanel ? "Discard panel edits?" : "Discard dashboard edits?"))
    )
      props.close();
  }
  function save(copy: boolean, board = draft()) {
    if (
      props.dashboard !== original &&
      !window.confirm("The dashboard changed. Replace it with your draft?")
    )
      return;
    props.change(copy ? { ...board, title: `${board.title} (copy)` } : board);
    props.close();
  }
  return (
    <div class={styles.session}>
      <Dialog
        open
        title={
          props.initialPanel
            ? original.panels.includes(props.initialPanel)
              ? "Edit panel"
              : "Add panel"
            : "Edit dashboard"
        }
        variant="wide"
        onClose={close}
      >
        <small>
          {props.source.name}
          {dirty() ? " · Unsaved edits" : ""}
        </small>
        <fieldset class={[styles.frame, panel() && styles.fill]} disabled={busy()}>
          <Show when={panel()} keyed>
            {(initial) => (
              <PanelForm
                initial={initial}
                source={props.source}
                dirty={setPanelDirty}
                cancel={props.initialPanel ? props.close : cancel}
                apply={(next) => {
                  const board = draft();
                  const panels = board.panels.includes(initial)
                    ? board.panels.map((p) => (p === initial ? next : p))
                    : [...board.panels, next];
                  void apply({ ...board, panels });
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
              <Button onClick={() => edit(newPanel(draft(), props.source))}>Add panel</Button>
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
                {props.layout ? "Apply layout" : "Save"}
              </Button>
              <Show when={!props.layout}>
                <Button onClick={() => save(true)}>Save as copy</Button>
              </Show>
              <Button onClick={close}>Cancel</Button>
            </div>
            <Show when={!props.layout}>
              <small>Changes stay in this session. Export JSON to keep a file.</small>
            </Show>
          </Show>
        </fieldset>
        <Show when={error()}>
          <p role="alert">{error()}</p>
        </Show>
      </Dialog>
    </div>
  );
}
