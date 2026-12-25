import { useNavigate } from "@solidjs/router";
import type { JSX } from "@solidjs/web";
import { createSignal, For, onSettled, Show } from "solid-js";

import { day } from "../account/api";
import { isStatus } from "../auth/errors";
import { FormError, useAction } from "../auth/forms";
import { SignedIn } from "../auth/SignedIn";
import { ALL, resourceOwner, sections } from "../home/sections";
import { dashboardAt } from "../links";
import { fetchOrgs } from "../orgs/api";
import { createLoad, type Loaded, shown } from "../profiler/async";
import { usePageCommands } from "../shell/pageCommands";
import { Button } from "../ui/Button";
import type { Command } from "../ui/commands";
import { Dialog } from "../ui/Dialog";
import { aria } from "../ui/focus";
import { Page } from "../ui/PageFrame";
import { EmptyState, ErrorState, LoadingState } from "../ui/States";
import { copy } from "../ui/Toast";
import {
  ago,
  type Detail,
  ENVIRONMENT,
  fetchMachine,
  fetchOverview,
  formatAgentCpu,
  formatSampleRate,
  type Inventory,
  type MachineEvent,
  revokeMachine,
} from "./api";
import { CapabilityBadges, Fact, StateBadge } from "./parts";

import styles from "./machines.module.css";

const REFRESH_MS = 10_000;

const EVENT_LABEL: Record<string, string> = {
  agent_died: "The agent stopped without saying goodbye",
  host_died: "The host went down with the agent running",
  duplicated: "Another machine used this agent's key",
  split_from: "Enrolled as a copy of another machine",
  rekeyed: "The agent changed its key",
};

const WARNING_LABEL: Record<string, string> = {
  went_quiet: "The agent has not reported in recently.",
  duplicated_key: "Two machines have used this agent's key, such as a cloned disk.",
  old_version: "The agent is older than the newest one in this fleet.",
  cannot_record_syscalls: "Without BPF the agent cannot record syscalls or off-CPU time.",
  not_on_host_network: "The agent runs in its own network namespace, so it sees its own IPs.",
};

const memory = (mib: number | undefined) =>
  mib === undefined ? null : mib >= 1024 ? `${Math.round(mib / 102.4) / 10} GiB` : `${mib} MiB`;

const failure = <T,>(state: Loaded<T>) => (state.kind === "error" ? { error: state.error } : null);

/** /app/machines/:id: everything an operator needs about one host, and revoking it. */
export function MachinePage(props: { id: number }) {
  const [tick, setTick] = createSignal(0);
  onSettled(() => {
    const timer = setInterval(() => setTick((count) => count + 1), REFRESH_MS);
    return () => clearInterval(timer);
  });
  const refresh = () => {
    setTick((count) => count + 1);
  };
  const load = createLoad(
    () => ({ id: props.id, tick: tick() }),
    (key) => fetchMachine(key.id),
  );
  // A 404 means the machine is gone, whatever an earlier answer said.
  const machine = () => (isStatus(failure(load())?.error, 404) ? null : shown(load()));
  const title = () => shown(load())?.hostname ?? "Machine";
  const teams = createLoad(() => props.id, fetchOrgs);
  const listOwner = () => {
    const found = shown(load());
    const orgs = shown(teams());
    return found && orgs ? resourceOwner(found.org_id, orgs) : ALL;
  };
  return (
    <Page
      parents={[{ label: "Machines", href: sections.Machines }]}
      title={title()}
      actions={
        <Show when={machine()}>
          {(detail) => <Actions detail={detail()} listOwner={listOwner()} onChanged={refresh} />}
        </Show>
      }
    >
      <SignedIn>
        <Show
          when={machine()}
          fallback={
            <Show when={failure(load())} fallback={<LoadingState label="Loading the machine…" />}>
              {(failed) => (
                <Show
                  when={!isStatus(failed().error, 404)}
                  fallback={
                    <EmptyState title="No such machine">
                      It may belong to an organization you are not in.{" "}
                      <a href="/app/machines">See your machines</a>.
                    </EmptyState>
                  }
                >
                  <ErrorState
                    title="Could not load the machine"
                    error={failed().error}
                    onRetry={refresh}
                  />
                </Show>
              )}
            </Show>
          }
        >
          {(detail) => <Machine detail={detail()} listOwner={listOwner()} />}
        </Show>
      </SignedIn>
    </Page>
  );
}

const exploreHref = (detail: Detail, org: number) => dashboardAt({ org, machine: detail.id });

/** How the machine is doing and what you can do about it, on the title's line. */
function Actions(props: { detail: Detail; listOwner: number; onChanged: () => void }) {
  const owner = createLoad(
    () => props.detail.org_id,
    (org) => fetchOverview(org).then((overview) => overview.role === "owner"),
  );
  return (
    <>
      <StateBadge state={props.detail.state} />
      <span class={styles.muted}>
        {props.detail.state === "revoked" && props.detail.revoked_at !== null
          ? `Revoked ${ago(props.detail.revoked_at, Date.now())}`
          : `Last seen ${ago(props.detail.last_seen_at, Date.now())}`}
      </span>
      <Show when={props.listOwner !== ALL}>
        <a class={styles.actionLink} href={exploreHref(props.detail, props.listOwner)}>
          Explore live data
        </a>
      </Show>
      <Show when={props.detail.state !== "revoked" && shown(owner()) === true}>
        <Revoke detail={props.detail} onRevoked={props.onChanged} />
      </Show>
    </>
  );
}

function Machine(props: { detail: Detail; listOwner: number }) {
  const keysHref = (key: number) => {
    const query = props.listOwner > 0 ? `?owner=${props.listOwner}` : "";
    return `/app/machines/keys${query}#key-${key}`;
  };
  const inventory = (): Inventory => props.detail.inventory;
  const system = () => inventory().system;
  const otherTags = () => Object.entries(props.detail.tags).filter(([key]) => key !== ENVIRONMENT);
  const navigate = useNavigate();
  usePageCommands(() => {
    const { hostname, key } = props.detail;
    const commands: Command[] = [];
    if (props.listOwner !== ALL) {
      commands.push({
        id: "machine.explore",
        title: "Explore live data",
        group: "Machine",
        keywords: `open dashboards live fleet this machine ${hostname}`,
        run: () => navigate(exploreHref(props.detail, props.listOwner)),
      });
      if (key)
        commands.push({
          id: "machine.key",
          title: "Open this machine’s enrollment key",
          group: "Machine",
          keywords: key.name,
          run: () => navigate(keysHref(key.id)),
        });
    }
    if (hostname)
      commands.push({
        id: "machine.hostname",
        title: "Copy hostname",
        group: "Machine",
        keywords: `host name ${hostname}`,
        run: () => void copy("hostname", hostname),
      });
    if (key)
      commands.push({
        id: "machine.copy-key",
        title: "Copy enrollment key name",
        group: "Machine",
        keywords: key.name,
        run: () => void copy("key name", key.name),
      });
    return commands;
  });
  const unknownProjects = () => props.detail.unknown_projects ?? [];
  return (
    <>
      <Show when={props.detail.warnings.length > 0 || unknownProjects().length > 0}>
        <ul class={styles.list} aria-label="Warnings">
          <For each={props.detail.warnings}>
            {(warning) => (
              <li class={styles.row}>
                <span class={styles.danger}>{WARNING_LABEL[warning] ?? warning}</span>
              </li>
            )}
          </For>
          <Show when={unknownProjects().length > 0}>
            <li class={styles.row}>
              <span class={styles.danger}>
                Unknown <code>MICROSCOPE_PROJECT</code>{" "}
                {unknownProjects().length === 1 ? "name" : "names"}: {unknownProjects().join(", ")}{" "}
                (data is routed to Unassigned). <a href="/app/projects">Create on Projects page</a>.
              </span>
            </li>
          </Show>
        </ul>
      </Show>
      <div class={styles.cards}>
        <RecordingSection detail={props.detail} />
        <Section title="Host">
          <dl class={styles.facts}>
            <Fact label="Hostname" value={props.detail.hostname} />
            <Fact label="OS" value={system()?.os} />
            <Fact label="Kernel" value={system()?.kernel} />
            <Fact label="Architecture" value={system()?.arch} />
            <Fact label="CPUs" value={system()?.cpus} />
            <Fact label="Memory" value={memory(system()?.memory_mib)} />
            <Fact
              label="Container"
              value={
                inventory().container === undefined
                  ? "None"
                  : `${inventory().container?.runtime}${inventory().container?.host_pids ? ", sees host processes" : ""}`
              }
            />
            <Fact label="Agent version" value={props.detail.agent_version} />
          </dl>
        </Section>
        <Section title="Capabilities">
          <CapabilityBadges capabilities={inventory().capabilities} />
        </Section>
        <Section title="Cloud">
          <Show
            when={inventory().cloud}
            fallback={<p class={styles.muted}>Not on a cloud the agent recognizes.</p>}
          >
            {(cloud) => (
              <dl class={styles.facts}>
                <Fact label="Provider" value={cloud().provider} />
                <Fact label="Region" value={cloud().region} />
                <Fact label="Zone" value={cloud().zone} />
                <Fact label="Instance type" value={cloud().instance_type} />
                <Fact label="Instance" value={cloud().instance_id} />
              </dl>
            )}
          </Show>
        </Section>
        <Section title="Kubernetes">
          <Show
            when={inventory().kubernetes}
            fallback={<p class={styles.muted}>Not running in Kubernetes.</p>}
          >
            {(kubernetes) => (
              <dl class={styles.facts}>
                <Fact label="Node" value={kubernetes().node} />
                <Fact label="Node IPs" value={kubernetes().node_ips?.join(", ")} />
              </dl>
            )}
          </Show>
        </Section>
        <Section title="Tags">
          <dl class={styles.facts}>
            <Fact label="Environment" value={props.detail.tags[ENVIRONMENT]} />
            <For each={otherTags()}>{([key, value]) => <Fact label={key} value={value} />}</For>
          </dl>
        </Section>
        <Section title="Enrollment">
          <dl class={styles.facts}>
            <dt>Key</dt>
            <dd>
              <Show when={props.detail.key} fallback="—">
                {(key) => (
                  <Show when={props.listOwner !== ALL} fallback={key().name}>
                    <a href={keysHref(key().id)}>{key().name}</a>
                  </Show>
                )}
              </Show>
            </dd>
            <Fact label="Fingerprint" value={props.detail.fingerprint} />
            <Fact label="Enrolled" value={day(props.detail.created_at * 1000)} />
            <Fact label="Agent ID" value={props.detail.id} />
          </dl>
        </Section>
        <Section title="Network">
          <dl class={styles.facts}>
            <Fact label="Primary IP" value={props.detail.primary_ip} />
            <Fact label="Egress IP" value={props.detail.egress_ip} />
          </dl>
          <Show
            when={(inventory().network?.interfaces.length ?? 0) > 0}
            fallback={<p class={styles.muted}>The agent reported no network interfaces.</p>}
          >
            <ul class={styles.list} aria-label="Network interfaces">
              <For each={inventory().network?.interfaces ?? []}>
                {(each) => (
                  <li class={styles.row}>
                    <span class={styles.grow}>
                      <span>
                        <code>{each.name}</code>
                        <span class={styles.muted}>
                          {" "}
                          {[each.kind, each.state, each.mac].filter(Boolean).join(", ")}
                        </span>
                      </span>
                      <span class={styles.muted}>
                        {(each.addresses ?? []).join(", ") || "No addresses"}
                      </span>
                    </span>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </Section>
        <Section title="Recent events">
          <Events events={props.detail.events} />
        </Section>
      </div>
    </>
  );
}

export function RecordingSection(props: { detail: Detail }) {
  const programs = () => props.detail.recorded_programs ?? [];
  return (
    <Section title="Recording">
      <dl class={styles.facts}>
        <Fact
          label="Sample rate"
          value={formatSampleRate(props.detail.sample_rate_hz, props.detail.samples_15m)}
        />
        <Fact
          label="Agent CPU"
          value={formatAgentCpu(props.detail.agent_cpu_percent, props.detail.cpu_limit_percent)}
        />
        <Fact label="Recorded programs" value={programs().length} />
      </dl>
      <Show
        when={programs().length > 0}
        fallback={<p class={styles.muted}>No programs recorded in the last 15 minutes.</p>}
      >
        <ul class={styles.list} aria-label="Recorded programs">
          <For each={programs()}>
            {(entry) => (
              <li class={styles.row}>
                <span class={styles.grow}>
                  <span>
                    <code>{entry.program}</code>
                    <Show when={entry.service_name && entry.service_name !== entry.program}>
                      <span class={styles.muted}> as {entry.service_name}</span>
                    </Show>
                  </span>
                  <span class={styles.muted}>
                    {entry.is_unassigned ? (
                      "Unassigned"
                    ) : (
                      <a href={`/app/projects/${entry.project_id}`}>{entry.project_name}</a>
                    )}
                    {", "}
                    {entry.processes_now} {entry.processes_now === 1 ? "process" : "processes"}
                    <Show when={entry.matched_by}>{(matched) => <>, {matched()}</>}</Show>
                  </span>
                </span>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </Section>
  );
}

function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class={styles.section} aria-label={props.title}>
      <h2 class={styles.heading}>{props.title}</h2>
      {props.children}
    </section>
  );
}

function Events(props: { events: readonly MachineEvent[] }) {
  return (
    <Show
      when={props.events.length > 0}
      fallback={<p class={styles.muted}>Nothing unusual has happened to this agent.</p>}
    >
      <ul class={styles.list} aria-label="Agent events">
        <For each={props.events}>
          {(event) => (
            <li class={styles.row}>
              <span class={styles.grow}>
                <span>{EVENT_LABEL[event.kind] ?? event.kind}</span>
                <span class={styles.muted}>
                  {event.count === 1
                    ? ago(event.last_at, Date.now())
                    : `${event.count} times, last ${ago(event.last_at, Date.now())}`}
                </span>
              </span>
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

function Revoke(props: { detail: Detail; onRevoked: () => void }) {
  const [asking, setAsking] = createSignal(false);
  const revoke = useAction(async () => {
    await revokeMachine(props.detail.id);
    setAsking(false);
    props.onRevoked();
  });
  return (
    <>
      <Button variant="danger" onClick={() => setAsking(true)}>
        Revoke
      </Button>
      <Dialog
        open={asking()}
        onClose={() => setAsking(false)}
        title={`Revoke ${props.detail.hostname}?`}
      >
        <p class={styles.muted}>
          Its agent is refused from its next report on and stops recording. To bring the machine
          back, enroll it again with a key.
        </p>
        <FormError error={revoke.error()} />
        <div class={styles.actions}>
          <Button
            variant="danger"
            aria-disabled={aria(revoke.busy())}
            onClick={() => void revoke.start()}
          >
            Revoke machine
          </Button>
          <Button onClick={() => setAsking(false)} data-autofocus>
            Cancel
          </Button>
        </div>
      </Dialog>
    </>
  );
}
