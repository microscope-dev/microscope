# Configuration

Microscope reads settings from three TOML files in order (later files override earlier ones):

1. User settings: `~/.config/microscope/config.toml`
2. Project settings: `.microscope/config.toml` (checked into your repo)
3. Local project overrides: `.microscope/config.local.toml` (gitignored)

## Managing settings

Create a commented user settings file with every setting at its default:

```sh
microscope config init
```

See which files Microscope finds for the current directory, inspect every active setting and its source, or validate all settings files in CI:

```sh
microscope config path
microscope config show
microscope config check
```

## Per-command overrides

Override any setting for one command with `--set KEY=VALUE`, point to a different user file with `--config FILE`, or ignore all settings files with `--no-config`:

```sh
microscope debug --set disassembly.syntax=att ./my-app
microscope bench --no-config ./old ./new
```

## Project trust

Startup commands, aliases, and launch configurations inside a project's `.microscope/config.toml` do not run until you explicitly trust the project. Trust is tied to the file contents and is invalidated automatically if those settings change.

```sh
microscope config trust
microscope config trusted
microscope config untrust
```
