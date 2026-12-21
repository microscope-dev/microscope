import { useLocation, useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { Loading, Show } from "solid-js";

import { NotFound } from "../pages/Placeholder";
import { useRuntime } from "../runtime";
import { tabCommands, useBreadcrumbs, usePageCommands } from "../shell/chrome";
import { DetailHeader, isUnder, RouteTabs } from "../ui/MasterDetail";
import { EmptyState, LoadingState } from "../ui/States";
import { ROLE_LABEL } from "./api";
import { OrgContext, type OrgView, useOrgsCatalog } from "./context";
import { orgHref } from "./OrgsShell";

/** An org ID from the URL, or null for anything that is not a positive integer. */
export function orgId(raw: string | undefined): number | null {
  if (raw === undefined || !/^[1-9]\d{0,15}$/u.test(raw)) {
    return null;
  }
  return Number(raw);
}

/** The right side of /app/orgs/:id: the org's name, links between its pages, and the page. */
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
        <>
          <DetailHeader title="Organization not found" />
          <EmptyState title="You are not in this organization">
            It may have been deleted, or you may have left it.
          </EmptyState>
        </>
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
            <DetailHeader
              breadcrumb="Organization"
              title={found().name}
              badge={ROLE_LABEL[found().role]}
              badgeTitle="Your role"
            />
            <Tabs view={view} />
            <Loading fallback={<LoadingState label="Loading…" />}>{props.children}</Loading>
          </OrgContext>
        );
      }}
    </Show>
  );
}

function Tabs(props: { view: OrgView }) {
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
  useBreadcrumbs(() => ({
    parents: [
      { label: "Organizations", href: "/app/orgs" },
      { label: props.view.org().name, href: base() },
    ],
    current: tabs().find((item) => item.current)?.label ?? "Members",
  }));
  return <RouteTabs label="Organization pages" tabs={tabs()} />;
}
