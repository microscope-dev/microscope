import { createMemo, For, Match, Switch } from "solid-js";

import { DATA_TABS, type DataTab } from "../../dataPolicy";
import { toHref } from "../../history";
import { accountPath, orgsPath } from "../../routes";
import { classOf } from "../../workbench/classes";
import { PrivacyView } from "./PrivacyView";
import { RecordingView } from "./RecordingView";
import { ServicesView } from "./ServicesView";
import { StorageView } from "./StorageView";
import { SymbolsView } from "./SymbolsView";

import styles from "../pages.module.css";

const css = classOf(styles);

export function parseDataTab(raw: string | undefined): DataTab {
  return DATA_TABS.find((t) => t.id === raw)?.id ?? "services";
}

export function DataPolicyPanel(props: { org: number | null; tab: DataTab }) {
  const tabHref = (id: DataTab) =>
    props.org === null
      ? toHref(accountPath(`data/${id}`))
      : toHref(orgsPath(props.org, "data", id));

  const currentTab = createMemo(() => props.tab);

  return (
    <div class="data-panel-page" data-testid="data-policy-panel">
      <div class={css("subpills")} role="tablist" aria-label="Data policy sections">
        <For each={DATA_TABS}>
          {(item) => (
            <a
              href={tabHref(item.id)}
              role="tab"
              aria-selected={currentTab() === item.id ? "true" : "false"}
              class={[css("subpill"), { [css("on")]: currentTab() === item.id }]}
              data-testid={`data-tab-${item.id}`}
            >
              {item.label}
            </a>
          )}
        </For>
      </div>

      <div style={{ "margin-top": "14px" }}>
        <Switch>
          <Match when={currentTab() === "services"}>
            <ServicesView org={props.org} />
          </Match>
          <Match when={currentTab() === "recording"}>
            <RecordingView org={props.org} />
          </Match>
          <Match when={currentTab() === "privacy"}>
            <PrivacyView org={props.org} />
          </Match>
          <Match when={currentTab() === "symbols"}>
            <SymbolsView org={props.org} />
          </Match>
          <Match when={currentTab() === "storage"}>
            <StorageView org={props.org} />
          </Match>
        </Switch>
      </div>
    </div>
  );
}
