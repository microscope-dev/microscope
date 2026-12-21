import { createSignal, Match, Switch } from "solid-js";

import { PrivacyTab } from "../data/PrivacyTab";
import { StorageTab } from "../data/StorageTab";
import { Tabs } from "../ui/Tabs";

import pageStyles from "../ui/page.module.css";

const TABS = [
  { id: "privacy", label: "Privacy" },
  { id: "storage", label: "Storage" },
] as const;

type SettingsTab = (typeof TABS)[number]["id"];

export function Workspace() {
  const [tab, setTab] = createSignal<SettingsTab>("privacy");

  return (
    <Tabs
      label="Personal settings"
      tabs={[...TABS]}
      selected={tab()}
      onSelect={(next) => setTab(next as SettingsTab)}
    >
      <div class={pageStyles.stack}>
        <Switch>
          <Match when={tab() === "privacy"}>
            <PrivacyTab owner={null} />
          </Match>
          <Match when={tab() === "storage"}>
            <StorageTab owner={null} />
          </Match>
        </Switch>
      </div>
    </Tabs>
  );
}
