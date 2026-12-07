import { useLocation, useNavigate } from "@solidjs/router";
import { createEffect, createSignal, For, Show } from "solid-js";

import { Loaded, Section, useLoad } from "../account/Frame";
import { FormError, Message, useAction } from "../auth/forms";
import { withNext } from "../auth/next";
import { AppPage } from "../pages/Placeholder";
import { useRuntime } from "../runtime";
import { useSession } from "../shell/account";
import { Button } from "../ui/Button";
import { aria, uniqueId } from "../ui/focus";
import { EmptyState, LoadingState } from "../ui/States";
import { toast } from "../ui/Toast";
import {
  createInviteCode,
  createInviteCodesBulk,
  fetchInviteCodes,
  formatUnixDay,
  type InviteCode,
  revokeInviteCode,
} from "./api";

import accountStyles from "../account/account.module.css";
import styles from "./admin.module.css";

function copyText(label: string, value: string): void {
  // The clipboard is missing outside secure contexts, which a throw inside then() catches.
  Promise.resolve()
    .then(() => navigator.clipboard.writeText(value))
    .then(
      () => toast({ message: `${label} copied`, tone: "ok" }),
      () => toast({ message: "Could not copy. Select and copy it by hand.", tone: "err" }),
    );
}

function signupLink(code: string): string {
  return `${window.location.origin}/app/signup#code=${encodeURIComponent(code)}`;
}

function statusOf(item: InviteCode): { label: string; tone: "available" | "used" | "revoked" } {
  if (item.usedAt !== null) {
    return { label: "Used", tone: "used" };
  }
  if (item.revokedAt !== null) {
    return { label: "Revoked", tone: "revoked" };
  }
  return { label: "Available", tone: "available" };
}

function InviteCodesBody() {
  const runtime = useRuntime();
  const inviteOnly = () => runtime.mode === "cloud" && runtime.features.inviteOnly;
  const noteId = uniqueId("invite-note");
  const countId = uniqueId("invite-count");
  const [note, setNote] = createSignal("");
  const [countText, setCountText] = createSignal("1");
  const [created, setCreated] = createSignal<InviteCode[]>([]);
  const codes = useLoad(fetchInviteCodes);

  const parsedCount = () => {
    const trimmed = countText().trim();
    if (!trimmed) {
      return 0;
    }
    const num = Number(trimmed);
    return Number.isInteger(num) ? num : 0;
  };

  const generate = useAction(async () => {
    const count = parsedCount();
    if (!Number.isInteger(count) || count < 1 || count > 100) {
      throw new Error("Count must be a whole number between 1 and 100.");
    }
    const items =
      count === 1 ? [await createInviteCode(note())] : await createInviteCodesBulk(count, note());
    setNote("");
    setCountText("1");
    setCreated(items);
    await codes.reload();
  });

  const revoke = useAction(async (id: number) => {
    await revokeInviteCode(id);
    setCreated((prev) => prev.filter((item) => item.id !== id));
    await codes.reload();
  });

  const submitLabel = () => {
    const count = parsedCount();
    return count > 1 && count <= 100 ? `Create ${count} invite codes` : "Create invite code";
  };

  return (
    <>
      <Message tone="info">
        <Show
          when={inviteOnly()}
          fallback={
            <>
              Invite-only signup is currently <strong>off</strong>. Start services with{" "}
              <code>--require-invite-code</code> (or <code>REQUIRE_INVITE_CODE=true</code>) to
              require invite codes for new accounts.
            </>
          }
        >
          Invite-only signup is <strong>on</strong>. New accounts must enter a single-use invite
          code.
        </Show>
      </Message>

      <Section title="Create invite codes">
        <p class={accountStyles.muted}>
          Generate one or more single-use invite codes to share with people. Once they sign up, they
          can log in normally without it.
        </p>
        <form
          class={styles.form}
          aria-label="Create invite codes"
          onSubmit={(event) => {
            event.preventDefault();
            void generate.start();
          }}
        >
          <div class={styles.countField}>
            <label for={countId}>Count</label>
            <input
              id={countId}
              name="count"
              type="number"
              inputmode="numeric"
              min={1}
              max={100}
              step={1}
              required
              value={countText()}
              onInput={(event) => setCountText(event.currentTarget.value)}
            />
          </div>
          <div class={styles.noteField}>
            <label for={noteId}>Note (optional)</label>
            <input
              id={noteId}
              name="note"
              type="text"
              maxlength={200}
              placeholder="e.g. Alice or Beta cohort"
              value={note()}
              onInput={(event) => setNote(event.currentTarget.value)}
            />
          </div>
          <Button type="submit" variant="primary" aria-disabled={aria(generate.busy())}>
            {submitLabel()}
          </Button>
        </form>
        <FormError error={generate.error()} />
        <Show when={created().length > 0}>
          {(() => {
            const first = () => created()[0];
            const multiple = () => created().length > 1;
            return (
              <div class={styles.created} role="status">
                <div class={styles.createdBody}>
                  <span class={accountStyles.muted}>
                    <Show
                      when={multiple()}
                      fallback={<>New invite code{first()?.note ? ` (${first()?.note})` : ""}:</>}
                    >
                      Created {created().length} invite codes
                      {first()?.note ? ` (${first()?.note})` : ""}:
                    </Show>
                  </span>
                  <Show
                    when={multiple()}
                    fallback={<code class={styles.codeLarge}>{first()?.code}</code>}
                  >
                    <ul class={styles.createdList} aria-label="Newly created invite codes">
                      <For each={created()}>{(item) => <li>{item.code}</li>}</For>
                    </ul>
                  </Show>
                </div>
                <div class={accountStyles.actions}>
                  <Button
                    onClick={() =>
                      copyText(
                        multiple() ? `${created().length} invite codes` : "Invite code",
                        created()
                          .map((item) => item.code)
                          .join("\n"),
                      )
                    }
                  >
                    {multiple() ? "Copy all codes" : "Copy code"}
                  </Button>
                  <Button
                    onClick={() =>
                      copyText(
                        multiple() ? `${created().length} signup links` : "Signup link",
                        created()
                          .map((item) => signupLink(item.code))
                          .join("\n"),
                      )
                    }
                  >
                    {multiple() ? "Copy all signup links" : "Copy signup link"}
                  </Button>
                </div>
              </div>
            );
          })()}
        </Show>
      </Section>

      <Section title="Invite codes">
        <Loaded load={codes} what="invite codes">
          {(found) => (
            <>
              <Show
                when={found().length > 0}
                fallback={
                  <EmptyState title="No invite codes yet">
                    Create one above to invite someone to Microscope.
                  </EmptyState>
                }
              >
                <ul class={accountStyles.list} aria-label="Invite codes">
                  <For each={found()}>
                    {(item) => {
                      const status = statusOf(item);
                      const available = item.usedAt === null && item.revokedAt === null;
                      return (
                        <li class={accountStyles.row}>
                          <span class={accountStyles.grow}>
                            <span class={styles.codeLine}>
                              <code class={styles.codeText}>{item.code}</code>
                              <span class={[styles.badge, styles[status.tone]].join(" ")}>
                                {status.label}
                              </span>
                              <Show when={item.note}>
                                <span>{item.note}</span>
                              </Show>
                            </span>
                            <span class={accountStyles.muted}>
                              Created {formatUnixDay(item.createdAt)}
                              {item.createdBy ? ` by ${item.createdBy}` : ""}
                              {item.usedAt === null
                                ? ""
                                : ` · Used by ${item.usedBy ?? "deleted user"}${
                                    item.usedByEmail ? ` (${item.usedByEmail})` : ""
                                  } on ${formatUnixDay(item.usedAt)}`}
                              {item.revokedAt === null
                                ? ""
                                : ` · Revoked on ${formatUnixDay(item.revokedAt)}`}
                            </span>
                          </span>
                          <Show when={available}>
                            <div class={accountStyles.actions}>
                              <Button
                                aria-label={`Copy code ${item.code}`}
                                onClick={() => copyText("Invite code", item.code)}
                              >
                                Copy
                              </Button>
                              <Button
                                aria-label={`Copy signup link for ${item.code}`}
                                onClick={() => copyText("Signup link", signupLink(item.code))}
                              >
                                Copy link
                              </Button>
                              <Button
                                variant="danger"
                                aria-label={`Revoke ${item.code}`}
                                aria-disabled={aria(revoke.busy())}
                                onClick={() => void revoke.start(item.id)}
                              >
                                Revoke
                              </Button>
                            </div>
                          </Show>
                        </li>
                      );
                    }}
                  </For>
                </ul>
              </Show>
              <FormError error={revoke.error()} />
            </>
          )}
        </Loaded>
      </Section>
    </>
  );
}

/** /app/admin: super admin page for creating and managing signup invite codes. */
export function AdminPage() {
  const session = useSession();
  const location = useLocation();
  const navigate = useNavigate();

  createEffect(
    () => ({ account: session.account(), here: `${location.pathname}${location.search}` }),
    ({ account, here }) => {
      if (account === null) {
        navigate(withNext("/app/login", here), { replace: true });
      }
    },
  );

  return (
    <AppPage title="Super Admin">
      <Show when={session.account()} fallback={<LoadingState label="Loading…" />}>
        {(account) => (
          <Show
            when={account().superAdmin}
            fallback={
              <Message tone="err">Super admin access is required to view this page.</Message>
            }
          >
            <InviteCodesBody />
          </Show>
        )}
      </Show>
    </AppPage>
  );
}
