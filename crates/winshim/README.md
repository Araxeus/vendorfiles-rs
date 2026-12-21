# winshim

[![crates.io](https://img.shields.io/crates/v/winshim.svg)](https://crates.io/crates/winshim)
[![docs.rs](https://img.shields.io/docsrs/winshim)](https://docs.rs/winshim)

winshim is a 40 KB Windows launcher. It runs a program from another folder, as if the program were
in the launcher's folder. Package managers use launchers like this to put commands on `PATH` without
adding whole program folders to it.

```text
C:\tools\                       ← on PATH
├── go.exe                      ← the shim
└── go\bin\go.exe               ← the real program, beside its own files
```

Running `go version` runs `C:\tools\go\bin\go.exe version`.

## Why an `.exe`

A `.cmd` file is simpler, but only shells can run it. Programs that start other programs directly only
look for `.exe` files. A hard link makes the program look for its files in the wrong folder, and
symlinks need Developer Mode or admin rights.

| Launcher | cmd, PowerShell | Git Bash, by bare name | Started by another program | Ctrl+C | Exit code |
| --- | --- | --- | --- | --- | --- |
| winshim | Yes | Yes | Yes | Passed to the program | Passed on |
| `.cmd` file | Yes | No | No | Asks "Terminate batch job?" | Passed on |
| Hard link | Yes | Yes | Yes | Yes | Yes, but the program looks for its files in the wrong folder |

## What it does

- Starts the program with the launcher's arguments, standard input and output, and console.
- Lets the program handle Ctrl+C and Ctrl+Break, and waits for it to exit.
- Ends the program if the launcher is killed. Processes the program started keep running.
- Exits with the program's exit code.
- Runs `.exe` and `.com` files directly, `.cmd` and `.bat` files with `cmd.exe`, and `.ps1` files with
  Windows PowerShell.
- Quotes a batch file's arguments the way Rust's standard library does, so `"`, `&` or `%VAR%` can't
  run commands. Arguments with line breaks are refused.
- Uses a second build with no console for windowed programs.
- Starts a program that needs admin rights through the Windows shell, so it can show a UAC prompt.
  That program can't share the launcher's standard input and output.

## Usage

```toml
[dependencies]
winshim = "0.1"
```

To write a launcher, embed the path to the program, relative to the launcher's folder:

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
| `CONSOLE`, `GUI` | The bytes of the two launchers |
| `shim_for(head)` | The right launcher for a program, from the program's first bytes |
| `target_file(target)` | The contents of a [legacy `.shim` file](#legacy-launchers) |
| `runs(path)` | Whether a launcher can run a file, from its extension |
| `is_shim(bytes)` | Whether a file is a winshim launcher, from any version |
| `opens_windows(head)` | Whether a program opens windows instead of a console |

The library builds on any platform, so a tool running on Linux can write launchers for Windows.

## Legacy launchers

A launcher without an embedded path reads the `.shim` file next to it. The file holds one line, the
path to the program. A relative path starts from the launcher's folder, so a folder of launchers keeps
working when you move it. Spaces around the path are ignored.

```text
go\bin\go.exe
```

Scoop's `.shim` files use a different format, `path = "..."`, which winshim can't read.

## Size and the prebuilt launchers

The launchers are prebuilt for `x86_64`, which ARM64 Windows also runs. Each is about 40 KB. That size
needs nightly Rust, to rebuild the standard library so panics abort immediately. A stable build of the
same code is about 130 KB. A crate can't require nightly Rust from its users, so the launchers ship
prebuilt in `prebuilt/`.

The build is reproducible. The `winshim` workflow builds the committed launchers on GitHub's
`windows-latest` runner, and fails if any byte differs. To check them, run that workflow again, or
build them on Windows from a clone of the repository:

```sh
cargo xtask shim
git diff --stat crates/winshim/prebuilt
```

Your build only matches byte for byte if you have the same MSVC linker version as the runner. Other
versions build launchers that work, with different bytes.

The `launcher` feature builds the launchers from source, as the `winshim-console` and `winshim-gui`
binaries.

## Credits

winshim starts programs the same way as
[uv's trampoline](https://github.com/astral-sh/uv/tree/main/crates/uv-trampoline) and
[distlib's launcher](https://github.com/pypa/distlib/tree/master/PC). It was written for
[vendorfiles](https://github.com/Araxeus/vendorfiles-rs), which uses it to link executables with its
`bin` option.

## License

MIT
