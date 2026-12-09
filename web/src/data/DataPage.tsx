import { useNavigate, useParams } from "@solidjs/router";
import { Match, Show, Switch } from "solid-js";

import { useOrg } from "../orgs/context";
import { NotFound } from "../pages/Placeholder";
import { Tabs } from "../ui/Tabs";
import { type DataTab, type Owner, TAB_LABEL, TABS } from "./api";
import { CollectionTab } from "./CollectionTab";
import { PrivacyTab } from "./PrivacyTab";
import { StorageTab } from "./StorageTab";
import { SymbolsTab } from "./SymbolsTab";

import styles from "../ui/page.module.css";

const isTab = (raw: string | undefined): raw is DataTab =>
  (TABS as readonly (string | undefined)[]).includes(raw);

/** Renders one data policy section for either a personal account or an organization. */
function DataPanel(props: { owner: Owner; tab: DataTab }) {
  return (
    <Switch>
      <Match when={props.tab === "collection"}>
        <CollectionTab owner={props.owner} />
      </Match>
      <Match when={props.tab === "privacy"}>
        <PrivacyTab owner={props.owner} />
      </Match>
      <Match when={props.tab === "symbols"}>
        <SymbolsTab owner={props.owner} />
      </Match>
      <Match when={props.tab === "storage"}>
        <StorageTab owner={props.owner} />
      </Match>
    </Switch>
  );
}

/** The four data policy tabs for an organization. */
function DataTabs(props: { owner: Owner; tab: DataTab; base: string }) {
  const navigate = useNavigate();
  return (
    <Tabs
      label="Data policy"
      tabs={TABS.map((id) => ({ id, label: TAB_LABEL[id] }))}
      selected={props.tab}
      onSelect={(id) => navigate(`${props.base}/${id}`)}
    >
      <div class={styles.stack}>
        <DataPanel owner={props.owner} tab={props.tab} />
      </div>
    </Tabs>
  );
}

/** /app/orgs/:id/data/:tab: the org's data policy. Each tab loads afresh when shown. */
export function OrgData() {
  const params = useParams<{ tab?: string }>();
  const view = useOrg();
  return (
    <Show when={isTab(params.tab) ? params.tab : null} fallback={<NotFound />}>
      {(tab) => (
        <DataTabs owner={view.org().id} tab={tab()} base={`/app/orgs/${view.org().id}/data`} />
      )}
    </Show>
  );
}
