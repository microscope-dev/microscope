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
