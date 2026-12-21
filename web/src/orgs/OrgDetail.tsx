import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { Loading, Show } from "solid-js";

import { NotFound } from "../pages/Placeholder";
import { useRuntime } from "../runtime";
import { tabCommands, usePageCommands } from "../shell/pageCommands";
import { Page } from "../ui/PageFrame";
import { EmptyState, LoadingState } from "../ui/States";
import { isUnder } from "../url";
import { ROLE_LABEL } from "./api";
import { OrgContext, type OrgView, useOrgsCatalog } from "./context";
import { orgHref } from "./OrgsShell";

const PARENTS = [{ label: "Organizations", href: "/app/orgs" }];

/** An org ID from the URL, or null for anything that is not a positive integer. */
export function orgId(raw: string | undefined): number | null {
  if (raw === undefined || !/^[1-9]\d{0,15}$/u.test(raw)) {
    return null;
  }
  return Number(raw);
}

/** /app/orgs/:id: the org's name, links between its pages, and the page. */
export function OrgDetail(props: { children?: JSX.Element }) {
  const params = useParams<{ id: string }>();
  return (
    <Show when={orgId(params.id)} keyed fallback={<NotFound />}>
      {(id) => <Detail id={id}>{props.children}</Detail>}
    </Show>
  );
}

function Detail(props: { id: number; children?: JSX.Element }) {
  const catalog = useOrgsCatalog();
  const org = () => catalog.orgs().find((each) => each.id === props.id);
  return (
    <Show
      when={org()}
      fallback={
        <Page title="Organization not found" parents={PARENTS}>
          <EmptyState title="You are not in this organization">
            It may have been deleted, or you may have left it.
          </EmptyState>
        </Page>
      }
    >
      {(found) => {
        const view: OrgView = {
          org: found,
          owner: () => found().role === "owner",
          reload: catalog.reload,
        };
        return (
          <OrgContext value={view}>
            <OrgPage view={view}>{props.children}</OrgPage>
          </OrgContext>
        );
      }}
    </Show>
  );
}

function OrgPage(props: { view: OrgView; children?: JSX.Element }) {
  const location = useLocation();
  const runtime = useRuntime();
  const base = () => orgHref(props.view.org().id);
  const tab = (path: string, label: string, under = false) => {
    const href = path === "" ? base() : `${base()}/${path}`;
    return {
      href: under ? `${href}/collection` : href,
      label,
      current: under ? isUnder(location.pathname, href) : location.pathname === href,
    };
  };
  const sso = () => props.view.owner() && runtime.mode === "cloud" && runtime.features.sso.saml;
  const tabs = () => [
    tab("", "Members"),
    tab("teams", "Teams"),
    tab("projects", "Projects"),
    tab("data", "Data", true),
    ...(sso() ? [tab("sso", "Single sign-on")] : []),
    tab("settings", "Settings"),
  ];
  const navigate = useNavigate();
  usePageCommands(() => tabCommands("Organization", tabs(), navigate));
  return (
    <Page
      parents={PARENTS}
      title={props.view.org().name}
      badge={ROLE_LABEL[props.view.org().role]}
      badgeTitle="Your role"
      width="form"
      tabs={{ label: "Organization pages", items: tabs() }}
    >
      <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
    </Page>
  );
}
