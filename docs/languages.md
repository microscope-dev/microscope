# Languages & expressions

## Supported languages and runtimes

Microscope provides first-class runtime and debugging support for:

- C and C++: DWARF/Mach-O types, templates, and standard library views.
- Rust (and Tokio): Rust enums, slices, collections, panic stops (`catch rust-panic on`), and Tokio async task inspection (`$task`, `$future`).
- Go: `gopclntab` symbolization, goroutines, slices, maps, interfaces, and runtime panic/fatal stops.
- Zig: DWARF debugging and native type formatting.
- Python (CPython): mixed native and Python stacks, Python frame locals, and attribute inspection.
- JavaScript / TypeScript (Node.js / V8): V8 stacks, source maps, and JS object inspection.
- Other DWARF languages: Odin, Fortran, D, Nim, and Ada work via standard DWARF debug info.

## Expressions

Expressions are used in `print`, breakpoint conditions, watchpoints, and `.views` files.

### Identifiers, fields, and pointers

```text
count + 1
s.a
ptr->b
arr[0]
&first == &arr[0]
ns::counter
`github.com/acme/pkg.x`
`Vec<i32>`::len
```

Use backticks around names that contain punctuation, generic angle brackets, or keywords (for example, Go package paths or C++ template names).

### Operators and casts

Microscope supports arithmetic (`+`, `-`, `*`, `/`, `%`), bitwise (`&`, `|`, `^`, `<<`, `>>`, `~`), comparison (`==`, `!=`, `<`, `<=`, `>`, `>=`), logical (`&&`, `||`, `!`), C-style casts, and `sizeof`:

```text
(long)-1
(int)$arg0
sizeof(long)
flags & 0xff
```

### Built-in variables

- Registers: `$pc`, `$rip`, `$sp`, `$rsp`, `$rbp`, `$x0`, and other architecture registers.
- Async tasks (Tokio): `$task` (current task id) and `$future` (current task future).
- Syscall stops: `$arg0`..`$arg5`, `$ret`, and `$path`.

### Format specifiers

Add `/x` (hex), `/d` (decimal), `/u` (unsigned), `/t` (binary), or `/s` (string) to `print`:

```text
(microscope) print/x flags
(microscope) print/t mask
```
