import { createSignal, Match, Switch } from "solid-js";

import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";

import styles from "./profiler.module.css";

interface Uploaded {
  captureId: number;
  url: string;
  projectName: string;
  name: string;
  redactedCount: number;
}

type State =
  | { kind: "idle" }
  | { kind: "sending" }
  | { kind: "done"; uploaded: Uploaded }
  | { kind: "failed"; message: string };

/** The cloud page for an uploaded capture; services links its session, beside it. */
export function captureLink(uploaded: Pick<Uploaded, "url" | "captureId">): string {
  return uploaded.url.replace(
    /\/dashboards\/sessions\/\d+$/u,
    `/dashboards/captures/${uploaded.captureId}`,
  );
}

/**
 * Uploads a capture microscope web was started with, through it, with the account
 * `microscope auth login` saved. The capture is sanitized by the project's rules before it leaves.
 */
export function UploadDialog(props: {
  open: boolean;
  onClose: () => void;
  index: number;
  name: string;
}) {
  const [project, setProject] = createSignal("");
  const [state, setState] = createSignal<State>({ kind: "idle" });

  const send = async (event: SubmitEvent) => {
    event.preventDefault();
    setState({ kind: "sending" });
    try {
      const response = await fetch(`/api/captures/${props.index}/upload`, {
        method: "POST",
        credentials: "same-origin",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ project: project().trim() }),
      });
      if (!response.ok) {
        setState({ kind: "failed", message: await response.text() });
        return;
      }
      setState({ kind: "done", uploaded: (await response.json()) as Uploaded });
    } catch {
      setState({ kind: "failed", message: "microscope web is not running" });
    }
  };

  const close = () => {
    setState({ kind: "idle" });
    props.onClose();
  };

  return (
    <Dialog open={props.open} onClose={close} title={`Upload ${props.name}`}>
      <form class={styles.form} onSubmit={(event) => void send(event)}>
        <p class={styles.muted}>
          Uploads with the account <code>microscope auth login</code> saved. The project's sanitizer
          rules redact sensitive values before the capture leaves this machine.
        </p>
        <label class={styles.formField}>
          Project
          <input
            data-autofocus
            value={project()}
            placeholder="Your only writable project"
            onInput={(event) => setProject(event.currentTarget.value)}
          />
        </label>
        <Switch>
          <Match when={state().kind === "failed" ? state() : null}>
            {(failed) => (
              <p role="alert" class={styles.notice}>
                Could not upload: {(failed() as { message: string }).message}
              </p>
            )}
          </Match>
          <Match when={state().kind === "done" ? state() : null}>
            {(done) => {
              const uploaded = (done() as { uploaded: Uploaded }).uploaded;
              return (
                <p role="status">
                  Uploaded to {uploaded.projectName}
                  {uploaded.redactedCount > 0
                    ? `, with ${uploaded.redactedCount} sensitive values redacted`
                    : ""}
                  .{" "}
                  <a href={captureLink(uploaded)} target="_blank" rel="noreferrer">
                    Open it on microscope.dev
                  </a>
                </p>
              );
            }}
          </Match>
        </Switch>
        <div class={styles.actions}>
          <Button variant="ghost" onClick={close}>
            Close
          </Button>
          <Button variant="primary" type="submit" disabled={state().kind === "sending"}>
            {state().kind === "sending" ? "Uploading…" : "Upload"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}
