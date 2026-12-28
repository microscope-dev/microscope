// @ts-check

"use strict";

const assert = require("node:assert/strict");
const childProcess = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");
const vscode = require("vscode");

const LANGUAGES = [
  "c",
  "cpp",
  "rust",
  "go",
  "zig",
  "python",
  "javascript",
  "typescript",
  "javascriptreact",
  "typescriptreact",
];

const sessions = new Set();

/** @param {vscode.ExtensionContext} context */
function activate(context) {
  const languages = LANGUAGES.map((language) => ({ language }));
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterDescriptorFactory("microscope", {
      createDebugAdapterDescriptor,
    }),
    vscode.debug.registerDebugConfigurationProvider("microscope", { resolveDebugConfiguration }),
    vscode.debug.registerDebugConfigurationProvider(
      "microscope",
      { provideDebugConfigurations },
      vscode.DebugConfigurationProviderTriggerKind.Dynamic,
    ),
    vscode.commands.registerCommand("microscope.pickProcess", pickProcess),
    vscode.commands.registerCommand("microscope.toggleHexadecimal", toggleHexadecimal),
    vscode.languages.registerEvaluatableExpressionProvider(languages, {
      provideEvaluatableExpression,
    }),
    vscode.languages.registerInlineValuesProvider(languages, { provideInlineValues }),
    vscode.debug.onDidStartDebugSession((session) => {
      if (session.type === "microscope") {
        sessions.add(session);
        if (hexadecimal()) {
          sendValueFormat(session);
        }
      }
    }),
    vscode.debug.onDidTerminateDebugSession((session) => sessions.delete(session)),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration("microscope.hexadecimal")) {
        updateHexadecimal();
      }
    }),
  );
  updateHexadecimal();
}

/** @param {vscode.DebugSession} session */
function createDebugAdapterDescriptor(session) {
  // oxlint-disable-next-line no-underscore-dangle -- the name microscope gives a child session's configuration
  const member = session.configuration.__microscopeMember;
  if (member !== undefined) {
    return new vscode.DebugAdapterNamedPipeServer(member.socket);
  }
  const folder = session.workspaceFolder;
  const settings = vscode.workspace.getConfiguration("microscope", folder);
  const setting = settings.get("path", "microscope");
  const command =
    typeof setting === "string" ? findExecutable(setting, folder?.uri.fsPath) : undefined;
  if (command === undefined) {
    throw new Error(
      `Cannot find microscope at "${setting}". Install microscope on PATH or set microscope.path.`,
    );
  }
  const args = ["dap"];
  const log = settings.get("logFile", "");
  if (log) {
    args.push("--log", expandPath(log, folder?.uri.fsPath));
  }
  return new vscode.DebugAdapterExecutable(command, args);
}

/**
 * Expands ${workspaceFolder} and ${userHome} in a setting's path, and
 * resolves a relative path against the workspace folder.
 *
 * @param {string} setting
 * @param {string | undefined} workspaceFolder
 */
function expandPath(setting, workspaceFolder) {
  const expanded = setting
    .replaceAll("${workspaceFolder}", workspaceFolder ?? "")
    .replaceAll("${userHome}", os.homedir());
  return path.resolve(workspaceFolder ?? process.cwd(), expanded);
}

/**
 * Resolves the microscope.path setting to an executable file: a name searched
 * for on PATH, or a path that may start with ${workspaceFolder} or ${userHome}.
 * Relative paths start at the workspace folder.
 *
 * @param {string} setting
 * @param {string | undefined} workspaceFolder
 * @returns {string | undefined}
 */
function findExecutable(setting, workspaceFolder) {
  if (setting.includes("${workspaceFolder}") && workspaceFolder === undefined) {
    return;
  }
  const candidates = setting.includes("/")
    ? [expandPath(setting, workspaceFolder)]
    : (process.env.PATH ?? "")
        .split(path.delimiter)
        .filter(Boolean)
        .map((directory) => path.join(directory, setting));
  return candidates.find((candidate) => isExecutableFile(candidate));
}

/** @param {string} file */
function isExecutableFile(file) {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

/**
 * Pressing F5 without a launch.json passes an empty configuration; returning
 * null asks VS Code to create launch.json from the initial configurations.
 *
 * @param {vscode.WorkspaceFolder | undefined} folder
 * @param {vscode.DebugConfiguration} configuration
 */
function resolveDebugConfiguration(folder, configuration) {
  if (configuration.request !== undefined) {
    return configuration;
  }
  if (folder === undefined) {
    vscode.window.showErrorMessage("Open a folder to create a launch.json for microscope.");
    return;
  }
  return null;
}

const SKIPPED_DIRECTORIES = new Set([
  "node_modules",
  "deps",
  "build-script-build",
  "incremental",
  ".fingerprint",
]);

const PROGRAM_SEARCH = { depth: 4, entries: 5000, programs: 50 };

/**
 * Offers a launch configuration for each program built in the folder, in
 * the Run and Debug view's list of dynamic configurations.
 *
 * @param {vscode.WorkspaceFolder | undefined} folder
 */
function provideDebugConfigurations(folder) {
  if (folder === undefined) {
    return [];
  }
  return programs(folder.uri.fsPath).map((program) => {
    const relative = path.relative(folder.uri.fsPath, program);
    assert.ok(
      relative !== "" && !relative.startsWith(".."),
      "program found outside the workspace folder",
    );
    return {
      type: "microscope",
      request: "launch",
      name: `microscope: ${relative}`,
      program: `\${workspaceFolder}/${relative}`,
      cwd: "${workspaceFolder}",
    };
  });
}

/**
 * The native executables under a directory, nearest first: executable files
 * that are programs rather than shared libraries, outside hidden and
 * dependency directories, within a bounded search.
 *
 * @param {string} root
 * @returns {string[]}
 */
function programs(root) {
  const found = [];
  let entries = 0;
  let level = [root];
  for (let depth = 0; depth <= PROGRAM_SEARCH.depth && level.length > 0; depth++) {
    const next = [];
    for (const directory of level) {
      let children;
      try {
        children = fs
          .readdirSync(directory, { withFileTypes: true })
          .toSorted((first, second) => first.name.localeCompare(second.name));
      } catch {
        continue;
      }
      for (const child of children) {
        if (++entries > PROGRAM_SEARCH.entries || found.length >= PROGRAM_SEARCH.programs) {
          assert.ok(
            found.length <= PROGRAM_SEARCH.programs,
            `found ${found.length} programs, over the limit`,
          );
          return found;
        }
        const file = path.join(directory, child.name);
        if (child.name.startsWith(".")) {
          continue;
        } else if (child.isDirectory() && !SKIPPED_DIRECTORIES.has(child.name)) {
          next.push(file);
        } else if (child.isFile() && isExecutableFile(file) && isProgram(file)) {
          found.push(file);
        }
      }
    }
    level = next;
  }
  assert.ok(
    found.length <= PROGRAM_SEARCH.programs,
    `found ${found.length} programs, over the limit`,
  );
  assert.ok(entries <= PROGRAM_SEARCH.entries, `searched ${entries} entries, over the limit`);
  return found;
}

const ELF_MAGIC_BE = 0x7f454c46;
const MACHO_MAGIC_64 = 0xfeedfacf;
const MACHO_FAT_MAGIC_BE = 0xcafebabe;
const MACHO_FAT_MAGIC_64_BE = 0xcafebabf;
const MACHO_CPU_TYPE_ARM64 = 0x0100000c;
const MACHO_MH_EXECUTE = 2;
const MAX_FAT_ARCHS = 16;

/**
 * Whether a file is an x86-64 ELF executable or an arm64 Mach-O executable
 * (single-architecture or universal binary).
 *
 * @param {string} file
 */
function isProgram(file) {
  let descriptor;
  try {
    descriptor = fs.openSync(file, "r");
    const header = Buffer.alloc(64);
    const bytesRead = fs.readSync(descriptor, header, 0, 64, 0);
    if (bytesRead >= 64 && header.readUInt32BE(0) === ELF_MAGIC_BE) {
      return isElfProgram(descriptor, header);
    }
    if (bytesRead >= 16) {
      return isMachOProgram(descriptor, header);
    }
    return false;
  } catch {
    return false;
  } finally {
    if (descriptor !== undefined) {
      fs.closeSync(descriptor);
    }
  }
}

/**
 * @param {number} descriptor
 * @param {Buffer} header
 */
function isElfProgram(descriptor, header) {
  if (header[4] !== 2 || header[5] !== 1 || header.readUInt16LE(18) !== 62) {
    return false;
  }
  const type = header.readUInt16LE(16);
  if (type === 2) {
    return true;
  }
  if (type !== 3) {
    return false;
  }
  const offset = Number(header.readBigUInt64LE(32));
  const size = header.readUInt16LE(54);
  const count = header.readUInt16LE(56);
  if (size < 4 || count > 256) {
    return false;
  }
  const headers = Buffer.alloc(size * count);
  if (fs.readSync(descriptor, headers, 0, headers.length, offset) < headers.length) {
    return false;
  }
  for (let index = 0; index < count; index++) {
    if (headers.readUInt32LE(index * size) === 3) {
      return true;
    }
  }
  return false;
}

/** @param {Buffer} header */
function isMachOArm64ExecuteHeader(header) {
  if (header.readUInt32LE(0) === MACHO_MAGIC_64) {
    return (
      header.readUInt32LE(4) === MACHO_CPU_TYPE_ARM64 &&
      header.readUInt32LE(12) === MACHO_MH_EXECUTE
    );
  }
  if (header.readUInt32BE(0) === MACHO_MAGIC_64) {
    return (
      header.readUInt32BE(4) === MACHO_CPU_TYPE_ARM64 &&
      header.readUInt32BE(12) === MACHO_MH_EXECUTE
    );
  }
  return false;
}

/**
 * @param {number} descriptor
 * @param {Buffer} header
 */
function isMachOProgram(descriptor, header) {
  if (header.readUInt32LE(0) === MACHO_MAGIC_64 || header.readUInt32BE(0) === MACHO_MAGIC_64) {
    return isMachOArm64ExecuteHeader(header);
  }
  const fatMagic = header.readUInt32BE(0);
  if (fatMagic !== MACHO_FAT_MAGIC_BE && fatMagic !== MACHO_FAT_MAGIC_64_BE) {
    return false;
  }
  const count = header.readUInt32BE(4);
  if (count === 0 || count > MAX_FAT_ARCHS) {
    return false;
  }
  const entrySize = fatMagic === MACHO_FAT_MAGIC_64_BE ? 32 : 20;
  const table = Buffer.alloc(count * entrySize);
  if (fs.readSync(descriptor, table, 0, table.length, 8) < table.length) {
    return false;
  }
  const slice = Buffer.alloc(16);
  for (let index = 0; index < count; index++) {
    const base = index * entrySize;
    if (table.readUInt32BE(base) !== MACHO_CPU_TYPE_ARM64) {
      continue;
    }
    const offset =
      fatMagic === MACHO_FAT_MAGIC_64_BE
        ? Number(table.readBigUInt64BE(base + 8))
        : table.readUInt32BE(base + 8);
    if (
      fs.readSync(descriptor, slice, 0, slice.length, offset) === slice.length &&
      isMachOArm64ExecuteHeader(slice)
    ) {
      return true;
    }
  }
  return false;
}

/**
 * Lists the user's processes, newest first, for ${command:pickProcess}: only
 * those running the configuration's program, when it names one. Returns the
 * chosen process id, or undefined when the pick is dismissed, which cancels
 * the debug session.
 *
 * @param {vscode.DebugConfiguration | undefined} configuration
 */
async function pickProcess(configuration) {
  const program =
    typeof configuration?.program === "string" ? realPath(configuration.program) : undefined;
  const items = processes()
    .filter((entry) => program === undefined || entry.executable === program)
    .map((entry) => ({
      label: entry.name,
      description: String(entry.pid),
      detail: entry.commandLine,
      pid: entry.pid,
    }));
  const picked = await vscode.window.showQuickPick(items, {
    title: program === undefined ? "Attach to a process" : `Attach to a process running ${program}`,
    placeHolder: "Filter by name, process ID, or command line",
    matchOnDescription: true,
    matchOnDetail: true,
  });
  return picked === undefined ? undefined : String(picked.pid);
}

/** @param {string} file */
function realPath(file) {
  try {
    return fs.realpathSync(file);
  } catch {
    return file;
  }
}

/**
 * The processes the current user owns, except this extension host, which
 * stopping would hang, newest first.
 *
 * @returns {{ pid: number, name: string, commandLine: string, executable?: string, started: number }[]}
 */
function processes() {
  const uid = process.getuid?.();
  return fs.existsSync("/proc") ? procProcesses(uid) : psProcesses(uid);
}

/**
 * @param {number | undefined} uid
 * @returns {{ pid: number, name: string, commandLine: string, executable?: string, started: number }[]}
 */
function procProcesses(uid) {
  const found = [];
  for (const entry of fs.readdirSync("/proc")) {
    const pid = Number(entry);
    if (!Number.isInteger(pid) || pid === process.pid) {
      continue;
    }
    try {
      const directory = `/proc/${pid}`;
      if (fs.statSync(directory).uid !== uid) {
        continue;
      }

      const stat = fs.readFileSync(`${directory}/stat`, "utf8");
      const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");

      if (fields[0] === "Z") {
        continue;
      }
      const name = fs.readFileSync(`${directory}/comm`, "utf8").trimEnd();
      const commandLine = fs
        .readFileSync(`${directory}/cmdline`, "utf8")
        .split("\0")
        .filter(Boolean)
        .join(" ");
      let executable;
      try {
        executable = fs.readlinkSync(`${directory}/exe`);
      } catch {}
      found.push({
        pid,
        name,
        commandLine: commandLine || `[${name}]`,
        executable,
        started: Number(fields[19]),
      });
    } catch {}
  }
  return found.toSorted(
    (first, second) => second.started - first.started || second.pid - first.pid,
  );
}

/**
 * Parses a POSIX `ps` elapsed time (`[[dd-]hh:]mm:ss`) into seconds.
 *
 * @param {string} etime
 */
function parseElapsedSeconds(etime) {
  const [daysPart, clock] = etime.includes("-") ? etime.split("-", 2) : ["0", etime];
  const parts = clock.split(":").map(Number);
  const days = Number(daysPart);
  if (!Number.isFinite(days) || parts.some((part) => !Number.isFinite(part))) {
    return 0;
  }
  const [hours, minutes, seconds] =
    parts.length === 3 ? parts : parts.length === 2 ? [0, parts[0], parts[1]] : [0, 0, parts[0]];
  return ((days * 24 + hours) * 60 + minutes) * 60 + seconds;
}

/**
 * Process discovery via POSIX `ps` for platforms without `/proc` (such as macOS).
 *
 * @param {number | undefined} uid
 * @returns {{ pid: number, name: string, commandLine: string, executable?: string, started: number }[]}
 */
function psProcesses(uid) {
  let commOutput;
  let argsOutput;
  try {
    commOutput = childProcess.execFileSync("ps", ["-axo", "pid=,uid=,stat=,etime=,comm="], {
      encoding: "utf8",
    });
    argsOutput = childProcess.execFileSync("ps", ["-axo", "pid=,args="], {
      encoding: "utf8",
    });
  } catch {
    return [];
  }

  const argsByPid = new Map();
  for (const line of argsOutput.split("\n")) {
    const match = /^\s*(\d+)\s+(.*)$/u.exec(line);
    if (match !== null) {
      argsByPid.set(Number(match[1]), match[2].trimEnd());
    }
  }

  const found = [];
  for (const line of commOutput.split("\n")) {
    const match = /^\s*(\d+)\s+(\d+)\s+(\S+)\s+(\S+)\s+(.*)$/u.exec(line);
    if (match === null) {
      continue;
    }
    const pid = Number(match[1]);
    const entryUid = Number(match[2]);
    const stat = match[3];
    const etime = match[4];
    const comm = match[5].trimEnd();
    if (
      !Number.isInteger(pid) ||
      pid === process.pid ||
      (uid !== undefined && entryUid !== uid) ||
      stat.startsWith("Z")
    ) {
      continue;
    }
    const name = path.basename(comm);
    const executable = comm.startsWith("/") ? realPath(comm) : undefined;
    found.push({
      pid,
      name,
      commandLine: argsByPid.get(pid) || comm || `[${name}]`,
      executable,
      started: -parseElapsedSeconds(etime),
    });
  }
  return found.toSorted(
    (first, second) => second.started - first.started || second.pid - first.pid,
  );
}

const hexadecimal = () => vscode.workspace.getConfiguration("microscope").get("hexadecimal", false);

async function toggleHexadecimal() {
  await vscode.workspace
    .getConfiguration("microscope")
    .update("hexadecimal", !hexadecimal(), vscode.ConfigurationTarget.Global);
}

function updateHexadecimal() {
  vscode.commands.executeCommand("setContext", "microscope.hexadecimal", hexadecimal());
  for (const session of sessions) {
    assert.ok(session.type === "microscope", "session set holds a session of another type");
    sendValueFormat(session);
  }
}

/** @param {vscode.DebugSession} session */
function sendValueFormat(session) {
  session
    .customRequest("microscope/setValueFormat", { hex: hexadecimal() })
    .then(undefined, () => {});
}

/**
 * The expression a hover at a position names: the chain of names, members,
 * pointers, and indices that ends with the hovered name, such as
 * `p->items[i].next` when hovering `next`, or `ns::value`.
 *
 * @param {vscode.TextDocument} document
 * @param {vscode.Position} position
 */
function provideEvaluatableExpression(document, position) {
  if (vscode.debug.activeDebugSession?.type !== "microscope") {
    return;
  }
  const found = expressionAt(document.lineAt(position.line).text, position.character);
  if (found === undefined) {
    return;
  }
  const range = new vscode.Range(position.line, found.start, position.line, found.end);
  return new vscode.EvaluatableExpression(range, found.expression);
}

const NAME = /^[A-Za-z0-9_]$/u;

/**
 * The expression ending with the name at a column of a line, and where it
 * starts and ends. Undefined where the column is on no name.
 *
 * @param {string} text
 * @param {number} column
 * @returns {{ expression: string, start: number, end: number } | undefined}
 */
function expressionAt(text, column) {
  let start = column;
  let end = column;
  while (start > 0 && NAME.test(text[start - 1])) {
    start--;
  }
  while (end < text.length && NAME.test(text[end])) {
    end++;
  }
  if (start === end || /[0-9]/u.test(text[start])) {
    return;
  }

  for (;;) {
    assert.ok(start >= 0, `expression starts at ${start}`);
    assert.ok(start <= column, `expression starts at ${start}, after column ${column}`);
    let at = start;
    if (text.startsWith("->", at - 2)) {
      at -= 2;
    } else if (text.startsWith("::", at - 2)) {
      at -= 2;
      if (at === 0 || !NAME.test(text[at - 1])) {
        start = at;
        break;
      }
    } else if (text[at - 1] === ".") {
      at -= 1;
    } else {
      break;
    }

    while (text[at - 1] === "]") {
      const open = opening(text, at - 1);
      if (open === undefined) {
        return { expression: text.slice(start, end), start, end };
      }
      at = open;
    }
    if (text[at - 1] === ")") {
      const open = opening(text, at - 1);
      if (open === undefined) {
        break;
      }

      at = open;
      while (at > 0 && NAME.test(text[at - 1])) {
        at--;
      }
    } else {
      const name = at;
      while (at > 0 && NAME.test(text[at - 1])) {
        at--;
      }
      if (at === name) {
        break;
      }
    }
    start = at;
  }
  if (text[start - 1] === "$") {
    start--;
  }
  assert.ok(start >= 0, `expression starts at ${start}`);
  assert.ok(start < end, `expression spans ${start} to ${end}`);
  assert.ok(
    start <= column && column <= end,
    `expression spans ${start} to ${end}, not column ${column}`,
  );
  return { expression: text.slice(start, end), start, end };
}

/**
 * The column of the bracket that opens the group closing at a column.
 *
 * @param {string} text
 * @param {number} close
 */
function opening(text, close) {
  const pairs = { "]": "[", ")": "(" };
  assert.ok(text[close] in pairs, `no closing bracket at column ${close}`);
  const stack = [];
  for (let index = close; index >= 0; index--) {
    const character = text[index];
    if (character in pairs) {
      stack.push(pairs[character]);
    } else if (character === "[" || character === "(") {
      if (stack.pop() !== character) {
        return;
      }
      if (stack.length === 0) {
        assert.ok(index < close, `bracket closing at ${close} opens at ${index}`);
        return index;
      }
    }
  }
}

/**
 * Shows frame variables at uses between their declaration and the stop.
 * Excludes blocks that closed before the stop, where a name may be shadowed.
 *
 * @param {vscode.TextDocument} document
 * @param {vscode.Range} viewPort
 * @param {vscode.InlineValueContext} context
 */
async function provideInlineValues(document, viewPort, context) {
  const session = vscode.debug.activeDebugSession;
  if (session?.type !== "microscope") {
    return;
  }
  try {
    return await inlineValues(session, document, viewPort, context);
  } catch (error) {
    if (error instanceof assert.AssertionError) {
      throw error;
    }
  }
}

/**
 * @param {vscode.DebugSession} session
 * @param {vscode.TextDocument} document
 * @param {vscode.Range} viewPort
 * @param {vscode.InlineValueContext} context
 */
async function inlineValues(session, document, viewPort, context) {
  const stop = context.stoppedLocation.end.line;
  const lines = document.getText(new vscode.Range(0, 0, stop + 1, 0)).split("\n");
  const values = [];
  const { scopes } = await session.customRequest("scopes", { frameId: context.frameId });
  for (const scope of scopes) {
    if (scope.expensive || !scope.variablesReference) {
      continue;
    }
    // oxlint-disable-next-line no-await-in-loop -- one request at a time, in the order the DAP traffic tests record
    const { variables } = await session.customRequest("variables", {
      variablesReference: scope.variablesReference,
    });
    for (const variable of variables) {
      if (!variable.declarationLocationReference || !variable.evaluateName) {
        continue;
      }
      // oxlint-disable-next-line no-await-in-loop -- one request at a time, in the order the DAP traffic tests record
      const declared = await session.customRequest("locations", {
        locationReference: variable.declarationLocationReference,
      });
      if (
        !declared.source?.path ||
        realPath(declared.source.path) !== realPath(document.uri.fsPath)
      ) {
        continue;
      }
      for (const use of uses(lines, variable.name, declared.line - 1, stop)) {
        if (use.line >= viewPort.start.line && use.line <= viewPort.end.line) {
          const range = new vscode.Range(
            use.line,
            use.start,
            use.line,
            use.start + variable.name.length,
          );
          values.push(new vscode.InlineValueText(range, `${variable.name} = ${variable.value}`));
        }
      }
    }
  }
  return values;
}

/**
 * Finds the first use per line between declaration and stop, excluding comments,
 * strings, members, and blocks closed before the stop. Returns no uses if the
 * declaration's block closed, since the name then refers to another variable.
 *
 * @param {string[]} lines
 * @param {string} name
 * @param {number} first
 * @param {number} last
 * @returns {{ line: number, start: number }[]}
 */
function uses(lines, name, first, last) {
  if (first < 0) {
    return [];
  }
  const found = [];

  const depths = [];
  let depth = 0;
  let comment = false;
  for (let line = first; line <= last && line < lines.length; line++) {
    depths.push({ line, depth, start: undefined, lowest: depth });
    const entry = depths.at(-1);
    const text = lines[line];
    for (let column = 0; column < text.length; column++) {
      const character = text[column];
      if (comment) {
        if (text.startsWith("*/", column)) {
          comment = false;
          column++;
        }
      } else if (text.startsWith("/*", column)) {
        comment = true;
        column++;
      } else if (text.startsWith("//", column) || text.startsWith("\\\\", column)) {
        break;
      } else if (character === '"' || character === "`") {
        column = closing(text, column, character);
      } else if (character === "'" && /^'(\\.[^']*|[^\\'])'/u.test(text.slice(column))) {
        column = closing(text, column, "'");
      } else if (character === "{") {
        depth++;
      } else if (character === "}") {
        depth--;
        entry.lowest = Math.min(entry.lowest, depth);
      } else if (NAME.test(character) && (column === 0 || !NAME.test(text[column - 1]))) {
        let end = column;
        while (end < text.length && NAME.test(text[end])) {
          end++;
        }
        const selected = /(\.|->|::)\s*$/u.test(text.slice(0, column));
        if (entry.start === undefined && !selected && text.slice(column, end) === name) {
          entry.start = column;
        }
        column = end - 1;
      }
    }
  }

  let lowest = depth;
  for (let index = depths.length - 1; index >= 0; index--) {
    const entry = depths[index];
    lowest = Math.min(lowest, entry.lowest);
    if (index === 0 && lowest < 0) {
      return [];
    }
    if (entry.start !== undefined && entry.depth <= lowest) {
      assert.ok(
        entry.line >= first && entry.line <= last,
        `use on line ${entry.line}, outside ${first} to ${last}`,
      );
      assert.ok(
        lines[entry.line].startsWith(name, entry.start),
        `use on line ${entry.line} at ${entry.start} is not the name`,
      );
      assert.ok(
        found.length === 0 || found.at(-1).line > entry.line,
        `use on line ${entry.line} out of order`,
      );
      found.push({ line: entry.line, start: entry.start });
    }
    lowest = Math.min(lowest, entry.depth);
  }
  return found.toReversed();
}

/**
 * The column of the quote that closes a string or character literal.
 *
 * @param {string} text
 * @param {number} open
 * @param {string} quote
 */
function closing(text, open, quote) {
  assert.ok(text[open] === quote, `no opening quote at column ${open}`);
  for (let column = open + 1; column < text.length; column++) {
    if (text[column] === "\\" && quote !== "`") {
      column++;
    } else if (text[column] === quote) {
      return column;
    }
  }
  return text.length;
}

module.exports = {
  activate,
  findExecutable,
  processes,
  programs,
  expressionAt,
  uses,
  provideInlineValues,
  provideDebugConfigurations,
};
