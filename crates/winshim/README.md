# winshim

[![crates.io](https://img.shields.io/crates/v/winshim.svg)](https://crates.io/crates/winshim)
[![docs.rs](https://img.shields.io/docsrs/winshim)](https://docs.rs/winshim)

A 40 KB Windows launcher that runs a program from another folder as if it were there. Package
managers use launchers like it to put commands on `PATH` without copying whole program folders
there.

```text
C:\tools\                       ← on PATH
├── go.exe                      ← the shim
└── go\bin\go.exe               ← the real program, beside its own files
```

Running `go version` runs `C:\tools\go\bin\go.exe version`.

## Why an `.exe`

A `.cmd` launcher is simpler, but only shells run it. Programs that start other programs
directly look for `.exe` files only. A hard link breaks programs that find their files beside
their own exe, and symlinks need Developer Mode or admin rights.

| Launcher | cmd, PowerShell | Git Bash, by bare name | Started by another program | Ctrl+C | Exit code |
| --- | --- | --- | --- | --- | --- |
| winshim | Yes | Yes | Yes | Passed to the child | Passed on |
| `.cmd` file | Yes | No | No | Asks "Terminate batch job?" | Passed on |
| Hard link | Yes | Yes | Yes | Yes | Yes, but the program looks for its files in the wrong folder |

## What it does

- Starts the target with the shim's own arguments, standard handles and console.
- Lets the target handle Ctrl+C and Ctrl+Break, and waits for it.
- Ends the target if the shim is killed. Processes the target starts itself survive.
- Exits with the target's exit code.
- Runs `.exe` and `.com` files directly, `.cmd` and `.bat` files through `cmd.exe`, and `.ps1`
  files through Windows PowerShell, both from the system folder.
- Requotes a batch file's arguments for `cmd.exe` as Rust's standard library does, so `"`, `&`
  or `%VAR%` in one can't run commands. It refuses arguments with line breaks.
- Opens no console for a windowed program, through a second build of the shim.
- Starts a program whose manifest requires administrator rights through the shell, so UAC can
  elevate it. An elevated program can't share the shim's standard handles.

## Usage

```toml
[dependencies]
winshim = "0.1"
```

Write a launcher with its relative target embedded:

```rust
use std::path::Path;

fn write_shim(folder: &Path, name: &str, target: &str) -> std::io::Result<()> {
    // The first 4 KB tell a windowed program from a console one.
    let head = std::fs::read(folder.join(target))?;
    std::fs::write(folder.join(format!("{name}.exe")), winshim::with_target(winshim::shim_for(&head), target))
}
```

| Item | What it is |
| --- | --- |
| `CONSOLE`, `GUI` | The two shims' bytes |
| `shim_for(head)` | The right shim for a target, from its first bytes |
| `target_file(target)` | What the `.shim` file holds |
| `runs(path)` | Whether a shim can run a file, by extension |
| `is_shim(bytes)` | Whether a file is a winshim shim, from any version |
| `opens_windows(head)` | Whether an executable opens windows rather than a console |

The library is plain Rust and builds on any platform, so a tool on Linux can write shims into a
Windows package.

## Legacy launchers

A launcher without an embedded target reads the adjacent `.shim` file.

One line, holding the target's path. A relative path is relative to the shim's folder, which
keeps a folder of shims working when it moves. Surrounding whitespace is ignored.

```text
go\bin\go.exe
```

Scoop also names its shim files `.shim`, but in a `path = "..."` format, which winshim doesn't
read.

## Size and the prebuilt shims

The shims are prebuilt for `x86_64`, which ARM64 Windows also runs. Each one is about 40 KB.
Getting there needs nightly Rust, to rebuild the standard library with panics that abort on the
spot. A stable build of the same source is about 130 KB. A crate can't ask its users for nightly,
so the shims ship as files in `prebuilt/`.

The build is reproducible. The committed shims come from the `winshim` workflow on GitHub's
`windows-latest` runner, which rebuilds them on every change and fails if any byte differs. To
check them, rerun that workflow, or build them on Windows from a checkout of the repository:

```sh
cargo xtask shim
git diff --stat crates/winshim/prebuilt
```

A local build matches byte for byte only with the runner's MSVC linker version. Another version
gives a working shim with different bytes.

The `launcher` feature builds the shims from source as the `winshim-console` and `winshim-gui`
binaries.

## Credits

The launch follows [uv's trampoline](https://github.com/astral-sh/uv/tree/main/crates/uv-trampoline)
and [distlib's launcher](https://github.com/pypa/distlib/tree/master/PC). winshim was written for
[vendorfiles](https://github.com/Araxeus/vendorfiles-rs), which uses it for the commands its `bin`
option exposes.

## License

MIT
