import { useNavigate, useParams } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { Match, Show, Switch } from "solid-js";

import { AccountFrame } from "../account/Frame";
import { OrgFrame, SignedIn } from "../orgs/Frame";
import { orgId } from "../orgs/Org";
import { NotFound } from "../pages/Placeholder";
import { Tabs } from "../ui/Tabs";
import { type DataTab, type Owner, TAB_LABEL, TABS } from "./api";
import { PrivacyTab } from "./PrivacyTab";
import { RecordingTab } from "./RecordingTab";
import { ServicesTab } from "./ServicesTab";
import { StorageTab } from "./StorageTab";
import { SymbolsTab } from "./SymbolsTab";

import styles from "../orgs/orgs.module.css";

const isTab = (raw: string | undefined): raw is DataTab =>
  (TABS as readonly (string | undefined)[]).includes(raw);

/** The five data policy tabs for one owner, each its own URL so a link opens the right one. */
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
        <Switch>
          <Match when={props.tab === "services"}>
            <ServicesTab owner={props.owner} />
          </Match>
          <Match when={props.tab === "recording"}>
            <RecordingTab owner={props.owner} />
          </Match>
          <Match when={props.tab === "privacy"}>
            <PrivacyTab owner={props.owner} />
          </Match>
          <Match when={props.tab === "storage"}>
            <StorageTab owner={props.owner} />
          </Match>
          <Match when={props.tab === "symbols"}>
            <SymbolsTab owner={props.owner} />
          </Match>
        </Switch>
      </div>
    </Tabs>
  );
}

/** The tab from the URL. Switching tabs keeps the frame; each tab loads afresh when shown. */
function WithTab(props: { children: (tab: () => DataTab) => JSX.Element }) {
  const params = useParams<{ tab?: string }>();
  return (
    <Show when={isTab(params.tab) ? params.tab : null} fallback={<NotFound />}>
      {(tab) => props.children(tab)}
    </Show>
  );
}

/** /app/orgs/:id/data/:tab */
export function OrgDataPage() {
  const params = useParams<{ id: string }>();
  return (
    <Show when={orgId(params.id)} keyed fallback={<NotFound />}>
      {(id) => (
        <WithTab>
          {(tab) => (
            <SignedIn>
              <OrgFrame id={id} section="data">
                <DataTabs owner={id} tab={tab()} base={`/app/orgs/${id}/data`} />
              </OrgFrame>
            </SignedIn>
          )}
        </WithTab>
      )}
    </Show>
  );
}

/** /app/account/data/:tab, the same settings for a personal account. */
export function AccountDataPage() {
  return (
    <WithTab>
      {(tab) => (
        <AccountFrame title="Your data">
          <DataTabs owner={null} tab={tab()} base="/app/account/data" />
        </AccountFrame>
      )}
    </WithTab>
  );
}
