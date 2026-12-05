import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { errorMessage } from "../auth/errors";
import { FormError } from "../auth/forms";
import { Section, Select } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import {
  type Action,
  ACTIONS,
  createPrivacyRule,
  deletePrivacyRule,
  type Draft,
  fetchPrivacy,
  type Owner,
  type Preview,
  previewPrivacy,
  type Privacy,
  type PrivacyRule,
  setBuiltins,
} from "./api";
import { Checks, Input, ReadOnly, useDataAction } from "./parts";

import styles from "../orgs/orgs.module.css";

const ACTION_LABEL: Record<Action, string> = {
  redact: "Replace with [redacted]",
  hash: "Replace with a keyed hash",
  mask: "Mask all but the ends",
  "drop-field": "Drop the field",
  "drop-record": "Drop the whole record",
};

/** How long typing must pause before the preview asks services again. */
const PREVIEW_DELAY_MS = 250;

function Builtins(props: { owner: Owner; data: Privacy; onChanged: () => Promise<void> }) {
  // Shows a choice at once and puts it back if services refuses it. A reload shows what
  // services has again.
  const [chosen, setChosen] = createSignal(() =>
    props.data.builtins.filter((each) => each.enabled).map((each) => each.name),
  );
  const save = useDataAction(props.onChanged, async (next: string[], before: string[]) => {
    setChosen(next);
    try {
      await setBuiltins(props.owner, next);
    } catch (error) {
      setChosen(before);
      throw error;
    }
    await props.onChanged();
  });
  return (
    <Section title="Built-in rules">
      <p class={styles.muted}>
        Some rules are always on. The rest cost a little CPU on each agent, so they are off until
        you turn them on.
      </p>
      <Checks
        legend="Redact these everywhere"
        options={props.data.builtins.map((each) => ({
          value: each.name,
          label: each.locked ? `${each.name} (always on)` : each.name,
          locked: each.locked,
        }))}
        chosen={chosen()}
        disabled={!props.data.isOwner || save.busy()}
        onChange={(next) => void save.start(next, chosen())}
      />
      <FormError error={save.error()} />
    </Section>
  );
}

function RuleList(props: { rules: PrivacyRule[]; owner: boolean; onChanged: () => Promise<void> }) {
  const remove = useDataAction(props.onChanged, async (id: number) => {
    await deletePrivacyRule(id);
    await props.onChanged();
  });
  return (
    <>
      <Show
        when={props.rules.length > 0}
        fallback={<p class={styles.muted}>No rules of your own yet.</p>}
      >
        <ul class={styles.list} aria-label="Privacy rules">
          <For each={props.rules}>
            {(rule) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>{rule.name}</span>
                  <span class={styles.muted}>
                    <code>{rule.pattern}</code> in {rule.fields.join(", ")}: {rule.action}
                    {rule.projectName === null ? "" : `, only in ${rule.projectName}`}
                  </span>
                </span>
                <Show when={props.owner}>
                  <Button
                    variant="danger"
                    aria-label={`Delete rule ${rule.name}`}
                    aria-disabled={aria(remove.busy())}
                    onClick={() => void remove.start(rule.id)}
                  >
                    Delete
                  </Button>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={remove.error()} />
    </>
  );
}

function PreviewResult(props: { preview: Preview }) {
  return (
    <div aria-label="Preview result" role="group">
      <Show
        when={props.preview.outcome === "kept" || props.preview.outcome === "replaced"}
        fallback={
          <p>
            {props.preview.outcome === "drop-field"
              ? "The field would be dropped."
              : "The whole record would be dropped."}
          </p>
        }
      >
        <code class={styles.code} aria-label="Sanitized text">
          {props.preview.output}
        </code>
      </Show>
      <p class={styles.muted}>
        {props.preview.matches.length === 0
          ? "No rule matched."
          : `Matched ${props.preview.matches.map((each) => `${each.rule} (${each.count})`).join(", ")}.`}
      </p>
    </div>
  );
}

/** A new rule, with a preview that runs it and every saved rule on sample text as you type. */
function RuleEditor(props: { owner: Owner; data: Privacy; onMade: () => Promise<void> }) {
  const [name, setName] = createSignal("");
  const [pattern, setPattern] = createSignal("");
  const [action, setAction] = createSignal<Action>("redact");
  const [field, setField] = createSignal(
    untrack(() => props.data.fieldClasses[0] ?? "process.args"),
  );
  const [sample, setSample] = createSignal("");
  const [preview, setPreview] = createSignal<Preview | null>(null);
  const [previewError, setPreviewError] = createSignal<string | null>(null);

  const draft = (): Draft | null =>
    pattern() === ""
      ? null
      : {
          name: name().trim() === "" ? "draft rule" : name(),
          fields: [field()],
          pattern: pattern(),
          action: action(),
        };

  let asked = 0;
  createEffect(
    // The saved rules and built-ins come with the data, so a reload previews again.
    () => ({ text: sample(), field: field(), draft: draft(), rules: props.data }),
    (input) => {
      asked += 1;
      const mine = asked;
      if (input.text === "") {
        setPreview(null);
        setPreviewError(null);
        return;
      }
      const timer = setTimeout(() => {
        void (async () => {
          try {
            const found = await previewPrivacy(props.owner, {
              field: input.field,
              text: input.text,
              draft: input.draft,
            });
            if (mine === asked) {
              setPreview(found);
              setPreviewError(null);
            }
          } catch (error) {
            if (mine === asked) {
              setPreview(null);
              setPreviewError(errorMessage(error));
            }
          }
        })();
      }, PREVIEW_DELAY_MS);
      return () => clearTimeout(timer);
    },
  );

  const add = useDataAction(props.onMade, async () => {
    const made = draft();
    if (made === null || name().trim() === "") {
      throw new Error("Give the rule a name and a pattern.");
    }
    await createPrivacyRule(props.owner, made);
    setName("");
    setPattern("");
    await props.onMade();
  });

  return (
    <form
      class={styles.inline}
      onSubmit={(event) => {
        event.preventDefault();
        void add.start();
      }}
    >
      <Input label="Rule name" value={name()} onInput={setName} placeholder="customer IDs" />
      <Input label="Regex" value={pattern()} onInput={setPattern} placeholder="cust_[0-9]+" />
      <Select
        label="Field"
        value={field()}
        options={props.data.fieldClasses.map((value) => ({ value, label: value }))}
        onChange={setField}
      />
      <Select
        label="Action"
        value={action()}
        options={ACTIONS.map((value) => ({ value, label: ACTION_LABEL[value] }))}
        onChange={setAction}
      />
      <Input
        label="Sample text"
        value={sample()}
        onInput={setSample}
        placeholder="tenant cust_998877"
      />
      <div aria-live="polite" class={styles.grow}>
        <Show when={preview()}>{(found) => <PreviewResult preview={found()} />}</Show>
      </div>
      <FormError error={previewError()} />
      <Show when={props.data.isOwner}>
        <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
          Add rule
        </Button>
      </Show>
      <FormError error={add.error()} />
    </form>
  );
}

/** What agents redact before anything leaves a machine. */
export function PrivacyTab(props: { owner: Owner }) {
  const load = useLoad(() => fetchPrivacy(props.owner));
  return (
    <Loaded load={load} what="privacy rules">
      {(data) => (
        <>
          <Builtins owner={props.owner} data={data()} onChanged={load.reload} />
          <Section title="Your rules">
            <RuleList rules={data().rules} owner={data().isOwner} onChanged={load.reload} />
            <Show when={!data().isOwner}>
              <ReadOnly>Only owners can add rules, but you can try one on sample text.</ReadOnly>
            </Show>
            <RuleEditor owner={props.owner} data={data()} onMade={load.reload} />
          </Section>
        </>
      )}
    </Loaded>
  );
}
