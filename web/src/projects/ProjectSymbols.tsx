import { createEffect, createSignal, For, Show, untrack } from "solid-js";

import { day } from "../account/api";
import { Loaded, useLoad } from "../account/Frame";
import { FormError } from "../auth/forms";
import {
  fetchSymbols,
  type Minted,
  mintSymbolToken,
  revokeSymbolToken,
  type SymbolToken,
} from "../data/api";
import { ConfirmDialog, Input, useDataAction } from "../data/parts";
import { Section } from "../orgs/Frame";
import { Button } from "../ui/Button";
import { aria } from "../ui/focus";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import { useProject } from "./ProjectDetail";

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

function copyText(text: string, ok: string) {
  Promise.resolve()
    .then(() => navigator.clipboard.writeText(text))
    .then(
      () => toast({ message: ok, tone: "ok" }),
      () => toast({ message: "Could not copy to clipboard.", tone: "err" }),
    );
}

/** /app/projects/:id/symbols — build coverage and CI upload tokens for this project. */
export function ProjectSymbols() {
  const ctx = useProject();
  const [name, setName] = createSignal("");
  const [minted, setMinted] = createSignal<Minted | null>(null);
  const [revoking, setRevoking] = createSignal<SymbolToken | null>(null);

  const load = useLoad(async () => {
    const project = untrack(ctx.project);
    const all = await fetchSymbols(untrack(ctx.owner));
    const projectEntry = all.projects.find((each) => each.id === project.id);
    const perm = project.permission;
    return {
      serverUrl: all.serverUrl,
      canWrite: projectEntry?.canWrite ?? (perm === "admin" || perm === "write"),
      builds: all.builds
        .filter((each) => each.projectName === project.name)
        .toSorted(
          (a, b) =>
            b.sharePercent - a.sharePercent ||
            Number(b.status === "missing") - Number(a.status === "missing") ||
            a.serviceName.localeCompare(b.serviceName),
        ),
      tokens: all.tokens.filter((each) => each.projectName === project.name),
    };
  });

  createEffect(
    () => ctx.project().id,
    (_, prev) => {
      if (prev !== undefined) {
        setMinted(null);
        void load.reload();
      }
    },
  );

  const mint = useDataAction(load.reload, async () => {
    setMinted(await mintSymbolToken(ctx.owner(), ctx.project().id, name()));
    setName("");
    await load.reload();
  });

  const revoke = useDataAction(load.reload, async (token: SymbolToken) => {
    await revokeSymbolToken(token.id);
    if (minted()?.id === token.id) {
      setMinted(null);
    }
    setRevoking(null);
    await load.reload();
  });

  return (
    <Loaded load={load} what="symbols">
      {(data) => {
        const missing = () => data().builds.filter((each) => each.status === "missing").length;
        return (
          <>
            <Section title="Build coverage">
              <Show
                when={data().builds.length > 0}
                fallback={
                  <EmptyState title="No builds seen yet">
                    Builds appear here once agents record stack traces for this project.
                  </EmptyState>
                }
              >
                <p class={styles.muted}>
                  {missing() === 0
                    ? "All builds seen in the last day have symbols."
                    : `${missing()} ${missing() === 1 ? "build is" : "builds are"} missing symbols.`}
                </p>
                <ul class={styles.list} aria-label="Builds">
                  <For each={data().builds}>
                    {(build) => (
                      <li class={styles.row}>
                        <span class={styles.grow}>
                          <span>
                            {build.serviceName} <code>{build.buildId.slice(0, 12)}</code>
                          </span>
                          <span class={styles.muted}>
                            {STATUS_LABEL[build.status] ?? build.status},{" "}
                            {shareLabel(build.sharePercent)} of time
                          </span>
                          <Show when={build.status === "missing"}>
                            <div class={styles.actions}>
                              <code class={styles.code}>{build.uploadCommand}</code>
                              <Button
                                onClick={() =>
                                  copyText(build.uploadCommand, "Copied upload command.")
                                }
                              >
                                Copy
                              </Button>
                            </div>
                          </Show>
                        </span>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </Section>

            <Section title="CI upload tokens">
              <p class={styles.muted}>
                Create a token for CI to upload debug symbols for{" "}
                <strong>{ctx.project().name}</strong>.
              </p>
              <Show
                when={data().canWrite}
                fallback={<p class={styles.muted}>You cannot write to this project.</p>}
              >
                <form
                  class={styles.inline}
                  onSubmit={(event) => {
                    event.preventDefault();
                    void mint.start();
                  }}
                >
                  <Input
                    label="Token name"
                    value={name()}
                    onInput={setName}
                    placeholder="GitHub Actions"
                  />
                  <Button type="submit" variant="primary" aria-disabled={aria(mint.busy())}>
                    Make token
                  </Button>
                  <FormError error={mint.error()} />
                </form>
              </Show>

              <Show when={minted()}>
                {(token) => (
                  <div class={styles.section} role="group" aria-label="New upload token">
                    <p>
                      Copy the token for <strong>{token().name}</strong> now. It is not shown again.
                    </p>
                    <code class={styles.code} aria-label="Upload token">
                      {token().token}
                    </code>
                    <div class={styles.actions}>
                      <Button onClick={() => copyText(token().token, "Copied the token.")}>
                        Copy token
                      </Button>
                      <Button onClick={() => setMinted(null)}>Done</Button>
                    </div>
                    <p class={styles.muted}>In CI, upload a build's symbols with:</p>
                    <code class={styles.code}>
                      MICROSCOPE_SYMBOL_TOKEN=… microscope symbols upload --server{" "}
                      {data().serverUrl} -- ./your-binary
                    </code>
                  </div>
                )}
              </Show>

              <Show
                when={data().tokens.length > 0}
                fallback={<p class={styles.muted}>No upload tokens for this project.</p>}
              >
                <ul class={styles.list} aria-label="Upload tokens">
                  <For each={data().tokens}>
                    {(token) => (
                      <li class={styles.row}>
                        <span class={styles.grow}>
                          <span>
                            {token.name} <code class={styles.muted}>{token.tokenPrefix}…</code>
                          </span>
                          <span class={styles.muted}>
                            Made {day(token.createdAt)},{" "}
                            {token.lastUsedAt === null
                              ? "never used"
                              : `last used ${day(token.lastUsedAt)}`}
                          </span>
                        </span>
                        <Show when={data().canWrite}>
                          <Button
                            variant="danger"
                            aria-label={`Revoke ${token.name}`}
                            onClick={() => setRevoking(token)}
                          >
                            Revoke
                          </Button>
                        </Show>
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
          </>
        );
      }}
    </Loaded>
  );
}
