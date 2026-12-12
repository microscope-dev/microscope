import { type ChildProcess, spawn } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";

import type { Page } from "@playwright/test";

import { type AuthApp, signedIn } from "./accounts";
import { orgByApi } from "./orgs";
import { expect, microscopeBinary, unique } from "./support";

/** A real `microscope agent run`, recording nothing, killed when the test ends. */
export interface RunningAgent {
  /** Everything it wrote to stderr, for failure messages. */
  log(): string;
  /** What the agent last wrote to its status file, such as enrolled, blocked, or revoked. */
  state(): Promise<string>;
  /** Kills it without a goodbye and starts it again on the same state, as a crash would. */
  crashAndRestart(): Promise<void>;
  stop(): Promise<void>;
}

function kill(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve();
  }
  return new Promise((done) => {
    child.on("exit", () => done());
    child.kill("SIGKILL");
  });
}

/**
 * Starts an agent with the given MICROSCOPE_ENROLL value and extra environment. It skips cloud
 * metadata and recording so tests neither wait on a metadata server nor profile the machine.
 */
export async function runAgent(
  enroll: string,
  env: Record<string, string> = {},
): Promise<RunningAgent> {
  const state = await mkdtemp(path.join(tmpdir(), "microscope-e8-agent-"));
  // Parallel profiling agents must not share receiver ports or read the runner's journal.
  const config = path.join(state, "agent.toml");
  await writeFile(
    config,
    `[telemetry]
otlp_http.enabled = false
otlp_grpc.enabled = false
prometheus.remote_write_enabled = false
prometheus.scrape_enabled = false
statsd.enabled = false
logs.enabled = false
journald.enabled = false
kmsg.enabled = false
host_metrics.enabled = false
k8s.enabled = false
`,
  );
  const log: string[] = [];
  const start = () => {
    const child = spawn(microscopeBinary, ["agent", "run", "--config", config], {
      env: {
        ...process.env,
        MICROSCOPE_ENROLL: enroll,
        MICROSCOPE_STATE_DIR: state,
        MICROSCOPE_TEST_DIE_WITH_PARENT: String(process.pid),
        MICROSCOPE_CLOUD_METADATA: "false",
        MICROSCOPE_RECORD_ENABLED: "false",
        ...env,
      },
      stdio: ["ignore", "ignore", "pipe"],
    });
    child.stderr?.on("data", (chunk: Buffer) => log.push(chunk.toString()));
    return child;
  };
  let child = start();
  return {
    log: () => log.join(""),
    state: async () => {
      try {
        const status = JSON.parse(await readFile(path.join(state, "status.json"), "utf8")) as {
          state?: string;
        };
        return status.state ?? "";
      } catch {
        return "";
      }
    },
    crashAndRestart: async () => {
      await kill(child);
      child = start();
    },
    stop: async () => {
      await kill(child);
      await rm(state, { recursive: true, force: true });
    },
  };
}

/** Mints an enrollment key through the API and returns its id and enroll URL. */
export async function keyByApi(
  page: Page,
  app: AuthApp,
  org: number | null,
  tags?: Record<string, string>,
): Promise<{ id: number; enroll: string }> {
  const made = await page.request.post(`${app.origin}/api/fleet/keys`, {
    data: {
      ...(org === null ? {} : { org_id: org }),
      name: unique("key "),
      tags: tags ?? { environment: "prod" },
    },
  });
  expect(made.status(), await made.text()).toBe(201);
  const body = (await made.json()) as { id: number; enroll_url: string };
  return { id: body.id, enroll: body.enroll_url };
}

/**
 * Resolves once the page has read /api/fleet, which says whether you own the org, and drawn
 * the answer. Start it before the navigation that loads it.
 */
export async function overviewLoaded(page: Page): Promise<void> {
  const answer = await page.waitForResponse(
    (response) => new URL(response.url()).pathname === "/api/fleet",
  );
  await answer.finished();
  await page.evaluate(
    () =>
      new Promise((done) => {
        requestAnimationFrame(done);
      }),
  );
}

export interface ListedMachine {
  id: number;
  hostname: string;
  state: string;
  capabilities: string[] | null;
}

/** Waits until services lists exactly one machine for the org in the given state. */
export async function oneMachine(
  page: Page,
  app: AuthApp,
  org: number | null,
  agent: RunningAgent,
  state = "live",
): Promise<ListedMachine> {
  const query = `${org === null ? "" : `org=${org}&`}state=any`;
  let found: ListedMachine | undefined;
  await expect
    .poll(
      async () => {
        const answer = await page.request.get(`${app.origin}/api/fleet/machines?${query}`);
        const machines = ((await answer.json()) as { machines: ListedMachine[] }).machines;
        found = machines.length === 1 ? machines[0] : undefined;
        return found?.state;
      },
      { timeout: 10_000, message: `no ${state} machine: ${agent.log()}` },
    )
    .toBe(state);
  if (!found) {
    throw new Error("the poll passed without a machine");
  }
  return found;
}

/** An org with a real agent enrolled in it, tagged so a test can find it by tag and node. */
export async function fleetOfOne(page: Page, app: AuthApp, env: Record<string, string> = {}) {
  await signedIn(page, app);
  const org = await orgByApi(page, app, unique("Fleet "));
  const key = await keyByApi(page, app, org, { environment: "prod", team: "search" });
  const node = unique("node-");
  const agent = await runAgent(key.enroll, {
    MICROSCOPE_TAGS: "cluster=lab-1",
    MICROSCOPE_NODE_NAME: node,
    ...env,
  });
  const machine = await oneMachine(page, app, org, agent).catch(async (error: unknown) => {
    await agent.stop();
    throw error;
  });
  return { org, key, node, agent, machine };
}
