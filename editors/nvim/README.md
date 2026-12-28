# Neovim (`nvim-dap`)

Microscope speaks the Debug Adapter Protocol via `microscope dap` and works with [`nvim-dap`](https://github.com/mfussenegger/nvim-dap) on Linux (`x86-64`) and macOS (`arm64`).

## Adapter setup

Register the `microscope` adapter in your Neovim configuration. Handling `config.__microscopeMember` lets Microscope attach child sessions automatically when following forks or spawned runtimes (such as `npm start`, `node --test`, or `node --watch`):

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
```

## Example configurations

```lua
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

## Testing

`uat.lua` in this directory is the headless `nvim-dap` acceptance test invoked by `just uat-nvim`.
