import { createSignal, Match, Switch } from "solid-js";

import { PrivacyTab } from "../data/PrivacyTab";
import { StorageTab } from "../data/StorageTab";
import { useBreadcrumbs } from "../shell/chrome";
import { DetailHeader } from "../ui/MasterDetail";
import { Tabs } from "../ui/Tabs";

import pageStyles from "../ui/page.module.css";

const TABS = [
  { id: "privacy", label: "Privacy" },
  { id: "storage", label: "Storage" },
] as const;

type SettingsTab = (typeof TABS)[number]["id"];

/** /app/projects/personal/settings: personal workspace privacy and storage policies. */
export function PersonalSettings() {
  const [tab, setTab] = createSignal<SettingsTab>("privacy");
  useBreadcrumbs(() => ({
    parents: [{ label: "Projects", href: "/app/projects" }],
    current: "Personal workspace settings",
  }));

  return (
    <>
      <DetailHeader breadcrumb="Personal" title="Workspace settings" />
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
    </>
  );
}
