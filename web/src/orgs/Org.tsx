import { useParams } from "@solidjs/router";
import { Match, Show, Switch } from "solid-js";

import { NotFound, Placeholder } from "../pages/Placeholder";
import { SignedIn } from "./Frame";
import { MembersPage } from "./Members";
import { ProjectsPage } from "./Projects";
import { SettingsPage } from "./Settings";
import { TeamsPage } from "./Teams";

/** An org ID from the URL, or null for anything that is not a positive integer. */
export function orgId(raw: string | undefined): number | null {
  if (raw === undefined || !/^[1-9]\d{0,15}$/u.test(raw)) {
    return null;
  }
  return Number(raw);
}

/** /app/orgs/:id/:section?, one page per section of an org. */
export function OrgPage() {
  const params = useParams<{ id: string; section?: string }>();
  const section = () => params.section ?? "members";
  return (
    // Keyed, so moving to another org starts its pages afresh.
    <Show when={orgId(params.id)} keyed fallback={<NotFound />}>
      {(id) => (
        <SignedIn>
          <Switch fallback={<NotFound />}>
            <Match when={section() === "members"}>
              <MembersPage id={id} />
            </Match>
            <Match when={section() === "settings"}>
              <SettingsPage id={id} />
            </Match>
            <Match when={section() === "teams"}>
              <TeamsPage id={id} />
            </Match>
            <Match when={section() === "projects"}>
              <ProjectsPage id={id} />
            </Match>
            <Match when={section() === "sso"}>
              <Placeholder title="Organization" epic={7} />
            </Match>
          </Switch>
        </SignedIn>
      )}
    </Show>
  );
}
