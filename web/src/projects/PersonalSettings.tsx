import { createSignal, Match, Switch } from "solid-js";

import { PrivacyTab } from "../data/PrivacyTab";
import { StorageTab } from "../data/StorageTab";
import { Tabs } from "../ui/Tabs";

import orgStyles from "../orgs/orgs.module.css";
import styles from "./projects.module.css";

const TABS = [
  { id: "privacy", label: "Privacy" },
  { id: "storage", label: "Storage" },
] as const;

type SettingsTab = (typeof TABS)[number]["id"];

/** /app/projects/personal/settings: personal workspace privacy and storage policies. */
export function PersonalSettings() {
  const [tab, setTab] = createSignal<SettingsTab>("privacy");

  return (
    <>
      <div class={styles.header}>
        <div class={styles.headerText}>
          <span class={styles.breadcrumb}>Personal</span>
          <h1 class={styles.pageTitle}>Workspace settings</h1>
        </div>
      </div>
      <Tabs
        label="Personal settings"
        tabs={[...TABS]}
        selected={tab()}
        onSelect={(next) => setTab(next as SettingsTab)}
      >
        <div class={orgStyles.stack}>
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
    </>
  );
}
