import { createSignal, Show, untrack } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { Field, FormError, formValues, Message } from "../auth/forms";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { aria, uniqueId } from "../ui/focus";
import { EmptyState } from "../ui/States";
import { toast } from "../ui/Toast";
import { configureSaml, fetchSaml, type SamlSettings, turnOffSaml, turnOnSaml } from "./api";
import { OrgFrame, Section, useOrg, useOrgAction } from "./Frame";
import { readMetadata } from "./metadata";

import styles from "./orgs.module.css";

function copy(label: string, value: string) {
  // The clipboard is missing outside secure contexts, which a throw inside then() catches.
  Promise.resolve()
    .then(() => navigator.clipboard.writeText(value))
    .then(
      () => toast({ message: `Copied the ${label}.`, tone: "ok" }),
      () => toast({ message: `Could not copy the ${label}.`, tone: "err" }),
    );
}

/** A value to give the identity provider, with a button that copies it. */
function Copyable(props: { label: string; value: string }) {
  return (
    <li class={styles.row}>
      <span class={styles.grow}>
        <span class={styles.muted}>{props.label}</span>
        <code class={styles.code} aria-label={props.label}>
          {props.value}
        </code>
      </span>
      <Button aria-label={`Copy ${props.label}`} onClick={() => copy(props.label, props.value)}>
        Copy
      </Button>
    </li>
  );
}

function ForProvider(props: { settings: SamlSettings }) {
  return (
    <Section title="For your identity provider">
      <p class={styles.muted}>
        Set up a SAML app in your identity provider with these values. It should send the person's
        email address as the NameID.
      </p>
      <ul class={styles.list} aria-label="Service provider details">
        <Copyable label="ACS URL" value={props.settings.sp.acs_url} />
        <Copyable label="Entity ID" value={props.settings.sp.entity_id} />
        <Copyable label="Metadata URL" value={props.settings.sp.metadata_url} />
        <Copyable label="NameID format" value={props.settings.sp.name_id_format} />
      </ul>
    </Section>
  );
}

function Textarea(props: { label: string; name: string; value?: string; hint?: string }) {
  const id = uniqueId("textarea");
  return (
    <span class={styles.field}>
      <label for={id}>{props.label}</label>
      <textarea
        id={id}
        name={props.name}
        class={styles.textarea}
        spellcheck={false}
        aria-describedby={props.hint ? `${id}-hint` : undefined}
      >
        {props.value ?? ""}
      </textarea>
      <Show when={props.hint}>
        {(hint) => (
          <span id={`${id}-hint`} class={styles.muted}>
            {hint()}
          </span>
        )}
      </Show>
    </span>
  );
}

/** Reads the provider's details from pasted metadata, or from three fields typed by hand. */
function ProviderForm(props: { settings: SamlSettings; onSaved: (next: SamlSettings) => void }) {
  const view = useOrg();
  const [manual, setManual] = createSignal(false);
  const save = useOrgAction(
    async (idp: { entityId: string; ssoUrl: string; certificates: string[] }) => {
      props.onSaved(await configureSaml(view.org().id, idp));
      toast({ message: "Single sign-on is set up.", tone: "ok" });
    },
  );
  const current = () => props.settings.idp;

  return (
    <Section title="Your identity provider">
      <Show
        when={manual()}
        fallback={
          <form
            class={styles.inline}
            onSubmit={(event) => {
              const value = formValues(event);
              const found = readMetadata(value("metadata"));
              if (typeof found === "string") {
                save.setError(found);
              } else {
                void save.start(found);
              }
            }}
          >
            <Textarea
              label="Metadata XML"
              name="metadata"
              hint="Download it from your identity provider's SAML app and paste it here."
            />
            <Button type="submit" variant="primary" aria-disabled={aria(save.busy())}>
              Save
            </Button>
          </form>
        }
      >
        <form
          class={styles.inline}
          onSubmit={(event) => {
            const value = formValues(event);
            void save.start({
              entityId: value("entityId"),
              ssoUrl: value("ssoUrl"),
              // Blank boxes are left out; services wants one or two.
              certificates: [value("certificate"), value("certificate2")].filter(
                (each) => each.trim() !== "",
              ),
            });
          }}
        >
          <Field label="Provider entity ID" name="entityId" value={current()?.entity_id ?? ""} />
          <Field label="Sign-in URL" name="ssoUrl" value={current()?.sso_url ?? ""} />
          <Textarea
            label="Signing certificate"
            name="certificate"
            value={current()?.certificates[0] ?? ""}
            hint="PEM, starting with -----BEGIN CERTIFICATE-----."
          />
          <Textarea
            label="Second signing certificate"
            name="certificate2"
            value={current()?.certificates[1] ?? ""}
            hint="Only while your identity provider rotates its key."
          />
          <Button type="submit" variant="primary" aria-disabled={aria(save.busy())}>
            Save
          </Button>
        </form>
      </Show>
      <FormError error={save.error()} />
      <div class={styles.actions}>
        <Button
          variant="ghost"
          onClick={() => {
            save.setError(null);
            setManual(!manual());
          }}
        >
          {manual() ? "Paste metadata instead" : "Enter the details by hand"}
        </Button>
      </div>
    </Section>
  );
}

function Connected(props: { settings: SamlSettings }) {
  return (
    <Section title="Status">
      <Show
        when={props.settings.idp}
        fallback={
          <Message tone="info">
            Not set up yet. Give your identity provider the values below, then save its details.
          </Message>
        }
      >
        {(idp) => (
          <>
            <Message tone="ok">
              On, with <code>{idp().entity_id}</code>.
            </Message>
            <p class={styles.muted}>
              Share this link with your team. Signing in through it makes them members of this
              organization.
            </p>
            <ul class={styles.list} aria-label="Link to share">
              <Copyable label="Sign-in link" value={props.settings.sign_in_url} />
            </ul>
          </>
        )}
      </Show>
    </Section>
  );
}

function TurnOff(props: { onOff: () => void }) {
  const view = useOrg();
  const [asking, setAsking] = createSignal(false);
  const off = useOrgAction(async () => {
    await turnOffSaml(view.org().id);
    setAsking(false);
    props.onOff();
  });
  return (
    <Section title="Turn off single sign-on">
      <p class={styles.muted}>
        The sign-in link stops working. People who joined through it keep their accounts but must
        sign in another way.
      </p>
      <div class={styles.actions}>
        <Button variant="danger" onClick={() => setAsking(true)}>
          Turn off single sign-on
        </Button>
      </div>
      <Dialog open={asking()} onClose={() => setAsking(false)} title="Turn off single sign-on?">
        <p class={styles.muted}>Turning it on again makes a new link.</p>
        <FormError error={off.error()} />
        <div class={styles.actions}>
          <Button
            variant="danger"
            aria-disabled={aria(off.busy())}
            onClick={() => void off.start()}
          >
            Turn it off
          </Button>
          <Button onClick={() => setAsking(false)}>Keep it on</Button>
        </div>
      </Dialog>
    </Section>
  );
}

function SsoSettings(props: { initial: SamlSettings | null }) {
  const view = useOrg();
  // The page owns the settings from here on; every change answers with the new ones.
  const [settings, setSettings] = createSignal(untrack(() => props.initial));
  const on = useOrgAction(async () => {
    setSettings(await turnOnSaml(view.org().id));
  });
  return (
    <Show
      when={settings()}
      fallback={
        <Section title="SAML single sign-on">
          <p class={styles.muted}>
            Let your team sign in with your company's identity provider, such as Okta or Entra ID.
          </p>
          <div class={styles.actions}>
            <Button
              variant="primary"
              aria-disabled={aria(on.busy())}
              onClick={() => void on.start()}
            >
              Set up SAML
            </Button>
          </div>
          <FormError error={on.error()} />
        </Section>
      }
    >
      {(found) => (
        <>
          <Connected settings={found()} />
          <ForProvider settings={found()} />
          <ProviderForm settings={found()} onSaved={setSettings} />
          <TurnOff onOff={() => setSettings(null)} />
        </>
      )}
    </Show>
  );
}

function SsoBody() {
  const view = useOrg();
  return (
    <Show
      when={view.owner()}
      fallback={<EmptyState title="Only owners can set up single sign-on" />}
    >
      <SsoLoaded />
    </Show>
  );
}

function SsoLoaded() {
  const view = useOrg();
  const load = useLoad(() => fetchSaml(view.org().id));
  return (
    <Loaded load={load} what="single sign-on settings">
      {(found) => <SsoSettings initial={found()} />}
    </Loaded>
  );
}

/** /app/orgs/:id/sso: the org's SAML connection. */
export function SsoPage(props: { id: number }) {
  return (
    <OrgFrame id={props.id} section="sso">
      <SsoBody />
    </OrgFrame>
  );
}
