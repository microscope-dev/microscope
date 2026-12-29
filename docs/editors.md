# Editors

Microscope implements the Debug Adapter Protocol (`microscope dap`) for VS Code, Neovim, and other DAP clients, and includes a browser UI (`--web`).

## Debug Adapter Protocol (`microscope dap`)

By default, `microscope dap` speaks DAP over stdin and stdout. Pass `--listen` to accept TCP connections one client at a time, or `--log` to record protocol traffic:

```sh
microscope dap
microscope dap --listen 127.0.0.1:4711 --log dap.log
```

## Visual Studio Code

The VS Code extension lives in `editors/vscode/` and registers the `microscope` debug type for C, C++, Rust, Go, Zig, Python, JavaScript, and TypeScript.

Example `.vscode/launch.json`:

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "name": "Launch native binary",
      "type": "microscope",
      "request": "launch",
      "program": "${workspaceFolder}/target/debug/server",
      "args": ["--port", "8080"],
      "cwd": "${workspaceFolder}"
    },
    {
      "name": "Launch Go",
      "type": "microscope",
      "request": "launch",
      "program": "${workspaceFolder}/server",
      "cwd": "${workspaceFolder}",
      "preLaunchTask": "go build for the debugger"
    },
    {
      "name": "Launch Python",
      "type": "microscope",
      "request": "launch",
      "program": "python3",
      "args": ["app.py"],
      "cwd": "${workspaceFolder}"
    },
    {
      "name": "Attach to process",
      "type": "microscope",
      "request": "attach",
      "processId": "${command:pickProcess}"
    }
  ]
}
```

The Go program needs to be built without optimizations (see [Languages](/languages#go)). This `.vscode/tasks.json` does it before each start:

```json
{
  "version": "2.0.0",
  "tasks": [
    {
      "label": "go build for the debugger",
      "type": "shell",
      "command": "go build -gcflags='all=-N -l' -o server ."
    }
  ]
}
```

Set `"console": "integratedTerminal"` on a launch configuration to run interactive programs inside VS Code's integrated terminal.

Extension settings:

- `microscope.path` — path to the `microscope` binary (default: `microscope` on `PATH`).
- `microscope.hexadecimal` — display integers in hexadecimal in Variables, Watch, and hovers.
- `microscope.logFile` — pass `--log FILE` to `microscope dap`.

## Neovim (`nvim-dap`)

Configure `microscope` as an executable adapter in `nvim-dap`. Supporting the `__microscopeMember` socket callback enables multi-process child sessions:

```lua
local dap = require("dap")

dap.adapters.microscope = function(callback, config)
  local member = config.__microscopeMember
  if member then
    callback({
      type = "executable",
      command = "microscope",
      args = { "dap", "--connect", member.socket },
    })
  else
    callback({
      type = "executable",
      command = "microscope",
      args = { "dap" },
    })
  end
end

dap.configurations.c = {
  {
    name = "Launch with microscope",
    type = "microscope",
    request = "launch",
    program = function()
      return vim.fn.input("Executable: ", vim.fn.getcwd() .. "/", "file")
    end,
    cwd = "${workspaceFolder}",
  },
}
```

Reuse the same configuration table for `cpp`, `rust`, `go`, `zig`, `python`, `javascript`, and `typescript`.

## Browser UI

Every local workflow can open the embedded web UI directly without an editor:

```sh
microscope debug --web ./server
microscope record --web -- ./program
microscope run --web -- ./server
microscope web out.usprof
```

### Reading source in the debugger

Start with **Files** to browse the tree or **Open file…** to search by name or path.
Microscope uses the source paths in the program immediately. When those paths
identify one local project, it also looks for nearby files in the background.
Use **Add source folder…** to include another directory for this session.
Use **Locate source…** on a missing build path to choose the local file.
For matching filenames you can apply the mapping to the recorded directory too.

| Action | Shortcut |
| --- | --- |
| Open a file by name or path, such as `core/sea` or `main.rs:126` | Ctrl+P |
| Go to a line in the current file | Ctrl+G or type `:126` in Open file |
| Show the file outline or search project symbols | Type `@` or `#` in Open file |
| Preview a result, open it, or cancel the preview | ↑ / ↓, Enter, Esc |
| Open a file beside the current file | Ctrl+Enter in Open file |
| Find text in this file or search files for literal text | Ctrl+F or Ctrl+Shift+F |
| Go to the definition of the symbol under the cursor | F12 or Ctrl+click |
| Find references to a symbol | Shift+F12 |
| Toggle a breakpoint on the cursor line | F9 |

Use Command in place of Ctrl on macOS. The **File** menu also lists navigation
actions. If a browser reserves a shortcut, click the path or **Open file…**.
Choose **Dependencies and runtime** to widen a search. Outlines and project
symbols combine debug information with common declaration patterns and can
miss symbols. A function without a readable location can still be a breakpoint.

Drag a tab to reorder it or to an edge to split the group. Right-click the
tab and choose **Split Right** or **Split Down** to see two locations in the
same file. A middle click closes one view. Breakpoints apply to both views.

Stepping into another file can open an italic temporary tab. Choose
**Keep Open** to retain it. Use the back and forward arrows to retrace
jumps. **Paused at** returns to the selected frame after browsing away.
Reloading the page restores open tabs and splits for that session.

### Language servers

The first definition or references request looks for a server on the
`PATH` of the process running Microscope. The controller confirms the
project and executable before launch because a server can run project code.
Microscope reuses the process for later queries. It ships no language servers
and does not install them.

| Language | Executables, in lookup order |
| --- | --- |
| C and C++ | `clangd` |
| Rust | `rust-analyzer` |
| Go | `gopls` |
| Zig | `zls` |
| Python | `ty`, `pyright-langserver`, `basedpyright-langserver`, `pylsp` |
| JavaScript and TypeScript | `typescript-language-server` with TypeScript available |

A server may need local dependencies, a compilation database or time to
index the project. Microscope requests offline Cargo and Go module resolution
and disables rust-analyzer build scripts and procedural macros. These choices
can limit results. If resolution fails or you decline to start the server,
use **Possible definitions** or search for literal text. A text match can
refer to a different symbol with the same name.

View-only links allow browsing known files inside the directory shared by
Microscope. Adding folders, mapping paths, searching the project and running
language servers require the controller link.
