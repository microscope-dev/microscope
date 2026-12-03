import { type ChildProcessByStdio, spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

import type { Browser, Page } from "@playwright/test";

import { type AuthApp, expect, test } from "./accounts";
import { fleetOfOne, runAgent } from "./agents";
import { fixture } from "./drawings";
import { watchErrors } from "./health";
import { join, projectByApi, someoneElse } from "./orgs";
import {
  expectAccessible,
  expectNoHorizontalOverflow,
  skipServices,
  unique,
  VIEWPORTS,
} from "./support";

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
/** Sends a request over the page's socket and waits for its answer, which may be a refusal. */
async function request(page: Page, command: string, args: unknown = {}) {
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
  return { id, answer: answer as Wire["texts"][number] & { message?: string } };
}

/** Sends a request over the page's socket and waits for its successful answer. */
async function ask(page: Page, command: string, args: unknown = {}) {
  const { id, answer } = await request(page, command, args);
  expect(answer.success, JSON.stringify(answer)).toBe(true);
  return { id, body: answer.body as Record<string, unknown> };
}

const stops = async (page: Page) =>
  (await wire(page)).texts.filter((each) => each.event === "stopped").length;

test("a remote session steps, reads values, streams bytes, and detaches when its page closes", async ({
  page,
  auth,
}) => {
  const app = auth;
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

    // The page leaves, and microscope detaches.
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
  }
});

test("a remote session no one uses detaches and leaves the program running", async ({
  page,
  auth,
}) => {
  // The worker's services detaches after 8 idle seconds.
  test.setTimeout(30_000);
  const app = auth;
  const program = await target();
  const { agent, machine, project } = await optedIn(page, app);
  try {
    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    await page.goto(`${app.origin}/app`);
    await openSocket(page, `${app.origin.replace("http", "ws")}/api/debug/sessions/${session}/ws`);
    await expect
      .poll(async () => (await wire(page)).closed, { timeout: 15_000 })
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
  }
});

const toolbar = (page: Page) => page.getByRole("toolbar", { name: "Run controls" });
const runButton = (page: Page, name: string) =>
  toolbar(page).getByRole("button", { name, exact: true });
const banner = (page: Page) => page.getByRole("region", { name: "Remote session" });
const stackList = (page: Page) => page.getByRole("list", { name: "Call stack" });

/** Starts a session from the machine page, as a person would, and returns its page URL. */
async function startFromMachinePage(page: Page, app: AuthApp, machine: number, pid: number) {
  await page.goto(`${app.origin}/app/machines/${machine}`);
  const section = page.getByRole("region", { name: "Remote debugging" });
  await section.getByRole("textbox", { name: "Process id" }).fill(String(pid));
  await section.getByRole("button", { name: "Start remote debug" }).click();
  await expect(page).toHaveURL(/\/app\/debug\/s\/\d+$/u, { timeout: 15_000 });
  return page.url();
}

/** A second person in the org, with the org's base access: read. */
async function reader(browser: Browser, page: Page, app: AuthApp, org: number) {
  const other = await someoneElse(browser, app);
  await join(page, other.page, app, org, other.who.username);
  return other;
}

test("start from the machine page, break, read a value, share it view only, and detach", async ({
  page,
  browser,
  auth,
}) => {
  test.setTimeout(60_000);
  const app = auth;
  const program = await target();
  const pid = program.pid ?? 0;
  const { agent, machine, org } = await optedIn(page, app);
  try {
    const url = await startFromMachinePage(page, app, machine.id, pid);
    await expect(banner(page)).toContainText(machine.hostname);
    await expect(banner(page)).toContainText(String(pid));
    await expect(banner(page).getByTestId("remote-rtt")).toContainText(/Round trip \d+ ms/u);
    await expect(page.locator("main output").first()).toContainText("Stopped");

    await page.getByRole("tab", { name: "Breakpoints" }).click();
    const fn = page.getByRole("textbox", { name: "Function to break in" });
    await fn.fill("attach_breakpoint");
    await fn.press("Enter");
    await expect(page.getByRole("list", { name: "Breakpoints" })).toContainText(
      "attach_breakpoint()",
    );
    // The agent refuses console commands, so the console offers expressions only.
    const consoleInput = page.getByRole("combobox", { name: "Console input" });
    await expect(consoleInput).toHaveAttribute("placeholder", "Expression");
    await expect(page.getByRole("log", { name: "Console output" })).toHaveText(
      "Type an expression. Tab completes.",
    );
    // Remote programs are not ours to restart or end.
    await expect(runButton(page, "Restart")).toBeDisabled();
    await expect(runButton(page, "Stop")).toBeDisabled();
    await runButton(page, "Continue").click();
    await expect(page.locator("main output").first()).toContainText("Running");
    program.stdin.write("x");
    await expect(stackList(page).getByRole("button").first()).toContainText("attach_breakpoint", {
      timeout: 15_000,
    });
    // Source files stay on the machine; the pane says so instead of failing to fetch them.
    await page.getByRole("tab", { name: "Source", exact: true }).click();
    await expect(page.getByText("stays on the remote machine")).toBeVisible();

    await page.getByRole("tab", { name: "Watch", exact: true }).click();
    const add = page.getByRole("textbox", { name: "Watch expression" });
    await add.fill("attach_value");
    await add.press("Enter");
    await expect(page.getByRole("group", { name: "Watch" })).toContainText(
      /1234605616436508552|0x1122334455667788/u,
    );
    await expectAccessible(page);

    // Someone else in the org opens the same address and only watches.
    const other = await reader(browser, page, app, org);
    try {
      await other.page.goto(url);
      await expect(other.page.getByText("View only", { exact: true })).toBeVisible();
      await expect(banner(other.page)).toContainText(machine.hostname);
      await expect(banner(other.page).getByRole("button", { name: "Detach" })).toHaveCount(0);
      await expect(stackList(other.page).getByRole("button").first()).toContainText(
        "attach_breakpoint",
      );
      await expect(runButton(other.page, "Continue")).toBeDisabled();
      await expect(page.locator("main output").first()).toContainText("2 people watching");
      // Services refuses their detach as well.
      const id = /\/(\d+)$/u.exec(url)?.[1];
      const refused = await other.page.request.post(`${app.origin}/api/debug/sessions/${id}/end`);
      expect(refused.status()).toBe(403);

      const exited = new Promise<number | null>((done) => {
        program.on("exit", done);
      });
      await banner(page).getByRole("button", { name: "Detach" }).click();
      // Detached, not killed: the program returns from its breakpoint and exits normally.
      expect(await exited).toBe(23);
      await expect(page.getByRole("alert").first()).toContainText("The remote session ended");
      await expect(consoleInput).toHaveAttribute("placeholder", "The session has ended");
      await expect(other.page.getByRole("alert").first()).toContainText("The remote session ended");

      // Opened later, the address says the session is over.
      await other.page.goto(url);
      await expect(other.page.getByText("This debug session has ended")).toBeVisible();
      await expectAccessible(other.page);
    } finally {
      await other.close();
    }

    const audit = (await (
      await page.request.get(`${app.origin}/api/debug/sessions?machine=${machine.id}`)
    ).json()) as { kind: string; role: string | null }[];
    expect(audit.map((row) => row.kind)).toEqual(["end", "join", "join", "start"]);
    expect(audit[1]?.role).toBe("view");
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
  }
});

test("someone without access to the project is refused", async ({ page, browser, auth }) => {
  const app = auth;
  const program = await target();
  const { agent, machine, project } = await optedIn(page, app);
  const stranger = await someoneElse(browser, app);
  try {
    const refused = await stranger.page.request.post(`${app.origin}/api/debug/sessions`, {
      data: { machine: machine.id, project, pid: program.pid },
    });
    expect(refused.status()).toBe(404);

    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    await stranger.page.goto(`${app.origin}/app/debug/s/${session}`);
    await expect(stranger.page.getByText("Could not open this debug session")).toBeVisible();
    await expect(stranger.page.getByText("No such debug session.")).toBeVisible();
    await expect(banner(stranger.page)).toHaveCount(0);
    // The start page offers them no machine.
    await stranger.page.goto(`${app.origin}/app/debug/start`);
    await expect(stranger.page.getByText("No machine is ready for remote debugging")).toBeVisible();
  } finally {
    await stranger.close();
    program.kill("SIGKILL");
    await agent.stop();
  }
});

test("the start page lists ready machines, and an agent going away ends the session", async ({
  page,
  auth,
}) => {
  const app = auth;
  const program = await target();
  const pid = program.pid ?? 0;
  const { agent, machine } = await optedIn(page, app);
  let stopped = false;
  try {
    // Projects that fail to load say so, rather than that the person may not write to any.
    await page.route("**/api/projects", (route) => route.fulfill({ status: 500, json: {} }));
    await page.goto(`${app.origin}/app/debug/start`);
    const form = page.getByRole("form", { name: "Start remote debug" });
    await expect(form.getByRole("alert")).toContainText("Could not load your projects");
    await page.unroute("**/api/projects");
    await page.reload();
    await expect(page.getByRole("main")).toContainText(`On ${machine.hostname}`);
    await form.getByRole("textbox", { name: "Process id" }).fill(String(pid));
    await expectAccessible(page);
    await form.getByRole("button", { name: "Start remote debug" }).click();
    await expect(page).toHaveURL(/\/app\/debug\/s\/\d+$/u, { timeout: 15_000 });
    await expect(banner(page)).toContainText(machine.hostname);
    await expect(page.locator("main output").first()).toContainText("Stopped");

    await agent.stop();
    stopped = true;
    await expect(page.getByRole("alert").first()).toContainText(
      "The remote session ended: the machine stopped answering",
      { timeout: 15_000 },
    );
    await expect(banner(page).getByRole("button", { name: "Detach" })).toHaveCount(0);
    await page
      .getByRole("group", { name: "Workspace menus" })
      .getByRole("button", { name: "Debug", exact: true })
      .click();
    await expect(page.getByRole("menuitem", { name: "Detach" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await page.keyboard.press("Escape");
    // The agent let go on its way out; the program still runs.
    expect(await tracer(pid)).toBe("0");
    expect(program.exitCode).toBeNull();
    program.stdin.write("x");
    expect(
      await new Promise((done) => {
        program.on("exit", done);
      }),
    ).toBe(23);
  } finally {
    program.kill("SIGKILL");
    if (!stopped) {
      await agent.stop();
    }
  }
});

test("a viewer's socket cannot change the program, and the console runs no commands", async ({
  page,
  browser,
  auth,
}) => {
  const app = auth;
  const program = await target();
  const { agent, machine, org, project } = await optedIn(page, app);
  const other = await reader(browser, page, app, org);
  try {
    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    const socket = `${app.origin.replace("http", "ws")}/api/debug/sessions/${session}/ws`;
    await page.goto(`${app.origin}/app`);
    await openSocket(page, socket);
    await other.page.goto(`${app.origin}/app`);
    await openSocket(other.page, socket);
    await expect.poll(async () => (await wire(other.page)).texts[0]?.type).toBe("hello");
    const threads = (await ask(page, "threads")).body.threads as { id: number }[];
    const threadId = threads[0]?.id;
    const frameId = (
      (await ask(page, "stackTrace", { threadId })).body.stackFrames as { id: number }[]
    )[0]?.id;

    // Sent straight down the relay, past the page's disabled buttons.
    for (const [command, args] of [
      ["continue", { threadId }],
      ["next", { threadId }],
      ["setVariable", { variablesReference: 1, name: "x", value: "1" }],
      ["writeMemory", { memoryReference: "0x1000", data: "AA==" }],
      ["evaluate", { expression: "attach_value = 0", frameId, context: "repl" }],
      ["terminate", {}],
    ] as const) {
      const { answer } = await request(other.page, command, args);
      expect(answer.success, command).toBe(false);
      // terminate is refused to everyone on a remote session, before the role is checked.
      expect(answer.message, command).toMatch(/a (viewer|remote session) cannot send/u);
    }

    // Even the controller's console takes expressions only: commands would read and write the
    // machine's files.
    const written = `/tmp/${unique("e10-")}`;
    for (const line of [`save breakpoints ${written}`, "views load /etc/hostname", "list main"]) {
      const { answer } = await request(page, "evaluate", {
        expression: line,
        frameId,
        context: "repl",
      });
      expect(answer.success, line).toBe(false);
      expect(answer.message, line).toContain("runs expressions only");
    }
    await expect(readFile(written)).rejects.toThrow("ENOENT");
    // Expressions still work.
    const value = (
      await ask(page, "evaluate", { expression: "attach_value", frameId, context: "repl" })
    ).body;
    expect(String(value.result)).toMatch(/1234605616436508552|0x1122334455667788/u);

    // Still attached and stopped where it was.
    expect(await tracer(program.pid ?? 0)).not.toBe("0");
    expect((await wire(other.page)).texts.some((each) => each.event === "continued")).toBe(false);
  } finally {
    await other.close();
    program.kill("SIGKILL");
    await agent.stop();
  }
});

test("following a link to another remote session opens that session", async ({ page, auth }) => {
  const app = auth;
  const first = await target();
  const second = await target();
  const one = await optedIn(page, app);
  // A second machine in the same org, so the same person may start on both.
  const other = await runAgent(one.key.enroll, {
    MICROSCOPE_DEBUG_ALLOW: "true",
    MICROSCOPE_NODE_NAME: unique("node-"),
  });
  try {
    let two: number | undefined;
    await expect
      .poll(async () => {
        const ready = (await (
          await page.request.get(`${app.origin}/api/debug/machines`)
        ).json()) as { id: number }[];
        two = ready.find((each) => each.id !== one.machine.id)?.id;
        return two !== undefined;
      })
      .toBe(true);
    const a = await startByApi(page, app, one.machine.id, one.project, first.pid ?? 0);
    const b = await startByApi(page, app, two ?? 0, one.project, second.pid ?? 0);
    await page.goto(`${app.origin}/app/debug/s/${a}`);
    await expect(banner(page)).toContainText(String(first.pid));
    // A link inside the app, so the router moves without loading the page again.
    await page.evaluate((path) => {
      history.pushState(null, "", path);
      dispatchEvent(new PopStateEvent("popstate"));
    }, `/app/debug/s/${b}`);
    await expect(banner(page)).toContainText(String(second.pid));
    await expect(banner(page)).not.toContainText(String(first.pid));
    await expect(page.locator("main output").first()).toContainText("Stopped");
  } finally {
    first.kill("SIGKILL");
    second.kill("SIGKILL");
    await other.stop();
    await one.agent.stop();
  }
});

test("the remote workspace fits a phone", async ({ page, auth }) => {
  const app = auth;
  const program = await target();
  const { agent, machine, project } = await optedIn(page, app);
  try {
    const session = await startByApi(page, app, machine.id, project, program.pid ?? 0);
    for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.phone]) {
      await page.setViewportSize(viewport);
      await page.goto(`${app.origin}/app/machines/${machine.id}`);
      await expect(page.getByRole("region", { name: "Remote debugging" })).toContainText("Ready:");
      await expectNoHorizontalOverflow(page);
      await page.goto(`${app.origin}/app/debug/s/${session}`);
      await expect(banner(page).getByRole("button", { name: "Detach" })).toBeVisible();
      await expectNoHorizontalOverflow(page);
      await expectAccessible(page);
    }
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
  }
});

test("a relay socket that drops mid-session reconnects to the same session", async ({
  page,
  auth,
}) => {
  const errors = await watchErrors(page);
  const program = await target();
  const { agent, machine, project } = await optedIn(page, auth);
  let cut: () => Promise<void> = () => Promise.resolve();
  let sockets = 0;
  // Stands between the page and services, so the test can drop the socket as a network would.
  await page.routeWebSocket("**/api/debug/sessions/*/ws", (socket) => {
    sockets += 1;
    const server = socket.connectToServer();
    cut = () => server.close();
  });
  try {
    const session = await startByApi(page, auth, machine.id, project, program.pid ?? 0);
    await page.goto(`${auth.origin}/app/debug/s/${session}`);
    await expect(page.locator("main output").first()).toContainText("Stopped");

    await expect(stackList(page)).toContainText("main");

    await cut();
    await expect.poll(() => sockets).toBe(2);
    await expect(page.locator("main output").first()).toContainText("Stopped");
    await expect(banner(page).getByRole("button", { name: "Detach" })).toBeVisible();
    // Still attached: it steps on from where it stopped.
    await page.getByRole("toolbar", { name: "Run controls" }).getByLabel("By instruction").check();
    await page.getByRole("tab", { name: "Stops", exact: true }).click();
    const history = page.getByRole("list", { name: "Stop history" }).getByRole("listitem");
    const before = await history.count();
    // The program waits in read() for its byte, so the step lands once it has one.
    await page.keyboard.press("F10");
    program.stdin.write("x");
    await expect(history).toHaveCount(before + 1);
    expect(await tracer(program.pid ?? 0)).not.toBe("0");
    expect(errors()).toEqual([]);
  } finally {
    program.kill("SIGKILL");
    await agent.stop();
  }
});
