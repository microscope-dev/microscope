# Editors

Microscope implements the Debug Adapter Protocol via `microscope dap`, so you can debug C, C++, Rust, Go, Zig, Python, and Node.js directly from VS Code or Neovim.

## VS Code

The VS Code extension lives in `editors/vscode` in the repository and launches `microscope dap` automatically.

Add a configuration to `.vscode/launch.json`:

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "name": "Launch with microscope",
      "type": "microscope",
      "request": "launch",
      "program": "${workspaceFolder}/target/debug/my-app",
      "args": ["--port", "8080"],
      "cwd": "${workspaceFolder}"
    },
    {
      "name": "Attach with microscope",
      "type": "microscope",
      "request": "attach",
      "pid": "${command:pickProcess}"
    }
  ]
}
```

Useful VS Code settings:

- `microscope.path`: path to the `microscope` binary (default: `microscope` on `PATH`).
- `microscope.hexadecimal`: display integers in hex in Variables, Watch, and hovers.
- `microscope.logFile`: append all DAP protocol messages to a file for troubleshooting (`microscope dap --log`).

## Neovim (`nvim-dap`)

Register the `microscope` adapter in your Neovim configuration. Handling `config.__microscopeMember` lets Microscope attach child sessions automatically when following forks or spawned runtimes:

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

local launch_config = {
  type = "microscope",
  request = "launch",
  name = "Launch with microscope",
  program = function()
    return vim.fn.input("Executable: ", vim.fn.getcwd() .. "/", "file")
  end,
  cwd = "${workspaceFolder}",
}

local attach_config = {
  type = "microscope",
  request = "attach",
  name = "Attach with microscope",
  pid = require("dap.utils").pick_process,
}

for _, lang in ipairs({ "c", "cpp", "rust", "go", "zig", "python", "javascript", "typescript" }) do
  dap.configurations[lang] = { launch_config, attach_config }
end
```
