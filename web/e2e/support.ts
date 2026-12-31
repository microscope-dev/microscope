import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import {
  createServer,
  type IncomingMessage,
  request as forward,
  type Server,
  type ServerResponse,
} from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import * as path from "node:path";
import { createInterface } from "node:readline";

import { test as base, expect, type Page } from "@playwright/test";

import { fromServices, toServices } from "../dev-cookies";
import { serveFrame } from "./frame";

export { expect };

export const root = path.join(import.meta.dirname, "..", "..");
const built = path.join(root, "build", "web");

/** Runtime address of a defined symbol in a PIE binary with ASLR disabled (`0x555555554000` base). */
export function pieSymbolAddress(binary: string, symbol: string): string {
  const output = execFileSync("nm", ["--defined-only", "-P", binary], { encoding: "utf8" });
  const prefix = `${symbol} `;
  for (const line of output.split("\n")) {
    if (line.startsWith(prefix)) {
      const offset = line.split(/\s+/u)[2];
      if (offset) return `0x${(0x555555554000n + BigInt(`0x${offset}`)).toString(16)}`;
    }
  }
  throw new Error(`symbol ${symbol} not found in ${binary}`);
}

export const servicesBinary =
  process.env.MICROSCOPE_SERVICES_BINARY ??
  path.join(root, "..", "services", "target", "debug", "microscope-services");

export const skipServices = process.env.MICROSCOPE_E2E_SKIP_SERVICES === "1";

type Handler = (request: IncomingMessage, response: ServerResponse) => void;

const TYPES: Record<string, string> = {
  ".js": "text/javascript",
  ".css": "text/css",
  ".svg": "image/svg+xml",
  ".woff2": "font/woff2",
  ".woff": "font/woff",
  ".map": "application/json",
  ".wasm": "application/wasm",
};

/**
 * Serves the production build the way a deployment does: assets by path, index.html for /app
 * and everything under it, and /api to the given handler. Anything else is a 404.
 */
async function serveBuild(api: Handler): Promise<{ origin: string; server: Server }> {
  const server = createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://page");
    if (url.pathname.startsWith("/api/")) {
      api(request, response);
      return;
    }
    const isApp = url.pathname === "/app" || url.pathname.startsWith("/app/");
    const file = isApp ? "/index.html" : path.posix.normalize(url.pathname);
    try {
      if (file === "/visualizer-frame.bin") {
        response.writeHead(404);
        response.end();
        return;
      }
      if (file === "/visualizer-frame") return await serveFrame(response, built);
      const body = await readFile(path.join(built, file));
      response.writeHead(200, {
        "Content-Type": TYPES[path.extname(file)] ?? "text/html",
      });
      response.end(body);
    } catch {
      response.writeHead(404);
      response.end();
    }
  });
  await new Promise<void>((done) => {
    server.listen(0, "127.0.0.1", done);
  });
  const { port } = server.address() as AddressInfo;
  return { origin: `http://127.0.0.1:${port}`, server };
}

function json(response: ServerResponse, status: number, body: unknown) {
  response.writeHead(status, { "Content-Type": "application/json" });
  response.end(JSON.stringify(body));
}

export interface App {
  origin: string;
  stop(): Promise<void>;
}

export const microscopeBinary =
  process.env.MICROSCOPE_BINARY ?? path.join(root, "target", "debug", "microscope");

export interface LocalApp extends App {
  /** The links `microscope web` printed: one that controls the session, one that only views. */
  control: string;
  view: string;
  /** Whether the server process is still running. */
  running(): boolean;
}

function isViewerArgs(args: readonly string[]): boolean {
  if (args.length === 0) return false;
  return args.some(
    (arg) =>
      arg === "--run" || arg === "--base" || arg.endsWith(".usprof") || arg.endsWith(".json"),
  );
}

/** Runs `microscope web` (captures/runs) or `microscope debug --web` (debugger) on a free port. */
export async function localApp(
  args: readonly string[] = [],
  options: { cwd?: string; env?: Record<string, string> } = {},
): Promise<LocalApp> {
  const prefix = isViewerArgs(args)
    ? ["web", "--no-open", "--port", "0"]
    : ["debug", "--web", "--no-open", "--port", "0"];
  const child = spawn(microscopeBinary, [...prefix, ...args], {
    stdio: ["ignore", "pipe", "pipe"],
    ...(options.cwd ? { cwd: options.cwd } : {}),
    env: {
      ...process.env,
      MICROSCOPE_CACHE_DIR: path.join(root, "target", "image-cache"),
      ...options.env,
    },
  });
  const log: string[] = [];
  createInterface({ input: child.stderr }).on("line", (line) => log.push(line));
  const links = await new Promise<{ control: string; view: string }>((resolve, reject) => {
    let control = "";
    createInterface({ input: child.stdout }).on("line", (line) => {
      if (line.startsWith("Open ")) {
        control = line.slice("Open ".length);
      } else if (line.startsWith("View-only link: ")) {
        resolve({ control, view: line.slice("View-only link: ".length) });
      }
    });
    child.on("exit", (code) => reject(new Error(`microscope web exited with ${code}: ${log}`)));
    child.on("error", reject);
  });
  return {
    origin: new URL(links.control).origin,
    ...links,
    running: () => child.exitCode === null && child.signalCode === null,
    // SIGTERM, so microscope ends a program it launched instead of leaving it behind.
    stop: () => stopChild(child, "SIGTERM"),
  };
}

export async function showPane(page: Page, name: string) {
  await page.getByRole("button", { name: "View", exact: true }).click();
  await page.getByRole("menuitem", { name: `Show ${name}`, exact: true }).click();
}

export async function enableInstructionStepping(page: Page) {
  await page.getByRole("button", { name: "Debug", exact: true }).click();
  await page.getByRole("menuitemcheckbox", { name: "Step by instruction", checked: false }).click();
}

function stopChild(child: ChildProcess, signal: NodeJS.Signals = "SIGKILL"): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    const killer =
      // sleep-ok: deadline
      signal === "SIGKILL" ? undefined : setTimeout(() => child.kill("SIGKILL"), 3_000);
    killer?.unref();
    child.on("exit", () => {
      if (killer) clearTimeout(killer);
      resolve();
    });
    child.kill(signal);
  });
}

export interface CloudOptions {
  /** The host pages use. Passkeys need a name, not an IP address. */
  host?: "127.0.0.1" | "localhost";
  /** More services flags. A limit flag here replaces the roomy default below. */
  args?: readonly string[];
}

/**
 * Per-client limits high enough that a worker's tests never trip them by accident. Tests of the
 * limits start their own services with lower ones.
 */
const ROOMY_LIMITS = [
  "--logins-per-client-per-minute",
  "--sign-in-starts-per-client-per-minute",
  "--email-requests-per-client-per-hour",
];

const FAST_E2E_DEFAULTS: readonly [string, string][] = [
  ["--shutdown-delay-secs", "0"],
  ["--leader-lease-secs", "3"],
  ["--ingest-fold-ms", "100"],
  ["--loader-wait-ms", "100"],
];

const roomyLimits = (args: readonly string[]) =>
  ROOMY_LIMITS.flatMap((flag) => (args.includes(flag) ? [] : [flag, "100000"]));

const fastDefaults = (args: readonly string[]) =>
  FAST_E2E_DEFAULTS.flatMap(([flag, value]) => (args.includes(flag) ? [] : [flag, value]));

/** Runs the real services binary against the dev database, behind the production build. */
export async function cloudApp(
  options: CloudOptions = {},
): Promise<App & { log: string[]; api: string }> {
  let api = "";
  const served = await serveBuild((request, response) => {
    const headers = { ...request.headers };
    if (typeof headers.cookie === "string") {
      headers.cookie = toServices(headers.cookie);
    }
    const upstream = forward(
      `${api}${request.url ?? "/"}`,
      { method: request.method, headers },
      (answer) => {
        const cookies = answer.headers["set-cookie"]?.map(fromServices);
        response.writeHead(answer.statusCode ?? 502, {
          ...answer.headers,
          ...(cookies ? { "set-cookie": cookies } : {}),
        });
        answer.pipe(response);
      },
    );
    upstream.on("error", () => json(response, 502, { error: "services is down" }));
    request.pipe(upstream);
  });

  const origin = served.origin.replace("127.0.0.1", options.host ?? "127.0.0.1");
  const log: string[] = [];
  const child = spawn(
    servicesBinary,
    [
      "--listen",
      "127.0.0.1:0",
      "--insecure-fast-password-hashing",
      // Each worker runs a few of these against one Postgres, which allows 100 connections.
      // With its LISTEN connection, an instance holds at most five.
      "--database-min-connections",
      "0",
      "--database-max-connections",
      "4",
      "--public-url",
      `${origin}/app/`,
      "--agent-token-keys",
      `1:${randomBytes(32).toString("base64url")}`,
      ...roomyLimits(options.args ?? []),
      ...fastDefaults(options.args ?? []),
      ...(options.args ?? []),
      // The dev object store from services' compose.yaml, for write-ahead batches and captures.
      "--storage-bucket",
      process.env.STORAGE_BUCKET ?? "dev",
      "--storage-endpoint",
      process.env.STORAGE_ENDPOINT ?? "http://127.0.0.1:8333",
      "--storage-access-key",
      process.env.STORAGE_ACCESS_KEY ?? "microscope",
      "--storage-secret-key",
      process.env.STORAGE_SECRET_KEY ?? "microscope-dev-secret",
      "--storage-allow-http",
      // The dev ClickHouse from services' compose.yaml, which holds recorded data.
      "--clickhouse-url",
      process.env.CLICKHOUSE_URL ?? "http://127.0.0.1:8123",
      "--clickhouse-writer-password",
      process.env.CLICKHOUSE_WRITER_PASSWORD ?? "microscope-dev",
      "--clickhouse-reader-password",
      process.env.CLICKHOUSE_READER_PASSWORD ?? "microscope-dev",
    ],
    { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, RUST_LOG: "info" } },
  );
  createInterface({ input: child.stderr }).on("line", (line) => log.push(`stderr: ${line}`));
  const stop = async () => {
    // SIGINT skips shutdown_delay_secs and immediately releases the leader lease in Postgres so
    // sibling Playwright workers do not wait 20s to run the ClickHouse loader.
    await stopChild(child, "SIGINT");
    await new Promise<void>((done) => {
      served.server.close(() => done());
      // close() waits for idle keep-alive sockets, which an open page may hold.
      served.server.closeAllConnections();
    });
  };

  const address = await new Promise<string>((resolve, reject) => {
    // services prints "listening" once it has migrated and bound; this is only a deadline.
    // sleep-ok: deadline
    const timer = setTimeout(() => reject(new Error(`services never listened: ${log}`)), 10_000);
    createInterface({ input: child.stdout }).on("line", (line) => {
      log.push(line);
      let fields: { message?: string; address?: string } | undefined;
      try {
        fields = (JSON.parse(line) as { fields?: typeof fields }).fields;
      } catch {
        return;
      }
      if (fields?.message === "listening" && fields.address) {
        clearTimeout(timer);
        resolve(fields.address);
      }
    });
    child.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`services exited with ${code}; is its database up? ${log.join("\n")}`));
    });
  }).catch(async (error: unknown) => {
    await stop();
    throw error;
  });
  api = `http://${address}`;
  return { origin, log, stop, api };
}

export function unique(prefix: string): string {
  return `${prefix}${randomBytes(5).toString("hex")}`;
}

/** Reads every panel again, from the command palette. */
export async function refreshDashboard(page: Page): Promise<void> {
  await page.keyboard.press("Control+k");
  await page.getByRole("combobox", { name: "Search commands" }).fill("Refresh dashboard");
  await page.keyboard.press("Enter");
}

/** Signs up a fresh account in the page's browser context, so its session cookie is set. */
export async function signUp(page: Page, origin: string): Promise<string> {
  const username = unique("e2e_");
  const reply = await page.request.post(`${origin}/api/users`, {
    data: { username, email: `${username}@example.test`, password: "correct horse battery" },
  });
  expect(reply.status(), await reply.text()).toBeLessThan(300);
  return username;
}

const axeSource = createRequire(import.meta.url).resolve("axe-core/axe.min.js");

interface AxeViolation {
  id: string;
  impact: string | null;
  nodes: { html: string }[];
}

/** Fails on any serious or critical WCAG 2.1 A or AA violation on the page. */
export async function expectAccessible(page: Page): Promise<void> {
  expect(await axeProblems(page)).toEqual([]);
}

/**
 * Every serious or critical WCAG 2.1 A or AA violation on the page, one line each. Pass `rules`
 * to run only those, such as color-contrast again after a theme switch.
 */
export async function axeProblems(page: Page, rules?: readonly string[]): Promise<string[]> {
  if (!(await page.evaluate(() => "axe" in window))) {
    await page.addScriptTag({ path: axeSource });
  }
  const violations = await page.evaluate(async (only) => {
    // A theme switch or a control enabling animates colors; check the settled ones, not a
    // frame mid-transition. Right before the scan, so one that starts late is caught too.
    for (const animation of document.getAnimations()) {
      if (animation.effect?.getComputedTiming().iterations !== Infinity) {
        animation.finish();
      }
    }
    const found = await (
      window as unknown as {
        axe: { run(context: Document, options: object): Promise<{ violations: AxeViolation[] }> };
      }
    ).axe.run(document, {
      runOnly: only
        ? { type: "rule", values: only }
        : { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] },
    });
    return found.violations.map(({ id, impact, nodes }) => ({
      id,
      impact,
      nodes: nodes.map(({ html }) => ({ html })),
    }));
  }, rules);
  return violations
    .filter((violation) => violation.impact === "serious" || violation.impact === "critical")
    .map((violation) => `${violation.id}: ${violation.nodes.map((node) => node.html).join(", ")}`);
}

export const VIEWPORTS = {
  desktop: { width: 1440, height: 900 },
  tablet: { width: 820, height: 1180 },
  phone: { width: 390, height: 844 },
} as const;

/** A CLI token for the page's signed-in account, as `microscope auth login` gets one. */
export async function cliToken(page: Page, origin: string): Promise<string> {
  const started = await page.request.post(`${origin}/api/cli/login/start`, {
    data: { label: "e2e" },
  });
  expect(started.status(), await started.text()).toBe(201);
  const { poll_token: poll, user_code: code } = (await started.json()) as {
    poll_token: string;
    user_code: string;
  };
  const approved = await page.request.post(`${origin}/api/cli/login/approve`, {
    data: { user_code: code },
  });
  expect(approved.status(), await approved.text()).toBeLessThan(300);
  const polled = await page.request.post(`${origin}/api/cli/login/poll`, {
    data: { poll_token: poll },
  });
  const body = (await polled.json()) as { token?: string };
  if (!body.token) {
    throw new Error(`no CLI token: ${JSON.stringify(body)}`);
  }
  return body.token;
}

/** Creates a project in the page's account's personal org, as captures need one. */
export async function createProject(page: Page, origin: string): Promise<void> {
  const reply = await page.request.post(`${origin}/api/projects`, { data: { name: unique("p") } });
  expect(reply.status(), await reply.text()).toBeLessThan(300);
}

/**
 * Uploads a capture as the page's account the way `microscope upload` does: policy, init,
 * PUT to the object store, commit. The fixtures hold nothing a sanitizer redacts, so the
 * bytes go as they are. Returns the capture's id.
 */
export async function uploadCapture(page: Page, origin: string, file: string): Promise<number> {
  const bytes = await readFile(file);
  const ask = async (route: string, data: unknown) => {
    const reply = await page.request.post(`${origin}/api/captures/v1/${route}`, { data });
    expect(reply.status(), await reply.text()).toBeLessThan(300);
    return (await reply.json()) as Record<string, unknown>;
  };
  const policy = await ask("policy", {});
  const name = path.basename(file);
  const init = await ask("init", { project_id: policy.projectId, name, byte_len: bytes.length });
  const target = String(init.uploadUrl);
  const put = await fetch(target.startsWith("/") ? `${origin}${target}` : target, {
    method: "PUT",
    headers: {
      "content-type": "application/octet-stream",
      ...(init.uploadHeaders as Record<string, string> | undefined),
    },
    body: bytes,
  });
  expect(put.status, await put.text()).toBeLessThan(300);
  const sha256 = createHash("sha256").update(bytes).digest("hex");
  const committed = await ask("commit", { upload_id: init.uploadId, sha256, name });
  return Number(committed.captureId);
}

export const test = base.extend<{ local: LocalApp }, { cloud: App }>({
  local: async ({}, use) => {
    const app = await localApp();
    await use(app);
    await app.stop();
  },
  cloud: [
    async ({}, use) => {
      const app = await cloudApp();
      await use(app);
      await app.stop();
    },
    { scope: "worker" },
  ],
});

/** A committed fixture capture, from web/test/fixtures/captures. */
export const capture = (name: string) =>
  path.join(import.meta.dirname, "..", "test", "fixtures", "captures", name);

interface Dropped {
  name: string;
  bytes: Uint8Array;
  lastModified?: number;
}

/** Drops files on the page the way a person dragging them from a file manager does. */
export async function drop(page: Page, files: readonly Dropped[], target = "[data-engine]") {
  const transfer = await page.evaluateHandle(
    (list) => {
      const data = new DataTransfer();
      for (const file of list) {
        data.items.add(
          new File([new Uint8Array(file.bytes)], file.name, { lastModified: file.lastModified }),
        );
      }
      return data;
    },
    files.map((file, at) => ({
      name: file.name,
      bytes: [...file.bytes],
      lastModified: file.lastModified ?? 1_000 + at,
    })),
  );
  await page.locator(target).dispatchEvent("drop", { dataTransfer: transfer });
}
