import { createMemo, createSignal, For, Match, Show, Switch } from "solid-js";

import { sendJson, isRecord } from "../api";
import { Field, FormError, formValues, Message, Submit, useAction } from "../auth/forms";
import { Button } from "../ui/Button";
import { toast } from "../ui/Toast";
import { qrcodegen } from "../vendor/qrcodegen";

import formStyles from "../auth/forms.module.css";
import styles from "./account.module.css";

/** A QR code drawn as one SVG path, black on white whatever the theme, so phones can read it. */
function Qr(props: { text: string }) {
  const drawing = createMemo(() => {
    const qr = qrcodegen.QrCode.encodeText(props.text, qrcodegen.QrCode.Ecc.MEDIUM);
    const quiet = 4;
    let path = "";
    for (let y = 0; y < qr.size; y++) {
      for (let x = 0; x < qr.size; x++) {
        if (qr.getModule(x, y)) {
          path += `M${x + quiet} ${y + quiet}h1v1h-1z`;
        }
      }
    }
    return { side: qr.size + quiet * 2, path };
  });
  return (
    <svg
      class={styles.qr}
      viewBox={`0 0 ${drawing().side} ${drawing().side}`}
      role="img"
      aria-label="QR code for your authenticator app"
      shape-rendering="crispEdges"
    >
      <rect width={drawing().side} height={drawing().side} fill="#fff" />
      <path d={drawing().path} fill="#000" />
    </svg>
  );
}

const codesFrom = (body: unknown): string[] => {
  if (
    !isRecord(body) ||
    !Array.isArray(body.recovery_codes) ||
    !body.recovery_codes.every((code) => typeof code === "string")
  ) {
    throw new Error("services sent recovery codes of an unexpected shape");
  }
  return body.recovery_codes as string[];
};

/** Recovery codes, shown once. Leaving this view is the only way to stop showing them. */
function RecoveryCodes(props: { codes: string[]; onDone: () => void }) {
  // The clipboard is missing outside secure contexts and can refuse; then they copy by hand.
  const copy = () => {
    Promise.resolve()
      .then(() => navigator.clipboard.writeText(props.codes.join("\n")))
      .then(
        () => toast({ message: "Recovery codes copied", tone: "ok" }),
        () =>
          toast({
            message: "Could not copy the codes. Select and copy them instead.",
            tone: "err",
          }),
      );
  };
  return (
    <>
      <Message tone="info">
        Save these recovery codes somewhere safe. Each one signs you in once if you lose your
        authenticator app. They are not shown again.
      </Message>
      <ul class={styles.codes} aria-label="Recovery codes">
        <For each={props.codes}>{(code) => <li>{code}</li>}</For>
      </ul>
      <div class={styles.actions}>
        <Button onClick={copy}>Copy codes</Button>
        <Button variant="primary" onClick={() => props.onDone()}>
          I saved them
        </Button>
      </div>
    </>
  );
}

type Step =
  | { kind: "idle" }
  | { kind: "password" }
  | { kind: "scan"; secret: string; uri: string }
  | { kind: "codes"; codes: string[] };

/** Turns on two-factor authentication: password, then scan, then a code, then recovery codes. */
function TurnOn(props: { onChanged: () => Promise<void> }) {
  const [step, setStep] = createSignal<Step>({ kind: "idle" });
  const scanning = () => {
    const now = step();
    return now.kind === "scan" ? now : null;
  };
  const showing = () => {
    const now = step();
    return now.kind === "codes" ? now.codes : null;
  };

  const start = useAction(async (password: string) => {
    const body = await sendJson("POST", "/api/users/me/totp", { password });
    if (!isRecord(body) || typeof body.secret !== "string" || typeof body.uri !== "string") {
      throw new Error("services sent a TOTP setup of an unexpected shape");
    }
    setStep({ kind: "scan", secret: body.secret, uri: body.uri });
  });

  const confirm = useAction(async (code: string) => {
    const body = await sendJson("POST", "/api/users/me/totp/confirm", {
      code: code.replaceAll(/\s/gu, ""),
    });
    setStep({ kind: "codes", codes: codesFrom(body) });
  });

  const cancel = () => {
    start.setError(null);
    confirm.setError(null);
    setStep({ kind: "idle" });
  };

  return (
    <Switch>
      <Match when={step().kind === "idle"}>
        <p class={styles.muted}>
          Two-factor authentication is off. Turn it on to sign in with your password and a code from
          an authenticator app.
        </p>
        <div class={styles.actions}>
          <Button onClick={() => setStep({ kind: "password" })}>Turn on two-factor</Button>
        </div>
      </Match>
      <Match when={step().kind === "password"}>
        <form
          class={[formStyles.form, styles.narrow]}
          aria-label="Start two-factor setup"
          onSubmit={(event) => {
            const value = formValues(event);
            void start.start(value("password"));
          }}
        >
          <Field
            label="Password"
            name="password"
            type="password"
            autocomplete="current-password"
            autofocus
          />
          <FormError error={start.error()} />
          <div class={styles.actions}>
            <Submit busy={start.busy()}>Continue</Submit>
            <Button onClick={cancel}>Cancel</Button>
          </div>
        </form>
      </Match>
      <Match when={scanning()}>
        {(scan) => (
          <form
            class={[formStyles.form, styles.narrow]}
            aria-label="Confirm two-factor setup"
            onSubmit={(event) => {
              const value = formValues(event);
              void confirm.start(value("code"));
            }}
          >
            <p class={styles.muted}>
              Scan this with your authenticator app, or type the key into it by hand.
            </p>
            <Qr text={scan().uri} />
            <p>
              Key: <code class={styles.secret}>{scan().secret}</code>
            </p>
            <Field
              label="Code from the app"
              name="code"
              autocomplete="one-time-code"
              inputMode="numeric"
              pattern="\s*\d{3}\s*\d{3}\s*"
              maxLength={8}
            />
            <FormError error={confirm.error()} />
            <div class={styles.actions}>
              <Submit busy={confirm.busy()}>Turn on</Submit>
              <Button onClick={cancel}>Cancel</Button>
            </div>
          </form>
        )}
      </Match>
      <Match when={showing()}>
        {(shown) => (
          <>
            <Message tone="ok">Two-factor authentication is on.</Message>
            <RecoveryCodes
              codes={shown()}
              onDone={() => {
                setStep({ kind: "idle" });
                void props.onChanged();
              }}
            />
          </>
        )}
      </Match>
    </Switch>
  );
}

/** With two-factor on: make new recovery codes, or turn it off. Both take password and code. */
function WhenOn(props: { onChanged: () => Promise<void> }) {
  const [doing, setDoing] = createSignal<"idle" | "codes" | "off">("idle");
  const [codes, setCodes] = createSignal<string[] | null>(null);

  const act = useAction(async (password: string, code: string) => {
    const body = { password, code: code.replaceAll(/\s/gu, "") };
    if (doing() === "codes") {
      setCodes(codesFrom(await sendJson("POST", "/api/users/me/totp/recovery-codes", body)));
      setDoing("idle");
    } else {
      await sendJson("POST", "/api/users/me/totp/disable", body);
      setDoing("idle");
      await props.onChanged();
    }
  });

  return (
    <Show
      when={codes()}
      fallback={
        <Show
          when={doing() !== "idle"}
          fallback={
            <>
              <p class={styles.muted}>
                Two-factor authentication is on. Signing in takes your password and a code from your
                authenticator app.
              </p>
              <div class={styles.actions}>
                <Button onClick={() => setDoing("codes")}>Make new recovery codes</Button>
                <Button variant="danger" onClick={() => setDoing("off")}>
                  Turn off two-factor
                </Button>
              </div>
            </>
          }
        >
          <form
            class={[formStyles.form, styles.narrow]}
            aria-label={doing() === "codes" ? "Make new recovery codes" : "Turn off two-factor"}
            onSubmit={(event) => {
              const value = formValues(event);
              void act.start(value("password"), value("code"));
            }}
          >
            <p class={styles.muted}>
              {doing() === "codes"
                ? "New codes replace the old ones, which stop working."
                : "Signing in will take only your password."}
            </p>
            <Field
              label="Password"
              name="password"
              type="password"
              autocomplete="current-password"
              autofocus
            />
            <Field
              label="Authenticator or recovery code"
              name="code"
              autocomplete="one-time-code"
              maxLength={64}
            />
            <FormError error={act.error()} />
            <div class={styles.actions}>
              <Submit busy={act.busy()}>
                {doing() === "codes" ? "Make new codes" : "Turn off"}
              </Submit>
              <Button
                onClick={() => {
                  act.setError(null);
                  setDoing("idle");
                }}
              >
                Cancel
              </Button>
            </div>
          </form>
        </Show>
      }
    >
      {(fresh) => <RecoveryCodes codes={fresh()} onDone={() => setCodes(null)} />}
    </Show>
  );
}

export function TotpSection(props: { enabled: boolean; onChanged: () => Promise<void> }) {
  return (
    <Show when={props.enabled} fallback={<TurnOn onChanged={props.onChanged} />}>
      <WhenOn onChanged={props.onChanged} />
    </Show>
  );
}
