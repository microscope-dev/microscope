import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createEffect, createMemo, For, Show } from "solid-js";

import { checkAccount, useAccount } from "../account";
import { withinBase } from "../base";
import { toHref } from "../history";
import { reload as reloadDirectory, useDirectory } from "../orgs";
import { accountPath, orgsPath } from "../routes";
import { standalone } from "../target";
import { classOf } from "../workbench/classes";
import { AccountBody } from "./Account";
import { DataPolicyPanel, parseDataTab } from "./data/DataPolicyPanel";
import { asked, Organizations, OrgView, ProjectsBody } from "./Orgs";
import { KeysBody, SettingsBody } from "./Settings";

import styles from "./pages.module.css";

const css = classOf(styles);

function AccountShell(props: { children: JSX.Element }) {
  const location = useLocation();
  const navigate = useNavigate();
  const account = useAccount();
  const directory = useDirectory();
  const pathname = createMemo(() => withinBase(location.pathname));

  createEffect(
    () => account().kind,
    (kind) => {
      if (standalone && kind === "checking") {
        void checkAccount();
      }
      if (standalone && kind === "in") {
        void reloadDirectory();
      }
    },
  );

  const orgs = createMemo(() => directory().orgs ?? []);
  const isAccount = createMemo(
    () => pathname() === accountPath() || pathname() === `${accountPath()}/`,
  );
  const isProjects = createMemo(
    () => pathname() === accountPath("projects") || pathname() === "/app/projects",
  );
  const isPersonalData = createMemo(() => pathname().startsWith(accountPath("data")));
  const isPrefs = createMemo(() => pathname() === accountPath("preferences"));
  const activeOrgId = createMemo(() => {
    const match = /^\/app\/orgs\/(\d+)/u.exec(pathname());
    return match ? Number(match[1]) : null;
  });

  const newOrg = () => {
    asked.setState({ form: "org" });
    navigate(toHref(orgsPath()));
  };

  return (
    <div class={css("split")} data-testid="account-shell">
      <nav class={css("sidebar")} aria-label="Account and organizations">
        <div class={css("sideHead")}>Personal</div>
        <Show when={standalone}>
          <a
            href={toHref(accountPath())}
            class={[css("sideItem"), { [css("on")]: isAccount() }]}
            aria-current={isAccount() ? "page" : undefined}
          >
            Account &amp; Security
          </a>
          <a
            href={toHref(accountPath("projects"))}
            class={[css("sideItem"), { [css("on")]: isProjects() }]}
            aria-current={isProjects() ? "page" : undefined}
          >
            Personal Projects
          </a>
          <a
            href={toHref(accountPath("data/services"))}
            class={[css("sideItem"), { [css("on")]: isPersonalData() }]}
            aria-current={isPersonalData() ? "page" : undefined}
          >
            Personal Data Policy
          </a>
        </Show>
        <a
          href={toHref(accountPath("preferences"))}
          class={[css("sideItem"), { [css("on")]: isPrefs() }]}
          aria-current={isPrefs() ? "page" : undefined}
        >
          Preferences &amp; Shortcuts
        </a>

        <Show when={standalone && account().kind === "in"}>
          <div class={css("sideHead")}>Organizations</div>
          <For each={orgs()}>
            {(org) => (
              <a
                href={toHref(orgsPath(org.id, "members"))}
                class={[css("sideItem"), { [css("on")]: activeOrgId() === org.id }]}
                aria-current={activeOrgId() === org.id ? "page" : undefined}
              >
                <span>{org.name}</span>
                <span class={css("badge")}>{org.role === "owner" ? "Owner" : "Member"}</span>
              </a>
            )}
          </For>
          <button
            type="button"
            class={css("sideItem")}
            onClick={newOrg}
            style={{ color: "var(--accent)" }}
          >
            + New organization
          </button>
        </Show>
      </nav>
      <div class={css("pageScroll")}>
        <div class={css("pageInner")}>{props.children}</div>
      </div>
    </div>
  );
}

export function AccountPage() {
  return (
    <AccountShell>
      <AccountBody />
    </AccountShell>
  );
}

export function PersonalProjectsPage() {
  return (
    <AccountShell>
      <h1 class={css("heading")}>Projects</h1>
      <ProjectsBody />
    </AccountShell>
  );
}

export function PersonalDataPage() {
  const params = useParams();
  const tab = createMemo(() => parseDataTab(params.tab));
  const account = useAccount();

  return (
    <AccountShell>
      <div>
        <h1 class={css("heading")}>Personal Data Policy</h1>
        <p class="muted" style={{ margin: "2px 0 0" }}>
          Recording rules, redaction, debug symbols, and storage retention for your personal scope.
        </p>
      </div>
      <Show
        when={account().kind === "in"}
        fallback={<p class="muted">Sign in to manage data policy.</p>}
      >
        <DataPolicyPanel org={null} tab={tab()} />
      </Show>
    </AccountShell>
  );
}

export function PreferencesPage() {
  return (
    <AccountShell>
      <h1 class={css("heading")}>Preferences &amp; Shortcuts</h1>
      <SettingsBody />
      <h2 class={css("subheading")} style={{ "margin-top": "12px" }}>
        Keyboard shortcuts
      </h2>
      <KeysBody />
    </AccountShell>
  );
}

export function OrgsIndexPage() {
  const account = useAccount();
  return (
    <AccountShell>
      <h1 class={css("heading")}>Organizations</h1>
      <Show
        when={account().kind === "in"}
        fallback={<p class="muted">Sign in to manage organizations and teams.</p>}
      >
        <Organizations />
      </Show>
    </AccountShell>
  );
}

export function OrgDetailPage(props: { forceSection?: string }) {
  const params = useParams();
  const orgId = createMemo(() => Number(params.org ?? "0"));
  const section = createMemo(() => props.forceSection ?? params.section ?? "members");
  const dataTab = createMemo(() => parseDataTab(params.tab));

  return (
    <AccountShell>
      <OrgView orgId={orgId()} section={section()} dataTab={dataTab()} />
    </AccountShell>
  );
}
