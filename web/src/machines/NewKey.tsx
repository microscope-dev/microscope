import { createSignal, For, Show } from "solid-js";

import { FormError, useAction } from "../auth/forms";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { toast } from "../ui/Toast";
import {
  createKey,
  defaultKeyName,
  enrollCommand,
  ENVIRONMENT,
  type OwnerId,
  parseTags,
} from "./api";

import styles from "./machines.module.css";

export interface Minted {
  id: number;
  name: string;
  org: OwnerId;
  enrollUrl: string;
}

const ENVIRONMENTS = ["prod", "staging", "dev"];

/**
 * Makes an enrollment key. Environments and tags the fleet already uses are offered as presets,
 * so new machines land next to their peers instead of under a misspelled tag.
 */
export function NewKeyForm(props: {
  org: OwnerId;
  environments: readonly string[];
  tags: Record<string, string[]>;
  submit: string;
  onMinted: (key: Minted) => void;
}) {
  const [name, setName] = createSignal("");
  const [environment, setEnvironment] = createSignal("prod");
  const [tags, setTags] = createSignal("");
  const ids = { name: uniqueId("name"), env: uniqueId("env"), tags: uniqueId("tags") };
  const known = () => [...new Set([...ENVIRONMENTS, ...props.environments])];
  const presets = () =>
    Object.entries(props.tags)
      .filter(([key]) => key !== ENVIRONMENT)
      .flatMap(([key, values]) => values.map((value) => `${key}=${value}`))
      .slice(0, 12);
  const mint = useAction(async () => {
    const parsed = parseTags(tags());
    if ("error" in parsed) {
      throw new Error(parsed.error);
    }
    const env = environment().trim();
    if (env === "") {
      throw new Error("Pick an environment.");
    }
    const keyName =
      name().trim() || defaultKeyName(env, new Date(), crypto.getRandomValues(new Uint8Array(2)));
    const made = await createKey(props.org, keyName, { ...parsed.tags, [ENVIRONMENT]: env });
    if (made.enroll_url === null) {
      throw new Error("This server has no public address for agents, so it cannot enroll them.");
    }
    props.onMinted({ id: made.id, name: made.name, org: props.org, enrollUrl: made.enroll_url });
    setName("");
  });
  const addPreset = (preset: string) => {
    const current = tags().trim();
    if (!current.split(",").some((each) => each.trim() === preset)) {
      setTags(current === "" ? preset : `${current}, ${preset}`);
    }
  };
  return (
    <form
      class={styles.form}
      aria-label="New enrollment key"
      onSubmit={(event) => {
        event.preventDefault();
        void mint.start();
      }}
    >
      <span class={styles.field}>
        <label for={ids.env}>Environment</label>
        <input
          id={ids.env}
          class={styles.input}
          list={`${ids.env}-list`}
          value={environment()}
          maxlength={256}
          spellcheck={false}
          autocomplete="off"
          onInput={(event) => setEnvironment(event.currentTarget.value)}
        />
        <datalist id={`${ids.env}-list`}>
          <For each={known()}>{(each) => <option value={each}>{each}</option>}</For>
        </datalist>
      </span>
      <span class={styles.search}>
        <label for={ids.tags}>Tags</label>
        <input
          id={ids.tags}
          class={styles.input}
          placeholder="team=payments, cluster=eu1"
          value={tags()}
          spellcheck={false}
          autocomplete="off"
          onInput={(event) => setTags(event.currentTarget.value)}
        />
      </span>
      <span class={styles.field}>
        <label for={ids.name}>Key name</label>
        <input
          id={ids.name}
          class={styles.input}
          placeholder="Optional"
          value={name()}
          maxlength={64}
          spellcheck={false}
          autocomplete="off"
          onInput={(event) => setName(event.currentTarget.value)}
        />
      </span>
      <Button type="submit" variant="primary" aria-disabled={aria(mint.busy())}>
        {props.submit}
      </Button>
      <Show when={presets().length > 0}>
        <div class={styles.chips} role="group" aria-label="Tags in use">
          <span class={styles.chipsLabel}>In use:</span>
          <For each={presets()}>
            {(preset) => (
              <Button
                variant="ghost"
                aria-label={`Add tag ${preset}`}
                onClick={() => addPreset(preset)}
              >
                + {preset}
              </Button>
            )}
          </For>
        </div>
      </Show>
      <FormError error={mint.error()} />
    </form>
  );
}

/** The one-liner that enrolls a machine with a just-made key. The secret is never shown again. */
export function EnrollCommand(props: { minted: Minted }) {
  const command = () => enrollCommand(props.minted.enrollUrl);
  const copy = () => {
    navigator.clipboard.writeText(command()).then(
      () => toast({ message: "Copied the command.", tone: "ok" }),
      () => toast({ message: "Could not copy. Select the command and copy it.", tone: "err" }),
    );
  };
  usePageCommands(() => [
    {
      id: "machine.enroll",
      title: "Copy enrollment command",
      group: "Machine",
      keywords: "install agent key",
      run: copy,
    },
  ]);
  return (
    <div class={styles.section} role="group" aria-label="Enroll command">
      <p>
        Run this on the machine, as root so the agent can use BPF. It holds the secret of{" "}
        <strong>{props.minted.name}</strong>, which is not shown again.
      </p>
      <code class={styles.code}>{command()}</code>
      <div class={styles.actions}>
        <Button variant="primary" onClick={copy}>
          Copy command
        </Button>
      </div>
      <p class={styles.muted}>
        To keep it running, put <code>enroll = "{props.minted.enrollUrl}"</code> in{" "}
        <code>/etc/microscope/agent.toml</code> and start the agent as a service.
      </p>
    </div>
  );
}
