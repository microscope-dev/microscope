import { useNavigate } from "@solidjs/router";
import { createSignal, Show } from "solid-js";

import { Field, FormError, formValues, useAction } from "../auth/forms";
import type { Owner } from "../home/api";
import { ALL } from "../home/sections";
import { createProject } from "../orgs/api";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { Select } from "../ui/Select";

import styles from "../ui/page.module.css";

export function NewProject(props: { owners: Owner[]; selected: number }) {
  const navigate = useNavigate();
  const [open, setOpen] = createSignal(false);
  const [owner, setOwner] = createSignal("0");
  const create = useAction(async (name: string) => {
    const made = await createProject(name, Number(owner()) || null);
    setOpen(false);
    navigate(`/app/projects/${made.id}`);
  });
  const initial = () => (props.selected === ALL ? 0 : props.selected);
  return (
    <Show when={props.owners.some((each) => (each.org ?? 0) === initial())}>
      <Button
        variant="primary"
        onClick={() => {
          create.setError(null);
          setOwner(String(initial()));
          setOpen(true);
        }}
      >
        + New project
      </Button>
      <Dialog open={open()} onClose={() => setOpen(false)} title="New project">
        <form
          class={styles.formStack}
          onSubmit={(event) => {
            const value = formValues(event);
            void create.start(value("name"));
          }}
        >
          <Field label="Project name" name="name" maxLength={64} placeholder="payments" />
          <Show when={props.owners.length > 1}>
            <Select
              label="Owner"
              value={owner()}
              options={props.owners.map((each) => ({
                value: String(each.org ?? 0),
                label: each.name,
              }))}
              onChange={setOwner}
            />
          </Show>
          <FormError error={create.error()} />
          <div class={styles.actions}>
            <Button type="submit" variant="primary" aria-disabled={aria(create.busy())}>
              Create project
            </Button>
            <Button onClick={() => setOpen(false)}>Cancel</Button>
          </div>
        </form>
      </Dialog>
    </Show>
  );
}
