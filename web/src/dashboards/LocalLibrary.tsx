import { useNavigate } from "@solidjs/router";
import { createSignal, For } from "solid-js";

import { AppPage } from "../pages/Placeholder";
import { handOff, openCaptureCommand } from "../profiler/handoff";
import { usePageCommands } from "../shell/chrome";
import { Button } from "../ui/Button";
import { Section } from "../ui/Section";
import { templates } from "./templates";

import styles from "../pages/pages.module.css";

export { templates };

export function LocalLibrary() {
  const navigate = useNavigate();
  usePageCommands(() => [openCaptureCommand(navigate)]);
  return (
    <AppPage title="Dashboards">
      <a href="/app/dashboards/local">Open the local run or capture</a>
      <Section title="Start a dashboard">
        <div class={styles.toolbar}>
          <For each={templates}>
            {([id, title]) => <a href={`/app/dashboards/local?starter=${id}`}>{title}</a>}
          </For>
          <a href="/app/dashboards/local?starter=blank">Blank dashboard</a>
        </div>
      </Section>
      <Dropzone />
    </AppPage>
  );
}

/** Files stay in this browser, including when opened from the cloud library. */
export function Dropzone() {
  const navigate = useNavigate();
  const [over, setOver] = createSignal(false);
  let picker: HTMLInputElement | undefined;
  const open = (files: readonly File[]) => {
    if (files.length > 0) {
      handOff(files);
      navigate("/app/dashboards/local");
    }
  };
  return (
    <div
      class={styles.drop}
      data-over={over() ? "" : undefined}
      data-dropzone
      onDragOver={(event) => {
        event.preventDefault();
        setOver(true);
      }}
      onDragLeave={() => setOver(false)}
      onDrop={(event) => {
        event.preventDefault();
        setOver(false);
        open([...(event.dataTransfer?.files ?? [])]);
      }}
    >
      <h2 class={styles.heading}>Open a .usprof capture</h2>
      <p class={styles.note}>
        Drop one here to explore it, or two to compare them. They open in this browser and are not
        uploaded.
      </p>
      <input
        ref={(element) => {
          picker = element;
        }}
        data-capture-picker
        type="file"
        accept=".usprof"
        multiple
        class="visually-hidden"
        aria-label="Choose capture files"
        tabindex="-1"
        onChange={(event) => open([...(event.currentTarget.files ?? [])])}
      />
      <Button onClick={() => picker?.click()}>Choose files…</Button>
    </div>
  );
}
