import { type ChildProcessByStdio, spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

import type { Page } from "@playwright/test";

import { type AuthApp, authApp, expect, test } from "./accounts";
import { fleetOfOne } from "./agents";
import { fixture } from "./drawings";
import { projectByApi } from "./orgs";
import { expectAccessible, skipServices, unique } from "./support";

test.skip(skipServices, "MICROSCOPE_E2E_SKIP_SERVICES=1 skips the tests that run services");

test("a machine that has not opted in says remote debugging is off", async ({ page, auth }) => {
  const { agent, machine, org } = await fleetOfOne(page, auth);
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    const section = page.getByRole("region", { name: "Remote debugging" });
    await expect(section).toContainText("Off. remote debugging is off on this machine");
    await expect(section.getByRole("button", { name: "Start remote debug" })).toHaveCount(0);
    await expectAccessible(page);

    // Asked directly, services refuses too.
    const project = await projectByApi(page, auth, org, unique("p-"));
    const refused = await page.request.post(`${auth.origin}/api/debug/sessions`, {
      data: { machine: machine.id, project, pid: process.pid },
    });
    expect(refused.status()).toBe(409);
    expect(await refused.json()).toEqual({
      error: "this machine has not opted in to remote debugging",
    });
  } finally {
    await agent.stop();
  }
});

test("an opted-in machine says it is ready", async ({ page, auth }) => {
  const { agent, machine } = await fleetOfOne(page, auth, { MICROSCOPE_DEBUG_ALLOW: "true" });
  try {
    await page.goto(`${auth.origin}/app/machines/${machine.id}`);
    await expect(page.getByRole("region", { name: "Remote debugging" })).toContainText("Ready:");
  } finally {
    await agent.stop();
  }
});

/**
 * A services with remote debug timeouts short enough to wait out in a test. Only the idle test
 * wants a short idle timeout; the others would detach while a slow step runs.
 */
function quickApp(idleSecs = 60) {
  return authApp([
    "--remote-debug-idle-secs",
    String(idleSecs),
    "--remote-debug-grace-secs",
    "1",
    "--remote-debug-silence-secs",
    "2",
  ]);
}

/** The `attach` test program, waiting on stdin for its release byte. */
async function target(): Promise<ChildProcessByStdio<Writable, Readable, null>> {
  const child = spawn(fixture("attach"), [], { stdio: ["pipe", "pipe", "ignore"] });
  await new Promise<void>((ready, failed) => {
    createInterface({ input: child.stdout }).on("line", (line) => {
      if (line === "READY") {
        ready();
      }
    });
    child.on("error", failed);
    child.on("exit", (code) => failed(new Error(`attach exited with ${code} before READY`)));
  });
  return child;
}

const tracer = async (pid: number) =>
  /^TracerPid:\s*(\d+)$/mu.exec(await readFile(`/proc/${pid}/status`, "utf8"))?.[1];

/** An org with a project and an opted-in agent, as the page's signed-in owner. */
async function optedIn(page: Page, app: AuthApp) {
  const fleet = await fleetOfOne(page, app, { MICROSCOPE_DEBUG_ALLOW: "true" });
  const project = await projectByApi(page, app, fleet.org, unique("p-"));
  return { ...fleet, project };
}

/** Starts a session through the API, as the Start button does. */
async function startByApi(page: Page, app: AuthApp, machine: number, project: number, pid: number) {
  const started = await page.request.post(`${app.origin}/api/debug/sessions`, {
    data: { machine, project, pid },
  });
  expect(started.status(), await started.text()).toBe(201);
  return ((await started.json()) as { id: number }).id;
}

interface Wire {
  texts: { type: string; id?: number; event?: string; success?: boolean; body?: unknown }[];
  binaries: { id: number; length: number }[];
  closed: string | null;
}

/** Opens the relay's socket in the page, keeping every frame it hears on `window.wire`. */
function openSocket(page: Page, url: string) {
  return page.evaluate(
    (address) =>
      new Promise<void>((open, failed) => {
        const socket = new WebSocket(address);
        socket.binaryType = "arraybuffer";
        const wire = {
          socket,
          texts: [] as unknown[],
          binaries: [] as unknown[],
          closed: null as string | null,
        };
        Object.assign(window, { wire });
        socket.addEventListener("message", (event) => {
          if (typeof event.data === "string") {
            wire.texts.push(JSON.parse(event.data));
          } else {
            const bytes = new DataView(event.data as ArrayBuffer);
            wire.binaries.push({ id: bytes.getUint32(0, true), length: bytes.byteLength - 4 });
          }
        });
        socket.addEventListener("open", () => open());
        socket.addEventListener("close", (event) => {
          wire.closed = event.reason;
          failed(new Error(`closed: ${event.reason}`));
        });
      }),
    url,
  );
}

const wire = (page: Page) =>
  page.evaluate(() => {
    const { texts, binaries, closed } = (window as unknown as { wire: Wire }).wire;
    return { texts, binaries, closed } as Wire;
  });

let nextId = 1;
/** Sends a request over the page's socket and waits for its answer. */
async function ask(page: Page, command: string, args: unknown = {}) {
  const id = nextId++;
  await page.evaluate(
    ([seq, name, body]) =>
      (window as unknown as { wire: { socket: WebSocket } }).wire.socket.send(
        JSON.stringify({ type: "request", id: seq, command: name, arguments: body }),
      ),
    [id, command, args] as const,
  );
  let answer: Wire["texts"][number] | undefined;
  await expect
    .poll(async () => {
      answer = (await wire(page)).texts.find((each) => each.type === "response" && each.id === id);
      return answer !== undefined;
    })
    .toBe(true);
  expect(answer?.success, JSON.stringify(answer)).toBe(true);
  return { id, body: answer?.body as Record<string, unknown> };
}

const stops = async (page: Page) =>
  (await wire(page)).texts.filter((each) => each.event === "stopped").length;

test("a remote session steps, reads values, streams bytes, and detaches when its page closes", async ({
  page,
}) => {
  const app = await quickApp();
  const program = await target();
  const { agent, machine, project } = await optedIn(page, app);
  try {
    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    expect(await tracer(program.pid ?? 0)).not.toBe("0");
    await page.goto(`${app.origin}/app`);
    await openSocket(page, `${app.origin.replace("http", "ws")}/api/debug/sessions/${session}/ws`);
    await expect.poll(async () => (await wire(page)).texts[0]?.type).toBe("hello");

    // Break where the program goes once it has its byte, then let it go.
    await ask(page, "setFunctionBreakpoints", { breakpoints: [{ name: "attach_breakpoint" }] });
    const before = await stops(page);
    await ask(page, "continue", { threadId: 0 });
    program.stdin.write("x");
    await expect.poll(() => stops(page)).toBeGreaterThan(before);
    const threads = (await ask(page, "threads")).body.threads as { id: number }[];
    const stack = (await ask(page, "stackTrace", { threadId: threads[0]?.id })).body
      .stackFrames as { id: number; name: string }[];
    expect(stack[0]?.name).toContain("attach_breakpoint");

    const value = (
      await ask(page, "evaluate", {
        expression: "attach_value",
        frameId: stack[0]?.id,
        context: "watch",
      })
    ).body;
    expect(String(value.result)).toMatch(/1234605616436508552|0x1122334455667788/u);

    // Bulk bytes come through the relay as binary frames carrying their request's id.
    expect(typeof value.memoryReference, JSON.stringify(value)).toBe("string");
    const memory = await ask(page, "readMemory", {
      memoryReference: value.memoryReference,
      count: 8,
    });
    await expect
      .poll(async () => (await wire(page)).binaries.find((each) => each.id === memory.id)?.length)
      .toBe(8);
    const drawn = await ask(page, "microscope/draw", {
      frameId: stack[0]?.id,
      expression: "attach_value",
      renderer: "bits",
    });
    await expect
      .poll(async () => (await wire(page)).binaries.some((each) => each.id === drawn.id))
      .toBe(true);

    const stepped = await stops(page);
    await ask(page, "next", { threadId: threads[0]?.id });
    await expect.poll(() => stops(page)).toBeGreaterThan(stepped);

    // A viewer's socket is refused what changes the program.
    // (Covered in the hub's own tests; here the page leaves, and microscope detaches.)
    await page.goto("about:blank");
    const exited = new Promise<number | null>((done) => {
      program.on("exit", (code) => done(code));
    });
    // Detached, not killed: the program returns from its breakpoint and exits normally.
    expect(await exited).toBe(23);

    const audit = (await (
      await page.request.get(`${app.origin}/api/debug/sessions?machine=${machine.id}`)
    ).json()) as { kind: string; detail: string }[];
    expect(audit.map((row) => row.kind)).toEqual(["end", "join", "start"]);
    expect(audit[0]?.detail).toBe("everyone left, so microscope detached");
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
    await app.stop();
  }
});

test("a remote session no one uses detaches and leaves the program running", async ({ page }) => {
  const app = await quickApp(3);
  const program = await target();
  const { agent, machine, project } = await optedIn(page, app);
  try {
    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    await page.goto(`${app.origin}/app`);
    await openSocket(page, `${app.origin.replace("http", "ws")}/api/debug/sessions/${session}/ws`);
    await expect
      .poll(async () => (await wire(page)).closed, { timeout: 10_000 })
      .toContain("no one sent a request");
    await expect.poll(() => tracer(program.pid ?? 0), { timeout: 10_000 }).toBe("0");
    expect(program.exitCode).toBeNull();
    expect(program.signalCode).toBeNull();
    program.stdin.write("x");
    expect(
      await new Promise((done) => {
        program.on("exit", done);
      }),
    ).toBe(23);
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
    await app.stop();
  }
});
