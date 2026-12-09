import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { errorMessage } from "../auth/errors";
import { FormError } from "../auth/forms";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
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
import {
  Checks,
  ConfirmDialog,
  Input,
  ReadOnly,
  SavedBadge,
  useDataAction,
  useSavedFlash,
} from "./parts";

import styles from "../ui/page.module.css";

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
  const [chosen, setChosen] = createSignal(() =>
    props.data.builtins.filter((each) => each.enabled).map((each) => each.name),
  );
  const saved = useSavedFlash();
  const save = useDataAction(props.onChanged, async (next: string[], before: string[]) => {
    saved.clear();
    setChosen(next);
    try {
      await setBuiltins(props.owner, next);
    } catch (error) {
      setChosen(before);
      throw error;
    }
    await props.onChanged();
    saved.flash(true);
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
      <SavedBadge show={saved.saved() !== null} />
      <FormError error={save.error()} />
    </Section>
  );
}

function RuleList(props: { rules: PrivacyRule[]; owner: boolean; onChanged: () => Promise<void> }) {
  const [deleting, setDeleting] = createSignal<PrivacyRule | null>(null);
  const remove = useDataAction(props.onChanged, async (id: number) => {
    await deletePrivacyRule(id);
    setDeleting(null);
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
                    onClick={() => setDeleting(rule)}
                  >
                    Delete
                  </Button>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <ConfirmDialog
        open={deleting() !== null}
        title="Delete privacy rule?"
        body={deleting() && `Agents will stop redacting matches for "${deleting()?.name ?? ""}".`}
        confirmLabel="Delete"
        busy={remove.busy()}
        error={remove.error()}
        onConfirm={() => {
          const target = deleting();
          if (target) {
            void remove.start(target.id);
          }
        }}
        onClose={() => setDeleting(null)}
      />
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

/** Custom rules list, rule creation form, and a standalone sample-text tester. */
function CustomRules(props: { owner: Owner; data: Privacy; onChanged: () => Promise<void> }) {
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

  const add = useDataAction(props.onChanged, async () => {
    const made = draft();
    if (made === null || name().trim() === "") {
      throw new Error("Give the rule a name and a pattern.");
    }
    await createPrivacyRule(props.owner, made);
    setName("");
    setPattern("");
    await props.onChanged();
  });

  return (
    <>
      <Section title="Your rules">
        <RuleList rules={props.data.rules} owner={props.data.isOwner} onChanged={props.onChanged} />
        <Show
          when={props.data.isOwner}
          fallback={
            <ReadOnly>
              Only owners can add rules, but you can test rules on sample text below.
            </ReadOnly>
          }
        >
          <form
            class={styles.formStack}
            onSubmit={(event) => {
              event.preventDefault();
              void add.start();
            }}
          >
            <div class={styles.formGrid}>
              <Input
                label="Rule name"
                value={name()}
                onInput={setName}
                placeholder="customer IDs"
              />
              <Input
                label="Regex"
                value={pattern()}
                onInput={setPattern}
                placeholder="cust_[0-9]+"
              />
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
            </div>
            <div class={styles.formActions}>
              <Button type="submit" variant="primary" aria-disabled={aria(add.busy())}>
                Add rule
              </Button>
            </div>
            <FormError error={add.error()} />
          </form>
        </Show>
      </Section>
      <Section title="Test rules">
        <p class={styles.muted}>
          Check how your built-in, saved, and draft rules sanitize sample text before it leaves a
          machine.
        </p>
        <div class={styles.formGrid}>
          <Input
            label="Sample text"
            value={sample()}
            onInput={setSample}
            placeholder="tenant cust_998877"
          />
          <Show when={!props.data.isOwner}>
            <Select
              label="Field"
              value={field()}
              options={props.data.fieldClasses.map((value) => ({ value, label: value }))}
              onChange={setField}
            />
          </Show>
        </div>
        <div aria-live="polite">
          <Show when={preview()}>{(found) => <PreviewResult preview={found()} />}</Show>
        </div>
        <FormError error={previewError()} />
      </Section>
    </>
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
          <CustomRules owner={props.owner} data={data()} onChanged={load.reload} />
        </>
      )}
    </Loaded>
  );
}
