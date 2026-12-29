# Configuration

Settings live in TOML files. `microscope config init` writes the user's file,
`~/.config/microscope/config.toml`, with every setting at its default, commented out.
`microscope config show` prints the settings in effect and where each one comes from.

## `--set`

`debug`, `record`, `report`, and `config` take `--set KEY=VALUE`. It sets one setting
for that run, over the settings files. The key is the section and the setting, joined
by a dot. It may be repeated.

```sh
microscope debug --set disassembly.syntax=att ./server
microscope record --set record.stack-bytes=32768 -- ./program
microscope config show --set print.radix=hexadecimal
```

The value is read as TOML where it parses as TOML, such as `8`, `true`, or
`["source", "locals"]`, and as a string otherwise, so `att` needs no quotes.
An unknown key or a value of the wrong type is an error.

`[aliases]`, `[startup]`, `[projects]`, `[[launch]]`, and `[[source-map]]` can only be
set in a file.

## `[step]`

| Setting | Default | Meaning |
| --- | --- | --- |
| `runtime` | `"skip"` | Where `step` stops besides in your program. `skip`: nowhere else. `library`: also in a language's standard library, such as Go's or Rust's `std`. `enter`: also in a language runtime, such as Go's or tokio's. |
| `skip` | `[]` | Globs of source files that steps pass through, such as `"**/node_modules/**"`. Steps in JavaScript honor them. |

`set step-runtime on`, `library` and `off` change `runtime` for the session: `on` is
`enter`, and `off` is `skip`. A step over a library still stops in the code of yours that
it calls, such as a closure. A breakpoint in a library or a runtime still stops there,
and steps go on from it.

```toml
[step]
runtime = "library"
```

## `[record]`

`microscope record` reads `[record]` from the user's file only. A project's file that
sets it is an error.

| Setting | Default | Meaning |
| --- | --- | --- |
| `syscalls` | `"auto"` | How much of each system call to record: `auto`, `off`, `sampled`, `counts`, `calls`, or `full`. `--syscalls` wins, and `--preset prod` never raises it above `counts`. |
| `stack-bytes` | the preset's | Bytes of stack each sample copies: 0 to 65528, rounded up to a multiple of 8. |
| `budget` | the preset's | Percent of one CPU that sampling may use. The preset's is 1 in production and none otherwise. 0 lifts it. |
| `syscall-cap` | none | The most system calls kept a second from each process at `--syscalls calls` or `full`. |
| `probe-timeout` | `"10s"` | How long a program keeps writing its probes once microscope stops reading them, before it switches them off. |
| `segment` | `"1m"` | How long each `--continuous` segment lasts. |
| `keep` | `"24h"` | How long `--continuous` keeps segments. |

Durations are strings such as `"250ms"`, `"30s"`, `"5m"`, `"24h"`, or `"7d"`.

```toml
[record]
stack-bytes = 32768
segment = "5m"
keep = "7d"
```

The same for one recording:

```sh
microscope record --continuous profiles/ --set record.segment=5m --set record.keep=7d -- ./server
```
