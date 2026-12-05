import { createSignal, For, Show } from "solid-js";

import { day } from "../account/api";
import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import { Section, Select } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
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
import { Input, useDataAction } from "./parts";

import styles from "../orgs/orgs.module.css";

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
    <Section title="Symbols">
      <p class={styles.muted}>
        Builds seen in the last day. {props.data.missingSummary.missingBuildCount} without symbols
        account for {shareLabel(props.data.missingSummary.missingTimePercent)} of recorded time.
      </p>
      <Show
        when={props.data.builds.length > 0}
        fallback={<EmptyState title="No builds seen yet" />}
      >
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
    // The clipboard is missing outside secure contexts, which a throw inside then() catches.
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
        MICROSCOPE_SYMBOL_TOKEN=… microscope symbols upload --server {props.server} -- ./your-binary
      </code>
    </div>
  );
}

function Tokens(props: { owner: Owner; data: Symbols; onChanged: () => Promise<void> }) {
  const writable = () => props.data.projects.filter((each) => each.canWrite);
  const [picked, setPicked] = createSignal("");
  // The first project until one is picked, and again if a reload takes the picked one away.
  const project = () => {
    const ids = writable().map((each) => String(each.id));
    return ids.includes(picked()) ? picked() : (ids[0] ?? "");
  };
  const [name, setName] = createSignal("");
  const [minted, setMinted] = createSignal<Minted | null>(null);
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
          class={styles.inline}
          onSubmit={(event) => {
            event.preventDefault();
            void mint.start();
          }}
        >
          <Input label="Token name" value={name()} onInput={setName} placeholder="GitHub Actions" />
          <Select
            label="Project"
            value={project()}
            options={writable().map((each) => ({ value: String(each.id), label: each.name }))}
            onChange={setPicked}
          />
          <Button type="submit" variant="primary" aria-disabled={aria(mint.busy())}>
            Make token
          </Button>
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
                  aria-disabled={aria(revoke.busy())}
                  onClick={() => void revoke.start(token)}
                >
                  Revoke
                </Button>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <FormError error={revoke.error()} />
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
          <Tokens owner={props.owner} data={data()} onChanged={load.reload} />
          <Inventory data={data()} />
        </>
      )}
    </Loaded>
  );
}
