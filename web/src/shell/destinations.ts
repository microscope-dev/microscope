import { templates } from "../dashboards/templates";
import { ownerFilter } from "../home/sections";
import { dashboardAt, dashboardPage } from "../links";
import { openCaptureCommand } from "../profiler/handoff";
import type { Command } from "../ui/commands";
import { decode, int } from "../url";

const machine = (page: string) => (org: number) =>
  `/app/machines/${page}${org ? `?owner=${org}` : ""}`;

export function destinations(navigate: (href: string) => void, admin: boolean): Command[] {
  const link = (
    id: string,
    title: string,
    keywords: string,
    href: (org: number) => string,
    group = "Go to",
  ): Command => ({
    id,
    title,
    keywords,
    group,
    run: () => {
      const { owner, org } = decode(
        { ...ownerFilter, org: int(0) },
        globalThis.location?.search ?? "",
      );
      navigate(href(Math.max(0, owner > 0 ? owner : org)));
    },
  });
  return [
    link(
      "fleet.live",
      "Explore the live fleet",
      "dashboard investigate machines telemetry realtime",
      (org) => dashboardAt({ org }),
      "Quick actions",
    ),
    link(
      "machine.add",
      "Add a machine",
      "install connect enroll agent host onboarding",
      machine("add"),
      "Quick actions",
    ),
    openCaptureCommand(navigate),
    link(
      "dashboard.new",
      "Create dashboard",
      "new blank empty custom",
      (org) => dashboardPage("blank", org),
      "Quick actions",
    ),
    link(
      "machine.keys",
      "Enrollment keys",
      "machine agent tokens credentials manage api key",
      machine("keys"),
    ),
    link(
      "account.security",
      "Account security",
      "settings password passkeys two-factor authentication 2fa mfa login sign-in api key cli tokens sessions",
      () => "/app/account/security",
    ),
    link(
      "personal.settings",
      "Personal workspace settings",
      "privacy storage retention data policies",
      () => "/app/projects/personal/settings",
    ),
    link(
      "org.invitations",
      "Organization invitations",
      "join invites pending accept decline team",
      () => "/app/orgs/invitations",
    ),
    ...templates.map(([id, name, description]) =>
      link(
        `template.${id}`,
        `${name} dashboard`,
        `template preset built-in ${description} ${id === "service-health" ? "latency traces metrics" : "diff flamegraph profiling"}`,
        (org) => dashboardPage(id, org),
      ),
    ),
    ...(admin
      ? [
          link(
            "admin",
            "Admin",
            "administration signup invite codes registration",
            () => "/app/admin",
          ),
        ]
      : []),
  ];
}
