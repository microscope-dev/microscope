import { createSignal, For, Show } from "solid-js";

import { day } from "../account/api";
import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { Section } from "../ui/Section";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import {
  fetchSymbols,
  type Minted,
  mintSymbolToken,
  type Owner,
  revokeSymbolToken,
  type Symbols,
  type SymbolToken,
} from "./api";
import { ConfirmDialog, Input, useDataAction } from "./parts";

import styles from "../ui/page.module.css";

const STATUS_LABEL: Record<string, string> = {
  missing: "Missing",
  uploaded_ci: "Uploaded from CI",
  uploaded_agent: "Uploaded by an agent",
  public_cache: "Public symbols",
  symbolized_on_host: "Symbolized on the host",
};

function shareLabel(percent: number): string {
  if (percent > 0 && percent < 0.5) {
    return "<1%";
  }
  return `${Math.round(percent)}%`;
}

function copyCommand(command: string) {
  Promise.resolve()
    .then(() => navigator.clipboard.writeText(command))
    .then(
      () => toast({ message: "Copied upload command.", tone: "ok" }),
      () => toast({ message: "Could not copy command.", tone: "err" }),
    );
}

function Inventory(props: { data: Symbols }) {
  const sortedBuilds = () =>
    [...props.data.builds].toSorted(
      (a, b) =>
        b.sharePercent - a.sharePercent ||
        Number(b.status === "missing") - Number(a.status === "missing") ||
        a.serviceName.localeCompare(b.serviceName),
    );
  return (
    <Section title="Build coverage">
      <Show
        when={props.data.builds.length > 0}
        fallback={
          <EmptyState title="No builds seen yet">
            Builds appear here once agents start recording stack traces.
          </EmptyState>
        }
      >
        <p class={styles.muted}>
          Builds seen in the last day.{" "}
          {props.data.missingSummary.missingBuildCount === 0
            ? "All seen builds have symbols."
            : `${props.data.missingSummary.missingBuildCount} without symbols account for ${shareLabel(props.data.missingSummary.missingTimePercent)} of recorded time.`}
        </p>
        <ul class={styles.list} aria-label="Builds">
          <For each={sortedBuilds()}>
            {(build) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {build.serviceName} <code>{build.buildId.slice(0, 12)}</code>
                  </span>
                  <span class={styles.muted}>
                    {build.projectName}, {STATUS_LABEL[build.status] ?? build.status},{" "}
                    {shareLabel(build.sharePercent)} of time
                  </span>
                  <Show when={build.status === "missing"}>
                    <div class={styles.actions}>
                      <code class={styles.code}>{build.uploadCommand}</code>
                      <Button onClick={() => copyCommand(build.uploadCommand)}>Copy</Button>
                    </div>
                  </Show>
                </span>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </Section>
  );
}

function NewToken(props: { token: Minted; server: string; onDone: () => void }) {
  const copy = () => {
    Promise.resolve()
      .then(() => navigator.clipboard.writeText(props.token.token))
      .then(
        () => toast({ message: "Copied the token.", tone: "ok" }),
        () => toast({ message: "Could not copy the token.", tone: "err" }),
      );
  };
  return (
    <div class={styles.section} role="group" aria-label="New upload token">
      <p>
        Copy the token for <strong>{props.token.name}</strong> now. It is not shown again.
      </p>
      <code class={styles.code} aria-label="Upload token">
        {props.token.token}
      </code>
      <div class={styles.actions}>
        <Button onClick={copy}>Copy token</Button>
        <Button onClick={() => props.onDone()}>Done</Button>
      </div>
      <p class={styles.muted}>In CI, upload a build's symbols with:</p>
      <code class={styles.code}>
        MICROSCOPE_SYMBOL_TOKEN=… MICROSCOPE_SERVER={props.server} microscope upload --
        ./your-binary
      </code>
    </div>
  );
}

function Tokens(props: { owner: Owner; data: Symbols; onChanged: () => Promise<void> }) {
  const writable = () => props.data.projects.filter((each) => each.canWrite);
  const [picked, setPicked] = createSignal("");
  const project = () => {
    const ids = writable().map((each) => String(each.id));
    return ids.includes(picked()) ? picked() : (ids[0] ?? "");
  };
  const [name, setName] = createSignal("");
  const [minted, setMinted] = createSignal<Minted | null>(null);
  const [revoking, setRevoking] = createSignal<SymbolToken | null>(null);
  const mint = useDataAction(props.onChanged, async () => {
    if (project() === "") {
      throw new Error("Choose a project.");
    }
    setMinted(await mintSymbolToken(props.owner, Number(project()), name()));
    setName("");
    await props.onChanged();
  });
  const revoke = useDataAction(props.onChanged, async (token: SymbolToken) => {
    await revokeSymbolToken(token.id);
    if (minted()?.id === token.id) {
      setMinted(null);
    }
    setRevoking(null);
    await props.onChanged();
  });

  return (
    <Section title="CI upload tokens">
      <p class={styles.muted}>
        A token lets CI upload symbols for one project. Anyone who can write to the project can make
        or revoke one.
      </p>
      <Show
        when={writable().length > 0}
        fallback={<p class={styles.muted}>You cannot write to any project here.</p>}
      >
        <form
          class={styles.formStack}
          onSubmit={(event) => {
            event.preventDefault();
            void mint.start();
          }}
        >
          <div class={styles.formGrid}>
            <Input
              label="Token name"
              value={name()}
              onInput={setName}
              placeholder="GitHub Actions"
            />
            <Select
              label="Project"
              value={project()}
              options={writable().map((each) => ({ value: String(each.id), label: each.name }))}
              onChange={setPicked}
            />
          </div>
          <div class={styles.formActions}>
            <Button type="submit" variant="primary" aria-disabled={aria(mint.busy())}>
              Make token
            </Button>
          </div>
          <FormError error={mint.error()} />
        </form>
      </Show>
      <Show when={minted()}>
        {(token) => (
          <NewToken token={token()} server={props.data.serverUrl} onDone={() => setMinted(null)} />
        )}
      </Show>
      <Show
        when={props.data.tokens.length > 0}
        fallback={<p class={styles.muted}>No upload tokens.</p>}
      >
        <ul class={styles.list} aria-label="Upload tokens">
          <For each={props.data.tokens}>
            {(token) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    {token.name} <code class={styles.muted}>{token.tokenPrefix}…</code>
                  </span>
                  <span class={styles.muted}>
                    {token.projectName}, made {day(token.createdAt)},{" "}
                    {token.lastUsedAt === null
                      ? "never used"
                      : `last used ${day(token.lastUsedAt)}`}
                  </span>
                </span>
                <Button
                  variant="danger"
                  aria-label={`Revoke ${token.name}`}
                  onClick={() => setRevoking(token)}
                >
                  Revoke
                </Button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <ConfirmDialog
        open={revoking() !== null}
        title="Revoke upload token?"
        body={
          revoking() &&
          `CI jobs using "${revoking()?.name ?? ""}" will no longer be able to upload symbols.`
        }
        confirmLabel="Revoke"
        busy={revoke.busy()}
        error={revoke.error()}
        onConfirm={() => {
          const target = revoking();
          if (target) {
            void revoke.start(target);
          }
        }}
        onClose={() => setRevoking(null)}
      />
    </Section>
  );
}

/** Which builds have symbols, and the tokens CI uses to upload them. */
export function SymbolsTab(props: { owner: Owner }) {
  const load = useLoad(() => fetchSymbols(props.owner));
  return (
    <Loaded load={load} what="symbols">
      {(data) => (
        <>
          <Inventory data={data()} />
          <Tokens owner={props.owner} data={data()} onChanged={load.reload} />
        </>
      )}
    </Loaded>
  );
}
