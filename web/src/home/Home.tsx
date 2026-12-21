import { useLocation, useNavigate } from "@solidjs/router";
import { createMemo, For, lazy, Show } from "solid-js";

import { Loaded, useLoad } from "../account/Frame";
import { SignedIn } from "../auth/SignedIn";
import { Dropzone, templates } from "../dashboards/LocalLibrary";
import { dashboardAt, dashboardPage } from "../links";
import { useBreadcrumbs } from "../shell/chrome";
import { Button } from "../ui/Button";
import { DetailHeader, MasterDetail, NavGroup, NavLink } from "../ui/MasterDetail";
import { Select } from "../ui/Select";
import { EmptyState } from "../ui/States";
import { filters, int, text } from "../url";
import { useQuery } from "../useQuery";
import { fetchOwners, type Owner } from "./api";
import { ResourceList } from "./ResourceList";
import { ALL, ownerFilter, type Section, sectionHref, sectionNames, sections } from "./sections";
import { SymbolIcon } from "./SymbolIcon";

import styles from "./home.module.css";

const Fleet = lazy(() => import("../machines/List"), { export: "Fleet" });
const querySchema = { ...ownerFilter, q: text(), env: text(), tag: filters(), key: int(0) };

export function HomePage() {
  return (
    <SignedIn>
      <Library />
    </SignedIn>
  );
}

function Library() {
  const location = useLocation();
  const navigate = useNavigate();
  const section = createMemo(
    () =>
      sectionNames.find((name) => sections[name] === location.pathname.replace(/\/$/u, "")) ??
      "Recent",
  );
  useBreadcrumbs(() => ({ current: section() }));
  const [query, setQuery] = useQuery(querySchema);
  const owner = createMemo(() => query().owner);
  const load = useLoad(fetchOwners);
  const href = (name: Section) => sectionHref(name, owner());
  const org = () => Math.max(0, owner());
  const machineQuery = () => (org() ? `?owner=${org()}` : "");
  const liveInHeader = () => section() === "Recent" || section() === "Investigations";
  const live = () => (
    <a class={liveInHeader() ? styles.primary : styles.live} href={dashboardAt({ org: org() })}>
      {section() === "Investigations" ? "Explore the live fleet" : "Explore live fleet"}
    </a>
  );
  const nav = (name: Section) => (
    <NavLink href={href(name)} current={section() === name}>
      <SymbolIcon name={name} />
      {name}
    </NavLink>
  );
  const actions = () => {
    switch (section()) {
      case "Recent":
      case "Investigations":
        return live();
      case "Dashboards":
        return (
          <a class={styles.primary} href={dashboardPage("blank", org())}>
            + New dashboard
          </a>
        );
      case "Captures":
        return null;
      case "Machines":
        return (
          <>
            <Button onClick={() => navigate(`/app/machines/keys${machineQuery()}`)}>
              Enrollment keys
            </Button>
            <a class={styles.primary} href={`/app/machines/add${machineQuery()}`}>
              Add a machine
            </a>
          </>
        );
    }
  };
  return (
    <MasterDetail
      title="Home"
      navLabel="Home sections"
      nav={
        <>
          <NavGroup>{nav("Recent")}</NavGroup>
          <NavGroup>
            <For each={sectionNames.slice(1)}>{nav}</For>
            <NavLink href="/app/projects" current={false}>
              <SymbolIcon name="Projects" />
              Projects
            </NavLink>
          </NavGroup>
          <Show when={!liveInHeader()}>
            <NavGroup>{live()}</NavGroup>
          </Show>
        </>
      }
    >
      <DetailHeader title={section()} actions={actions()} />
      <Loaded load={load} what="organizations">
        {(all) => {
          const owners = createMemo(() =>
            owner() === ALL ? all() : all().filter((each) => (each.org ?? 0) === owner()),
          );
          return (
            <Show
              when={owners().length}
              fallback={
                <EmptyState title="You are not in this organization">
                  <a href={sections[section()]}>See your own {section().toLowerCase()}</a>
                </EmptyState>
              }
            >
              <div class={styles.toolbar}>
                <Show when={all().length > 1}>
                  <Select
                    label="Organization"
                    hideLabel
                    value={String(owner())}
                    options={[
                      { value: String(ALL), label: "All organizations" },
                      ...all().map((each) => ({ value: String(each.org ?? 0), label: each.name })),
                    ]}
                    onChange={(value) =>
                      setQuery({ owner: Number(value), env: "", tag: [], key: 0 })
                    }
                  />
                </Show>
                <input
                  class={styles.search}
                  type="search"
                  aria-label="Search"
                  placeholder={
                    section() === "Machines"
                      ? "Host, IP, MAC, instance, region, or node"
                      : `Filter ${section().toLowerCase()}…`
                  }
                  value={query().q}
                  onInput={(event) => setQuery({ q: event.currentTarget.value }, { replace: true })}
                />
              </div>
              <Show when={owners()} keyed>
                {(selected) => (
                  <Contents section={section()} owners={selected} search={query().q} org={org()} />
                )}
              </Show>
            </Show>
          );
        }}
      </Loaded>
    </MasterDetail>
  );
}

function Contents(props: {
  section: Section;
  owners: readonly Owner[];
  search: string;
  org: number;
}) {
  const templateLinks = () => (
    <section class={styles.templates} aria-label="Templates">
      <h2>Templates</h2>
      <For each={templates}>
        {([id, title, description]) => (
          <a href={dashboardPage(id, props.org)}>
            <strong>{title}</strong>
            <span>{description}</span>
          </a>
        )}
      </For>
    </section>
  );
  return (
    <Show
      when={props.section === "Machines"}
      fallback={
        <>
          <ResourceList section={props.section} search={props.search} owners={props.owners}>
            <div class={styles.empty}>
              <strong>No recent activity</strong>
              <p>Connect a machine or open a capture to get started.</p>
              <a href={`/app/machines/add${props.org ? `?owner=${props.org}` : ""}`}>
                Add a machine
              </a>
              <a href={sectionHref("Captures", props.owners.length === 1 ? props.org : ALL)}>
                Open a capture
              </a>
            </div>
            {templateLinks()}
          </ResourceList>
          <Show when={props.section === "Dashboards"}>{templateLinks()}</Show>
          <Show when={props.section === "Captures"}>
            <Dropzone />
          </Show>
        </>
      }
    >
      <Fleet owners={props.owners} search={props.search} />
    </Show>
  );
}
