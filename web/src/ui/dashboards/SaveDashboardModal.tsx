import { useNavigate } from "@solidjs/router";
import { createMemo, createSignal, For, Show } from "solid-js";

import {
  activeView,
  closeSaveDashboardDialog,
  dashboardsApi,
  useDashboardsWindow,
} from "../../dashboards";
import { toHref } from "../../history";
import { profilerDashboardPath } from "../../routes";
import { flash } from "../../tab";
import { standalone } from "../../target";
import { saveLayout } from "../../workbench/saved";
import { workbench } from "../../workbench/store";
import { useDialogFocus } from "../dialog";

function SaveDashboardDialog() {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [notes, setNotes] = createSignal("");
  const [projectId, setProjectId] = createSignal<string>("");
  const [busy, setBusy] = createSignal(false);
  const [err, setErr] = createSignal<string | null>(null);
  let dialog: HTMLDivElement | undefined;
  useDialogFocus(() => dialog);

  const cur = activeView.getState();
  const projects = createMemo(() => cur.dimensions?.projects ?? []);

  const onSubmit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!name().trim()) {
      return;
    }
    setBusy(true);
    setErr(null);
    try {
      const current = activeView.getState();
      const savedLayout = JSON.parse(saveLayout(workbench.getState().layout)) as unknown;
      const created = await dashboardsApi.createDashboard({
        org_id: current.orgId,
        project_id: projectId() === "" ? null : Number(projectId()),
        name: name().trim(),
        layout: savedLayout,
        scope: current.scope,
        notes: notes(),
      });
      closeSaveDashboardDialog();
      flash(`Saved dashboard "${created.name}".`);
      navigate(toHref(profilerDashboardPath(created.id)));
    } catch (failure) {
      setErr(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div class="overlay machines-overlay">
      {/* oxlint-disable-next-line jsx-a11y/no-noninteractive-element-interactions */}
      <div
        class="machines dash-save-dialog"
        // oxlint-disable-next-line jsx-a11y/prefer-tag-over-role
        role="dialog"
        aria-modal="true"
        aria-label="Save as dashboard"
        data-keys="escape"
        ref={(node) => {
          dialog = node;
        }}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.preventDefault();
            closeSaveDashboardDialog();
          }
        }}
      >
        <header class="machines-head">
          <h2>Save as dashboard</h2>
          <button
            type="button"
            class="machines-close"
            aria-label="Close"
            onClick={closeSaveDashboardDialog}
          >
            ×
          </button>
        </header>
        <form class="dash-save-form" onSubmit={(e) => void onSubmit(e)}>
          <label class="dash-field">
            <span>Name</span>
            <input
              type="text"
              class="input"
              required
              value={name()}
              placeholder="e.g. Checkout latency"
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </label>
          <Show when={projects().length > 0}>
            <label class="dash-field">
              <span>Project</span>
              <select
                class="input"
                value={projectId()}
                onChange={(e) => setProjectId(e.currentTarget.value)}
              >
                <option value="">Organization-wide (owners only)</option>
                <For each={projects()}>{(p) => <option value={p.id}>{p.name}</option>}</For>
              </select>
            </label>
          </Show>
          <label class="dash-field">
            <span>Description</span>
            <textarea
              class="input dash-notes"
              rows={3}
              value={notes()}
              onInput={(e) => setNotes(e.currentTarget.value)}
            />
          </label>
          <Show when={err()}>
            {(msg) => (
              <p class="error" role="alert">
                {msg()}
              </p>
            )}
          </Show>
          <div class="actions">
            <button type="submit" class="button" disabled={busy()}>
              Save dashboard
            </button>
            <button type="button" class="tb ghost" onClick={closeSaveDashboardDialog}>
              Cancel
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}

export function SaveDashboardModal() {
  if (!standalone) {
    return null;
  }
  const saveOpen = useDashboardsWindow((w) => w.saveDialogOpen);
  return (
    <Show when={saveOpen()}>
      <SaveDashboardDialog />
    </Show>
  );
}
