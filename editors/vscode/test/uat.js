"use strict";

const assert = require("assert");
const childProcess = require("child_process");
const fs = require("fs");
const path = require("path");
const vscode = require("vscode");

const root = process.env.MICROSCOPE_UAT_ROOT;
const record = process.env.MICROSCOPE_UAT_RECORD;
const fixture = (name) => path.join(root, "build/test-programs", name);
const source = (name) => path.join(root, "tests/fixtures/c", name);
const extension = () => require(path.join(root, "editors/vscode/extension.js"));
const TIMEOUT = 15000;

const transcripts = new Map();
let waiters = [];

vscode.debug.registerDebugAdapterTrackerFactory("microscope", {
  createDebugAdapterTracker(session) {
    const lines = [];

    let name =
      session.parentSession === undefined
        ? session.configuration.name
        : `${session.parentSession.configuration.name}.child`;
    while (transcripts.has(name)) {
      name = `${name}.restarted`;
    }
    transcripts.set(name, lines);
    const notify = (direction, packet) => {
      waiters = waiters.filter((waiter) => !waiter(session, packet, direction));
    };
    return {
      onWillReceiveMessage: (packet) => {
        lines.push(`<- ${JSON.stringify(packet)}`);
        notify("client", packet);
      },
      onDidSendMessage: (packet) => {
        lines.push(`-> ${JSON.stringify(packet)}`);
        notify("adapter", packet);
      },
      onError: (error) => lines.push(`!! ${error}`),
    };
  },
});

function message(description, predicate, from = "adapter") {
  return new Promise((resolve, reject) => {
    // sleep-ok: deadline
    const timer = setTimeout(
      () => reject(new Error(`timed out waiting for ${description}`)),
      TIMEOUT,
    );
    waiters.push((session, sent, direction) => {
      if (direction !== from || !predicate(session, sent)) {
        return false;
      }
      clearTimeout(timer);
      resolve({ session, message: sent });
      return true;
    });
  });
}

const event = (name, predicate = () => true) =>
  message(
    `a ${name} event`,
    (_, sent) => sent.type === "event" && sent.event === name && predicate(sent.body ?? {}),
  );

const response = (command, predicate = () => true) =>
  message(
    `a ${command} response`,
    (_, sent) => sent.type === "response" && sent.command === command && predicate(sent),
  );

const request = (command, predicate = () => true) =>
  message(
    `VS Code to send ${command}`,
    (_, sent) =>
      sent.type === "request" && sent.command === command && predicate(sent.arguments ?? {}),
    "client",
  );

function within(description, promise) {
  let timer;
  const timeout = new Promise((_, reject) => {
    // sleep-ok: deadline
    timer = setTimeout(() => reject(new Error(`timed out waiting for ${description}`)), TIMEOUT);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

function until(description, predicate) {
  return within(
    description,
    new Promise((resolve) => {
      // sleep-ok: poll
      const poll = () => (predicate() ? resolve() : setTimeout(poll, 20));
      poll();
    }),
  );
}

function terminated(name) {
  return within(
    "the session to end",
    new Promise((resolve) => {
      const listener = vscode.debug.onDidTerminateDebugSession((session) => {
        if (name === undefined || session.name === name) {
          listener.dispose();
          resolve(session);
        }
      });
    }),
  );
}

function save() {
  fs.mkdirSync(record, { recursive: true });
  for (const [name, lines] of transcripts) {
    const file = name.replaceAll(/[^A-Za-z0-9._-]+/gu, "-");
    fs.writeFileSync(path.join(record, `${file}.log`), `${lines.join("\n")}\n`);
  }
}

async function remove(breakpoint) {
  const command =
    breakpoint instanceof vscode.FunctionBreakpoint ? "setFunctionBreakpoints" : "setBreakpoints";
  const applied = response(command);
  vscode.debug.removeBreakpoints([breakpoint]);
  await applied;
}

let focused;

function focus() {
  return new Promise((resolve, reject) => {
    // sleep-ok: deadline
    const timer = setTimeout(
      () => reject(new Error("timed out waiting for a focused frame")),
      TIMEOUT,
    );
    const check = (item) => {
      if (
        !(item instanceof vscode.DebugStackFrame) ||
        `${item.session.id} ${item.frameId}` === focused
      ) {
        return false;
      }
      focused = `${item.session.id} ${item.frameId}`;
      clearTimeout(timer);
      resolve(item);
      return true;
    };
    if (check(vscode.debug.activeStackItem)) {
      return;
    }
    const listener = vscode.debug.onDidChangeActiveStackItem((item) => {
      if (check(item)) {
        listener.dispose();
      }
    });
  });
}

function lineOf(file, marker) {
  const index = fs
    .readFileSync(file, "utf8")
    .split("\n")
    .findIndex((line) => line.includes(marker));
  assert.notStrictEqual(index, -1, `${marker} in ${file}`);
  return index;
}

function sourceBreakpoint(file, marker, options = {}) {
  const location = new vscode.Location(
    vscode.Uri.file(file),
    new vscode.Position(lineOf(file, marker), 0),
  );
  return new vscode.SourceBreakpoint(
    location,
    true,
    options.condition,
    options.hitCondition,
    options.logMessage,
  );
}

const workspace = () => vscode.workspace.workspaceFolders[0];

async function createALaunchJson() {
  const folder = workspace().uri.fsPath;
  const program = path.join(folder, "main.c");
  const launchJson = path.join(folder, ".vscode", "launch.json");
  fs.writeFileSync(program, "int main(void) { return 0; }\n");
  try {
    await vscode.window.showTextDocument(vscode.Uri.file(program));
    await vscode.commands.executeCommand("workbench.action.debug.start");
    await until("launch.json", () => fs.existsSync(launchJson));

    const text = fs.readFileSync(launchJson, "utf8").replaceAll(/^\s*\/\/.*$/gmu, "");
    const { configurations } = JSON.parse(text);
    assert.deepStrictEqual(
      configurations.map(({ type, request: kind }) => ({ type, request: kind })),
      [{ type: "microscope", request: "launch" }],
    );
    assert.strictEqual(vscode.debug.activeDebugSession, undefined);
  } finally {
    await vscode.commands.executeCommand("workbench.action.closeAllEditors");
    fs.rmSync(path.join(folder, ".vscode"), { recursive: true, force: true });
    fs.rmSync(program, { force: true });
  }
}

const launchBasic = (name) => ({
  type: "microscope",
  request: "launch",
  name,
  program: fixture("basic"),
  cwd: root,
});

async function findTheAdapterFromTheSetting() {
  const folder = workspace();
  const wrapper = path.join(folder.uri.fsPath, "microscope-wrapper");
  const marker = `${wrapper}.used`;
  fs.writeFileSync(wrapper, `#!/bin/sh\ntouch '${marker}'\nexec microscope "$@"\n`, {
    mode: 0o755,
  });
  const settings = vscode.workspace.getConfiguration("microscope");
  try {
    await settings.update(
      "path",
      "${workspaceFolder}/missing-microscope",
      vscode.ConfigurationTarget.Global,
    );
    await assert.rejects(
      vscode.debug.startDebugging(folder, launchBasic("vscode-missing-adapter")),
      /Cannot find microscope at "\$\{workspaceFolder\}\/missing-microscope"/u,
    );
    await settings.update("path", 7, vscode.ConfigurationTarget.Global);
    await assert.rejects(
      vscode.debug.startDebugging(folder, launchBasic("vscode-invalid-adapter")),
      /Cannot find microscope at "7"/u,
    );

    await settings.update(
      "path",
      "${workspaceFolder}/microscope-wrapper",
      vscode.ConfigurationTarget.Global,
    );
    const exited = event("exited");
    const ended = terminated("vscode-setting");
    assert.ok(await vscode.debug.startDebugging(folder, launchBasic("vscode-setting")));
    assert.strictEqual((await exited).message.body.exitCode, 0);
    await ended;
    assert.ok(fs.existsSync(marker), "the session ran the configured adapter");
  } finally {
    await settings.update("path", undefined, vscode.ConfigurationTarget.Global);
    fs.rmSync(wrapper, { force: true });
    fs.rmSync(marker, { force: true });
  }
}

async function logTheProtocolToAFile() {
  const log = path.join(workspace().uri.fsPath, "microscope-dap.log");
  const settings = vscode.workspace.getConfiguration("microscope");
  try {
    await settings.update(
      "logFile",
      "${workspaceFolder}/microscope-dap.log",
      vscode.ConfigurationTarget.Global,
    );
    const exited = event("exited");
    const ended = terminated("vscode-log");
    assert.ok(
      await vscode.debug.startDebugging(workspace(), {
        type: "microscope",
        request: "launch",
        name: "vscode-log",
        program: fixture("basic"),
      }),
    );
    await exited;
    await ended;
    const text = fs.readFileSync(log, "utf8");
    assert.match(text, /"command":"initialize"/u);
    assert.match(text, /"event":"exited"/u);
  } finally {
    await settings.update("logFile", undefined, vscode.ConfigurationTarget.Global);
    fs.rmSync(log, { force: true });
  }
}

async function launchStepInspectAndRestart() {
  const breakpoint = sourceBreakpoint(source("basic.c"), "return microscope_value;");
  vscode.debug.addBreakpoints([breakpoint]);
  const stopped = event("stopped", (body) => body.reason === "breakpoint");
  assert.ok(
    await vscode.debug.startDebugging(undefined, {
      type: "microscope",
      request: "launch",
      name: "vscode-launch",
      program: fixture("basic"),
      cwd: root,
    }),
  );
  const { session, message: sent } = await stopped;
  const threadId = sent.body.threadId;

  await focus();
  let frame = await topFrame(session, threadId);
  assert.strictEqual(frame.name, "breakpoint_target");
  assert.strictEqual(frame.line, lineOf(source("basic.c"), "return microscope_value;") + 1);
  const value = await session.customRequest("evaluate", {
    expression: "microscope_value",
    frameId: frame.id,
    context: "watch",
  });
  assert.strictEqual(value.result, "1234605616436508552");

  let step = event("stopped", (body) => body.reason === "step");
  await vscode.commands.executeCommand("workbench.action.debug.stepOut");
  await step;
  await focus();
  frame = await topFrame(session, threadId);
  assert.strictEqual(frame.name, "main");
  step = event("stopped", (body) => body.reason === "step");
  await vscode.commands.executeCommand("workbench.action.debug.stepOver");
  await step;
  await focus();

  const disassembled = response(
    "disassemble",
    (reply) => reply.success && reply.body.instructions.length > 0,
  );
  await vscode.commands.executeCommand("debug.action.openDisassemblyView");
  await disassembled;

  const again = event("stopped", (body) => body.reason === "breakpoint");
  await vscode.commands.executeCommand("workbench.action.debug.restart");
  await again;
  await focus();

  await remove(breakpoint);
  const exited = event("exited");
  const ended = terminated();
  await vscode.commands.executeCommand("workbench.action.debug.continue");
  assert.strictEqual((await exited).message.body.exitCode, 0);
  await ended;
}

async function runInTheIntegratedTerminal() {
  const breakpoint = sourceBreakpoint(source("process-environment.c"), "if (fgets(line");
  vscode.debug.addBreakpoints([breakpoint]);
  const stopped = event("stopped", (body) => body.reason === "breakpoint");
  const process = event("process");
  assert.ok(
    await vscode.debug.startDebugging(undefined, {
      type: "microscope",
      request: "launch",
      name: "vscode-terminal",
      program: fixture("process-environment"),
      args: ["one"],
      console: "integratedTerminal",
      cwd: root,
    }),
  );
  await stopped;
  await focus();
  assert.strictEqual((await process).message.body.startMethod, "launch");
  const terminal = vscode.window.terminals.find((candidate) =>
    candidate.name.includes("process-environment"),
  );
  assert.ok(
    terminal,
    `a terminal among ${vscode.window.terminals.map((candidate) => candidate.name)}`,
  );
  await remove(breakpoint);
  const exited = event("exited");
  const ended = terminated();
  await vscode.commands.executeCommand("workbench.action.debug.continue");

  terminal.sendText("typed");
  assert.strictEqual((await exited).message.body.exitCode, 2);
  await ended;
  terminal.dispose();
}

async function attachTarget() {
  const target = childProcess.spawn(fixture("attach"), [], { stdio: ["pipe", "pipe", "inherit"] });
  const exit = new Promise((resolve) => {
    target.once("exit", resolve);
  });
  await new Promise((resolve, reject) => {
    target.stdout.once("data", (data) =>
      String(data).startsWith("READY") ? resolve() : reject(new Error(`readiness ${data}`)),
    );
    target.once("error", reject);
  });
  return { target, exit };
}

async function pickAProcess() {
  const { target, exit } = await attachTarget();
  try {
    const { processes } = extension();
    const listed = processes();
    assert.deepStrictEqual(
      listed
        .filter((entry) => entry.pid === target.pid)
        .map(({ name, commandLine, executable }) => ({ name, commandLine, executable })),
      [{ name: "attach", commandLine: fixture("attach"), executable: fixture("attach") }],
    );
    assert.ok(
      !listed.some((entry) => entry.pid === process.pid),
      "the extension host is not listed",
    );

    const attached = event("process");
    const started = vscode.debug.startDebugging(undefined, {
      type: "microscope",
      request: "attach",
      name: "vscode-pick",
      program: fixture("attach"),
      pid: "${command:pickProcess}",
    });
    let settled = false;
    started.then(
      // oxlint-disable-next-line promise/always-return -- the callbacks only note that it settled
      () => {
        settled = true;
      },
      () => {
        settled = true;
      },
    );

    await until("the picker to be accepted", () => {
      if (!settled) {
        vscode.commands.executeCommand("workbench.action.acceptSelectedQuickOpenItem");
      }
      return settled;
    });
    assert.ok(await started);
    const { session, message: sent } = await attached;
    assert.strictEqual(sent.body.systemProcessId, target.pid);
    const ended = terminated();
    await vscode.debug.stopDebugging(session);
    await ended;
  } finally {
    target.kill();
    await exit;
  }
}

async function refuseBadConfigurationsAndOfferPrograms() {
  for (const [name, configuration, reason] of [
    [
      "vscode-no-program",
      { request: "launch", program: fixture("no-such-program") },
      /failed to load .*no-such-program/u,
    ],
    [
      "vscode-bad-arguments",
      { request: "launch", program: fixture("basic"), args: "one" },
      /invalid launch configuration at args/u,
    ],
    ["vscode-no-process", { request: "attach", pid: 999999999 }, /process 999999999/u],
    ["vscode-no-core", { request: "attach", coreFile: fixture("no-such.core") }, /no-such\.core/u],
  ]) {
    const refused = response(configuration.request, (reply) => !reply.success);
    const disconnected = request("disconnect");
    const started = vscode.debug.startDebugging(undefined, {
      type: "microscope",
      name,
      ...configuration,
    });
    assert.match((await refused).message.message, reason, name);

    await assert.rejects(
      within("the refusal to be shown", started),
      (error) => /refused to show dialog/u.test(error.message) && reason.test(error.message),
    );
    await disconnected;
    assert.strictEqual(vscode.debug.activeDebugSession, undefined, name);
  }

  const folder = workspace().uri.fsPath;
  const build = path.join(folder, "build");
  fs.mkdirSync(path.join(build, "deps"), { recursive: true });
  try {
    fs.copyFileSync(fixture("basic"), path.join(build, "basic"));
    fs.chmodSync(path.join(build, "basic"), 0o755);

    fs.copyFileSync(fixture("libglobals.so"), path.join(build, "libglobals.so"));
    fs.chmodSync(path.join(build, "libglobals.so"), 0o755);
    fs.copyFileSync(fixture("basic"), path.join(build, "deps", "basic-test"));
    fs.chmodSync(path.join(build, "deps", "basic-test"), 0o755);
    fs.writeFileSync(path.join(build, "script"), "#!/bin/sh\n", { mode: 0o755 });
    const offered = extension().provideDebugConfigurations(workspace());
    assert.deepStrictEqual(
      offered.map((configuration) => configuration.program),
      ["${workspaceFolder}/build/basic"],
    );
    const exited = event("exited");
    const ended = terminated(offered[0].name);
    assert.ok(await vscode.debug.startDebugging(workspace(), offered[0]));
    assert.strictEqual((await exited).message.body.exitCode, 0);
    await ended;
  } finally {
    fs.rmSync(build, { recursive: true, force: true });
  }
}

exports.run = async function run() {
  const only = process.env.MICROSCOPE_UAT_ONLY?.split(",");
  try {
    for (const scenario of [
      createALaunchJson,
      findTheAdapterFromTheSetting,
      logTheProtocolToAFile,
      launchStepInspectAndRestart,
      runInTheIntegratedTerminal,
      pickAProcess,
      refuseBadConfigurationsAndOfferPrograms,
    ].filter((candidate) => only === undefined || only.includes(candidate.name))) {
      console.log(`uat: ${scenario.name}`);
      await scenario();
      console.log(`uat: ${scenario.name} passed`);
    }
  } finally {
    save();
  }
};
