# vendorfiles-rs - Design

A Rust rewrite of [vendorfiles](https://github.com/Araxeus/vendorfiles) (TypeScript/Bun) with
byte-level parity on CLI surface, config files and lockfiles.

## 1. Source architecture (TypeScript)

| File | Responsibility |
| --- | --- |
| `cli.ts` | Commander command tree, argument massaging, dispatch |
| `lib/config.ts` | Config discovery/parse (toml/yml/json/package.json), default merging, write-back |
| `lib/commands.ts` | `sync`, `install`, `uninstall` orchestration |
| `lib/github.ts` | Octokit REST + streaming downloads, in-process release cache |
| `lib/auth.ts` | Token resolution (env → keyring), device flow login |
| `lib/utils.ts` | Colors/logging, lockfile IO, path helpers, `{version}` templating |

Everything shares a process-global mutable `runOptions` and a memoised `getConfig()`.

## 2. Crate layout

```
vendorfiles-rs/
├── crates/
│   ├── vendorfiles_core/     # internal library for workspace and installation operations
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs      # VendorError - Display == user-facing message
│   │       ├── ui.rs         # terminal styling and message routing
│   │       ├── progress/     # the live display, and the plain-line fallback
│   │       ├── model.rs      # Dependency, Source, Placement and config types
│   │       ├── model/       # file specs, latest-version settings, raw entries and validation
│   │       ├── template.rs   # {version} / {tag} / {url} / {release} / {vendorFolder} substitution, trims
│   │       ├── config/
│   │       │   ├── mod.rs      # Workspace: discovery, defaults merge, mutation, write-back
│   │       │   ├── format.rs   # ConfigFormat, detect-indent, per-format (de)serialisation
│   │       │   ├── document.rs # ConfigDocument: format-preserving editable document
│   │       │   └── yaml_emit.rs # block-style YAML matching the `yaml` npm package
│   │       ├── lockfile.rs   # vendor-lock.json read/write, config→lock file mapping
│   │       ├── fsx.rs        # delete-file-and-empty-parents, stream-to-file
│   │       ├── archive.rs    # format dispatch and extraction entry points
│   │       ├── archive/      # sniff, compress, select, zip, tar, sevenz, rar, deb and rpm
│   │       ├── remote_zip.rs # HTTP-range reader: named members out of a remote ZIP
│   │       ├── installer/    # installer dependencies: type detection, running, tracking
│   │       │   ├── detect.rs # NSIS / Inno / MSI / MSIX by their bytes
│   │       │   └── windows/  # silent switches, Apps & Features snapshots, the uninstallers
│   │       │       ├── arp.rs, shell.rs # registry snapshots and Win32 calls
│   │       │       └── relaunch.rs, msix.rs # process restart and MSIX packages
│   │       ├── url_source/   # URL dependencies: version lookup (page or git tags), credential-free fetch
│   │       ├── github/
│   │       │   ├── mod.rs    # GitHubClient: releases (cached), commits, search, downloads
│   │       │   ├── auth.rs   # token resolution, OAuth device flow
│   │       │   ├── credentials.rs # the platform's native credential store
│   │       │   └── http.rs   # the reqwest clients
│   │       └── ops/
│   │           ├── mod.rs        # Session
│   │           ├── install.rs    # prepare and commit a dependency
│   │           ├── clear.rs, fetch.rs, place.rs # cleanup, transfers and file placement
│   │           ├── installer_run.rs, report.rs # installer execution and outdated rows
│   │           ├── plan.rs       # install previews
│   │           ├── sync.rs       # the three-pass traversal
│   │           ├── uninstall.rs
│   │           └── version.rs    # version resolution, staleness check
│   └── vendorfiles/          # binary `vendor`: clap derive, commander-compatible help/errors
│       └── src/
│           ├── main.rs       # exit codes, ERROR: prefix
│           ├── cli.rs        # clap derive + Commander error wording
│           ├── run/
│           │   ├── mod.rs        # command dispatch
│           │   ├── install.rs    # source resolution, entry merging, dry run
│           │   ├── login.rs      # device-flow prompts, browser and clipboard
│           │   ├── report.rs     # dry-run and pull request output
│           │   ├── search.rs
│           │   ├── config.rs     # list, config edit
│           │   └── completions.rs
│           ├── source.rs     # splitting an `install` operand into source and version
│           ├── spec.rs       # the command grammar, for help routing and operand counting
│           ├── help.rs       # help/version interception
│           └── help/*.txt    # help text captured from vendorfiles@1.4.2
└── xtask/                    # `cargo xtask release`
```

Rationale: the library never calls `process::exit` and never prints usage - it returns
`VendorError`. The binary owns the terminal contract (exit codes, help text, `ERROR:` prefix).
This is the only split that lets integration tests assert on behaviour without spawning
processes, while keeping exit-code parity in one small place.

## 3. Data & ownership model

### 3.1 Config file `files` array

The TS type is
`(string | { [input: string]: string | string[] | { [in: string]: string } })[]`.

```rust
pub enum FileEntry {
    Simple(String),                        // "dist/coloris.min.js"
    Mapped(IndexMap<String, FileTarget>),  // { "LICENSE": "COPYING", ... }
}

pub enum FileTarget {
    Rename(String),                        // "COPYING"
    ExtractList(Vec<String>),              // ["fzf"]                (archive, keep names)
    ExtractMap(IndexMap<String, String>),  // { "fzf.exe": "f.exe" } (archive, rename)
}
```

`IndexMap` everywhere: lockfile key order is observable output, and the TS `Object.assign`
merge order must be reproduced exactly (first insertion wins position, later value wins).

### 3.2 Workspace - the single owner

```rust
pub struct Workspace {
    pub config: VendorConfig,                          // { vendorFolder, singleLockfile, ... }
    pub dependencies: IndexMap<String, RawDependency>, // defaults already merged
    pub defaults: DefaultOptions,                      // the `default` block, for write-back
    pub file: ConfigFile,                              // path, format, newline, document
}
```

`Workspace` owns all config data for the process lifetime, inside a `Session` that pairs it
with the client:

```rust
pub struct Session {
    pub github: Arc<GitHubClient>,   // shared so download tasks can hold it
    pub workspace: Workspace,        // owns the editable configuration
    pub output: Output,              // Human, Json or Pr
    pub changes: Vec<Change>,        // version changes in config order
    // progress, installer trust and URL lookup state omitted
}
```

Operations *clone the single `RawDependency`* they act on (a handful of small `String`s)
rather than juggling a split borrow of `dependencies` against `file`. This keeps every
signature lifetime-free at a cost that is invisible next to a network round-trip, and turns
`&mut self` into the mechanism that serialises config writes (see §4) - no lock required.

Borrowed data is used where it is free and unambiguous: `&Dependency`, `&VendorConfig` and
`&Path` flow down into pure helpers (`dependency_folder`, `config_files_to_lock_files`). The
CLI selects the output mode on the session and renders JSON or a pull request body from the
changes accumulated before success or failure. JSON changes include release metadata when
available. Terminal styling and suppression of ordinary stdout messages are process-wide.

### 3.3 Config document (write-back)

Write-back must preserve keys the tool does not model (`package.json` has dozens), and the
comments and layout around them. `ConfigDocument` therefore edits the file through a lossless
syntax tree in each format:

```rust
pub enum ConfigDocument {
    /// JSON5 source, edited through `jsonc-parser`'s CST.
    Json(String),
    /// YAML source, edited through `yaml-edit`.
    Yaml(String),
    /// TOML: `toml_edit` document.
    Toml(Box<toml_edit::DocumentMut>),
}
```

JSON and YAML hold text and build their tree per edit. Both trees are `Rc`-based, so holding text
keeps `Workspace` `Send` and its `clone` a real copy. New YAML entries are written by
`yaml_emit` in the reference style; `yaml-edit` always indents an inserted block two columns past
its key, so the entry is emitted in two-space steps and widened to the file's step afterwards.

Mutation surface is deliberately tiny (four operations), which is what makes keeping the
three representations honest tractable:

* `set_dependency_version(name, version)`
* `set_dependency_value(name, key, value)`
* `upsert_dependency(name, &RawDependency)`
* `remove_dependency(name)`

Typed reads go through a canonical `serde_json::Value` produced at load time, so all three
formats share one validation path and one set of error messages.

### 3.4 GitHub client

```rust
pub struct GitHubClient {
    rest: octocrab::Octocrab,  // REST: releases, commits, search
    api: reqwest::Client,      // JSON the typed calls do not cover; counted against the quota
    download: reqwest::Client, // every byte download: no credentials, no gzip decoding
    token: Option<Token>,      // redacted in Debug
    releases: Mutex<IndexMap<ReleaseKey, Arc<OnceCell<Arc<Release>>>>>,
    raw_permits: tokio::sync::Semaphore, // bounds raw downloads across the run
    // quota accounting and endpoint roots omitted
}
```

Both reqwest clients have connect and read timeouts and refuse a redirect from `https` to
`http`. `send` adds the token only for GitHub's own roots, and charges every request to the API
root against the quota. An anonymous run downloads release assets from `browser_download_url`,
which is not metered, and every asset download is checked against the `sha256` digest GitHub
publishes for it, when there is one.

TLS is rustls with the aws-lc-rs provider, which reqwest's `rustls` feature and octocrab's
`rustls-aws-lc-rs` both select. It offers post-quantum key exchange (X25519MLKEM768).

The cache stores a `OnceCell` *per key* rather than a value, so the concurrent version-resolution
pass collapses duplicate lookups into one request instead of racing - the anonymous rate limit
is 60 requests an hour, so a duplicate is not free. `Arc<Release>` means cache hits do not clone
asset lists. The lookup also reproduces the TS quirk: a request for a tag is satisfied by any
already-resolved release of the same repository whose `tag_name` matches.

URL dependencies never touch `api`. They go through `GitHubClient::http()`, the credential-free
client. Version resolution dispatches on the dependency’s `Source`. For file transfers,
`Fetch::of` classifies an input as a repository file, repository selection, release asset,
or URL. The preview and download paths use that classification. `FileOutput` distinguishes
a single destination from archive members. `Placement` determines whether the result goes
to the dependency folder, font installation, or an installer.

### 3.5 Credential storage

There is no cross-platform keyring facade in the dependency graph. `keyring-core` supplies the
`Entry` API and exactly one store crate is compiled in per target, through
`[target.'cfg(target_os = "…")'.dependencies]`:

| Target | Crate | `persistence()` |
| --- | --- | --- |
| Windows | `windows-native-keyring-store` | `UntilDelete` |
| macOS | `apple-native-keyring-store` (`keychain`) | `UntilDelete` |
| Linux, first choice | `zbus-secret-service-keyring-store` | `UntilDelete` |
| Linux, fallback | `linux-keyutils-keyring-store` | `UntilReboot` |
| other | - | store unavailable |

Linux is the only target with a choice to make, and it is made at runtime: the Secret Service
persists to disk but needs a daemon that headless boxes, minimal containers and WSL usually
lack, so `native()` tries it first and falls back to keyutils. The `zbus` implementation is
used rather than the `dbus` one because it is pure Rust - `cargo tree` shows no libdbus - and
its `rt-async-io-crypto-rust` feature drives zbus's blocking API on its own async-io executor,
so it never interacts with the tool's tokio runtime.

Two consequences worth being deliberate about:

* The `keyring` facade would compile every backend's glue on every target and, on Linux, link
  libdbus for a Secret Service backend this tool does not use. Nothing here needs a system
  library on any platform now.
* `github::credentials::transience_warning` reads the chosen store's own `persistence()`, so
  landing on the keyutils fallback tells the user their token will not outlive a reboot at the
  moment it is stored, rather than by looking anonymous later. Nothing hard-codes which store
  that is: the warning follows whatever `native()` actually opened.

`credentials` builds entries from a store handle it owns (`CredentialStoreApi::build`) rather
than registering one with `keyring_core::set_default_store`. That keeps a process-global - and
its initialise-before-first-use ordering hazard - out of the design; the store opens lazily,
once, behind a `OnceLock`.

Keyring access is blocking IPC (on Linux it can prompt to unlock), so the CLI reaches it
through `auth::resolve_token_async` and `auth::logout`, which hop to the blocking pool.

### 3.6 Errors

`VendorError` (thiserror) in the library. Every variant's `Display` opens with the exact string
the TS tool prints after the `ERROR: ` prefix. The departures to its *wording* are §6.18, 19
and 22, and all of them *add* - a cause, a hint, a name - below a first line left unchanged,
which is why `brief` takes only that line for the display's rows. (§6.20 and 21 are about which
failures get reported and when, not about what any sentence says.) `vendorfiles` uses
`anyhow` at the boundary and renders `\x1b[31mERROR: {e}\x1b[0m` to stderr, exit 1.

## 4. Concurrency

`Session::install` and `Session::sync` both call `run_plans`. Sync and its dry run use
`Session::plans` to select the same dependencies and mode. Both single-install preview and
execution call `prepare`. The preview and cleanup code use the same removal calculation.
Uninstall also plans its removals before executing them.

| Stage | Owner | Ordering |
| --- | --- | --- |
| Resolve and prepare | `Session` | Resolve versions concurrently, then prepare each dependency in config order. |
| Expand and download | `ops::expand`, `ops::fetch` | Limit concurrent expansion and downloads to eight dependencies per phase. |
| Commit | `Session::commit` | Await downloads in config order, write config and lockfiles, and settle each progress row. |

Before a dependency's old files are cleared, its lock entry is marked `pending` and lists the
files the install may write as well. `commit` writes the finished entry last. A run that stops in
between leaves a pending entry, which reads as stale, so the next install clears everything the
interrupted one touched and the lockfile never vouches for unfinished files. The config and the
lockfile are written to a file beside them and renamed into place, so a write that is cut short
leaves the old contents.

Each download task owns its prepared dependency and shares the GitHub client and progress
reporter. The ordered commit takes `&mut Session`, so only one dependency can update the
workspace at a time. Later downloads can continue while an earlier result is being committed.

Within a dependency, plain files download concurrently and then release assets do - the two
`Promise.all` batches in `commands.ts`. Their log lines come back in declaration order instead
of completion order, a strict narrowing of what the TS tool could emit.

On the first error, remaining download tasks are aborted, so nothing downloads that will never
be committed.

Every check that can stop an install without writing anything (`Prepared::preflight`) runs for
every dependency before any is cleared. A dependency whose folders and lockfile no other one
touches then clears its old files on its own task, just before its download, so a failed delete
elsewhere never leaves it removed. Dependencies that share a folder or a lockfile clear up front,
in config order, as before.

A mutating command holds an advisory lock named after the config's path, in the temporary folder,
so two `vendor` runs on one config take turns. Staged writes get a name unique to the process and
write.

Downloads stream to disk (`reqwest` byte stream → `tokio::fs::File`), and archives extract from
there as streams. Nothing is buffered whole in memory.

Measured against `vendorfiles@1.4.2` on a config with 8 dependencies:

| | TypeScript | Rust |
| --- | --- | --- |
| `sync` (nothing downloaded yet) | 3127 ms | 893 ms |
| `sync` (everything up to date) | 721 ms | 66 ms |
| `outdated` | 3426 ms | 908 ms |
| `--version` | 706 ms | 54 ms |

### 4.1 Reporting

`progress` owns the display. Each dependency holds an `Arc<progress::Dependency>` - shared
because the download task and the ordered `commit` describe the same line. `fsx::stream_to_file`
advances that line per chunk, so it tracks bytes actually written.

The display is a fixed region at the bottom of the terminal, drawn with ratatui's inline viewport
and redrawn from a snapshot of `RunState` on an 80 ms tick. Four modules, one of which touches a
terminal:

| Module | Responsibility |
| --- | --- |
| `state` | `RunState`, `Stage`, row assignment, byte accounting. Plain data. |
| `view` | `view(&RunState, tick, area, buf)` - pure, so frames are asserted cell by cell in tests. |
| `driver` | The render thread: owns the `Terminal`, ticks, inserts lines above, tears down. |
| `ansi` | Parses our own SGR strings back into ratatui text. |

The region is `5 + rows` lines and at most `REGION_WIDTH` columns: frame, summary bar, worker rows,
rule, footer. `rows` is fixed once, after staleness is known, at
`min(MAX_CONCURRENT_DOWNLOADS, stale, rows_that_fit(terminal))`; at zero - `outdated`, or a project
already up to date - the rule and footer go and the box is three lines.

Rows are places, not a list. `RunState::assign` gives a dependency a row and it keeps that row
until it has nothing left to show; a freed row is refilled in place and an empty row stays empty,
so no row moves for an event that concerned another. Empty rows are filled by `Stage::priority` -
committing, then active, then waiting, then settled - and then by config order. Anything in flight
without a row is counted in the footer.

A settled dependency reports on its own row; its outcome line is held until `Reporter::end` prints
them all as the region comes down. Emitting them as they happen pushes the region a row down the
screen each time, since `insert_before` only scrolls above the region when the region already sits
on the last row. Warnings and errors still go up immediately.

Every terminal write goes through `print_out` or `print_err`, which hand the line to the render
thread; a raw `println!` lands wherever the cursor happens to be. `driver::wipe` returns the cursor
to the region's first row after clearing, since `Terminal::clear` leaves it at the bottom.

Animation requires **stdout** to be a terminal and human output to be enabled. Stdout rather than stderr is
forced: anchoring an inline viewport asks for the cursor position, and crossterm sends that query to
stdout whatever the backend holds. When it does not animate, a dependency buffers its `INFO:` lines
and flushes them as it settles, so piped output keeps the bytes and ordering it had before the
display existed.

The region is wiped and the cursor restored on every exit - `end()` on each of `sync`'s error paths,
a `Drop` on the driver, and a panic hook, since `draw` hides the cursor.

Within a dependency, `record` notes destinations after each batch of transfers joins rather than
as each one lands, so the piped record follows the `files` array even though the network decides
completion order. `ui` routes every line through the render thread, so a warning arriving
mid-run appears above the region instead of being overwritten.

## 5. Parity contract

Verified against the installed `vendor@1.4.2` binary in isolated fixtures:

* Exit codes: `0` success, `1` for *every* failure including argument-parse errors
  (clap's default `2` is overridden).
* Argument errors use commander's wording: `error: unknown command 'x'`,
  `error: unknown option '--x'`, `error: missing required argument 'url/name'`.
* Bare `vendor` prints the root help to **stderr** and exits 1.
* ANSI colors are emitted unconditionally (no tty/`NO_COLOR` detection) - the TS tool
  hard-codes the escapes.
* `INFO`/`SUCCESS` and the `outdated` listing go to stdout; `WARNING`/`ERROR` to stderr.
  `--pr` suppresses `INFO`/`SUCCESS`/`WARNING` only.
* Lockfile: 2-space JSON, key order `repository, version, files`, trailing `\n` on install,
  **no** trailing newline when rewritten by `uninstall`.
* Config write-back: original indentation and final newline preserved; JSON via
  `serde_json` with detected indent; YAML via block style; TOML via `toml_edit`.
* `{version}` substitution uses the first `\d+\.\d+\.\d+` match in the tag, else the tag with
  leading `v`s stripped.

### 5.1 How it was verified

Every claim above was checked by running the installed `vendorfiles@1.4.2` binary and this
build over identical fixtures in isolated temp directories, then diffing stdout, stderr, exit
code and the complete resulting file tree (including binary payloads). Covered:

* all seven help screens, every alias, `help <topic>`, and `-v`
* every argument-error form Commander produces, and bare `vendor`
* `sync` / `sync -f` / `outdated` / `update` / `update <name>` / `update --pr` / `install`
  (URL, `owner/repo`, search) / `uninstall`, run repeatedly to catch idempotence drift
* JSON (2-space and tab), YAML, TOML and `package.json` configs, including write-back
* `default` / `defaultVendorOptions`, `hashVersionFile` (`true`, path, `false`), `releaseRegex`,
  `locked`, `vendorFolder` overrides, `{vendorFolder}`, and `../` outputs
* release assets, tar.gz and zip extraction, nested archive members with `{version}`, and the
  zip-based `.crx`/`.xpi` packages
* multi-dependency lockfiles, the trailing-newline asymmetry, and lockfile deletion
* failure paths: missing repository file, missing release asset, nonexistent repo, bad tag
* an unsorted three-dependency cold `sync` to prove log lines stay grouped per dependency and
  in config order under the concurrent pipeline

## 6. Deliberate deviations

1. **`install <new-dep>` works.** The TS tool throws `TypeError: Cannot read properties of
   undefined (reading 'match')` when installing a repo that is not already in the config -
   it discards the CLI-provided URL and files. The Rust port implements the documented
   behaviour: install the files and add the dependency to the config.
2. **Auth header.** The TS tool passes `Authorization` as an endpoint *parameter*, so it
   ends up as a query field and the download requests are effectively anonymous. Rust sends
   a real `Authorization: Bearer` header.
3. **Keyring storage is plaintext** in the OS credential store (Windows Credential Manager /
   macOS Keychain / Secret Service) instead of the TS tool's hostname-derived AES-CBC blob.
   Same service/user (`vendorfiles-cli` / `github_token`); a value that cannot be a GitHub
   token is treated as absent so a TS-era entry degrades to "not logged in" rather than 401.
4. **Comments and layout survive** write-back in every format; the TS tool re-serializes the
   whole file and drops them. Every JSON config is read as JSON5, and `vendor.json5` is
   discovered after `vendor.json`. Removing a dependency collapses the trailing blank lines
   that would otherwise accumulate.
5. **Failures the TS tool never handled** - a nonexistent tag, for instance - print the message
   the source already had for them and exit 1, instead of dumping an unhandled Octokit
   rejection and exiting 127.
6. **`vendor login` and `vendor logout` need no config file**, and **`vendor update <name>` honours the `default`
   block** (the TS tool read the un-merged config entry there and reported "No repository
   found").
7. **`vendor install owner/repo` keeps a configured dependency's own repository URL** rather
   than rewriting it to the URL the shorthand expands to.
8. **`releaseRegex` compiles with `fancy-regex`**, so JavaScript patterns using lookaround keep
   working.
9. **`-p`/`--plain`** turns the live display off, and is the reason `--pr` no longer has a short
   form - a global flag that means one thing everywhere is worth more than the letter the
   reference spent on `update`'s only option. The two help screens differ from the captured
   reference by exactly those two lines; `tests/fixtures/help` keeps the reference text and the
   test applies the delta, so both stay checkable.
10. **Root options are global**, so `-c`/`--config` and `-p`/`--plain` are accepted on either side
   of the subcommand; Commander only reads them before it. `CommandSpec::option_for` falls back to
   `ROOT_OPTIONS` for this reason - without it the operand scanner counts a root option's value as a
   positional and misreports the count in `too many arguments`. `-c` also **requires** its value,
   where the reference declares `[file/folder path]`: an optional value would let `-c` claim the
   next word after a command that takes names, and naming the option is only ever a request for a
   specific config. Help says `<file/folder path>` accordingly.
11. **`vendor` can vendor itself.** `install` resolves a few names without a search - `vendorfiles`,
   `vendorfiles-rs`, `vendor` - to an entry for this repository's release asset, rooted at the
   directory holding the running binary (`crates/vendorfiles/src/known.rs`). When a download's
   destination *is* the running executable, `fsx::replace_running_executable` stages it alongside
   and hands the swap to `self-replace`, because the image is locked on Windows and unsafe to
   overwrite anywhere; `remove_previously_installed` skips it for the same reason. The staged file
   is given the running binary's mode, since the crate does not document what it does with
   permissions.
12. **Programs installable by name.** `registry.yml` at the repository root maps a name or alias to
   a repository and a per-host release asset, fetched from `raw.githubusercontent.com` (no API rate
   limit, and an `ETag` for cheap revalidation) and cached for a day, so the usual `add` makes no
   request. `install`, `search` and `completions` read it; an unreachable registry warns and falls
   through to the search in `install`, and `completions` leaves the names out.
   `{target}`/`{ext}`/`{exe}` are expanded from the *host key being resolved* rather than from
   `cfg!`, which is what lets one machine validate every platform's entry in CI. An entry describes
   either a release asset (extracted, or taken as-is when it names no `member`) or a repository
   `path`; `releaseRegex` picks the tag train. Entries carry no `vendorFolder` and refuse unknown
   keys, so remote data cannot decide where files land. Two gates: every pull request checks the
   file parses and resolves, and the `registry` workflow checks the named assets exist and that one
   platform's `member` is really inside its archive - neither of which the offline half can know.
13. **Credential storage is a native store per platform** (§3.5). On Linux without a keyring
   daemon the token lands in keyutils rather than the Secret Service, where neither tool sees
   the other's token, and `login` warns that it will not survive a reboot.
14. **`install` takes any number of sources**, so `vendor add rg fd` adds both, and the version
   moved out of the reference's second operand into `source@version`. The `@` separates only
   when it falls after the last `/`, which leaves a userinfo URL intact;
   `crates/vendorfiles/src/source.rs` owns that splitting and nothing else. Sources are installed
   in turn and the first failure stops the run, like the `update <names>` and `uninstall <names>`
   loops - an install writes the config as it goes, so what did happen stays recorded. Two
   argument checks run before any of it, so a mistake never lands half a run: `-n`/`--name` and
   `-f`/`--files` each describe one entry, so passing either alongside more than one source is
   rejected rather than guessed at, and a version-shaped operand after the first is named as the
   reference's old syntax (`did you mean 'owner/repo@v1.0.0'?`) rather than searched for. A lone
   one is left to the search: there is nothing in front of it to suggest attaching it to.
   `install`'s two help screens therefore depart from the captured reference as well; the
   fixtures keep the reference text and the test applies the delta, exactly as for `--plain`
   in §9.
15. **`vendor config|cfg`, `vendor list|ls` and `vendor logout`**, which the reference has none of. `config`
   prints the resolved config path alone - no `INFO:` prefix, so `$EDITOR "$(vendor config)"`
   composes - and `config edit [editor]` opens it. Both resolve the path through
   `Workspace::locate`, which runs the same search as `Workspace::load` but stops before parsing:
   a config that no longer loads is exactly when its path is worth asking for, and `config edit`
   is how it gets repaired. `list` (also spelled `config list`) prints the dependencies as a
   `name`/`version`/`repository` table in config order, reading the file and nothing else - no
   credential lookup, no display. `logout` deletes the entry `login` wrote and nothing else: the
   reference tool's entry is not ours to remove, so a token still readable from it is reported
   instead, as is a `GITHUB_TOKEN` that would keep outranking the keyring anyway. These commands
   have no fixture to check against, so `spec.rs` tests instead that every entry in `COMMANDS`
   appears in the root help in table order.
16. **Only `$EDITOR` falls through.** `config edit` has three candidates - the editor named on the
   command line, `$EDITOR`, and the operating system's own association - but an editor named on
   the command line is what the user asked for, so a failure there is reported rather than papered
   over by opening something else: being told `nano` is not installed beats having a different
   editor appear. `$EDITOR` describes the session rather than this command and can be stale in a
   way its owner would route around, so a value that will not *start* warns and hands on. An
   editor that starts and then exits non-zero never falls through either way - the file was
   opened, so there is nothing left to try - which is why `EditorError` separates "not started"
   from "exited".
17. **Editor settings are split like a shell would split them** (`split_editor_command`). Three
   shapes have to survive: `code --wait`, which is why the value is split at all; a bare path
   containing spaces, which splitting would turn into an attempt to run `C:\Program`; and the two
   together, `"C:\Program Files\...\code.exe" --wait`. Quotes settle the third, and the second
   cannot be told from the first by looking at it, so the filesystem breaks the tie - a value that
   names an existing file is the program and takes no arguments.
18. **A failed request is never reported as something missing.** The reference catches every
   failure of a release lookup alike, so an empty version comes back whether the repository has
   no release or the request was refused. That turns a bad `GITHUB_TOKEN` into "Could not find a
   version" under `outdated` and `Release "v1.7.0" was not found` under `sync` - two sentences
   about versions, for a problem that has nothing to do with them. Here only the answers GitHub
   actually gives to that question are treated as answers: a `404`, or a `releaseRegex` that
   matched nothing (`means_no_release`). Every other failure - `401`, an exhausted quota, a `503`,
   a dropped connection - is reported as itself, and `401` has a message of its own naming
   `GITHUB_TOKEN` and `vendor login`. The same rule governs the lookups in `github`
   (`unless_the_request_failed`), which is why a refused token no longer arrives as a missing
   release.
19. **A refused request quotes what GitHub said about it**, so `RequestFailed` carries a `message`
   beside its status and renders `Request failed with status 403: Resource protected by
   organization SAML enforcement`. The number alone is not something to act on - a `403` is a
   SAML-gated organization, a fine-grained token missing one permission, or a secondary rate
   limit, and they need three different things done about them. GitHub's own body separates them,
   and the reference throws it away. `GitHubClient::send` reads it (headers first: the body read
   consumes the response), `one_line` bounds it because it is remote text on a terminal row, and
   an empty message renders the old sentence unchanged - no dangling colon. Two things fall out:
   the `octocrab` route stops dropping `gh.message`, and *secondary* rate limits are finally
   recognised, having been a `403` that leaves `x-ratelimit-remaining` alone and so is invisible
   to the header test.
20. **A dependency's failure is reported by the stage that owns it**, and names the dependency in
   the plain path. The reference prints nothing per dependency when a run fails, which is
   survivable on a terminal - the row carries the name - and not in a log, where the `ERROR:` line
   is all there is and a message like a refused token names no repository. So `Dependency::failed`
   writes `ERROR: {name}: {reason}`, mirroring the row it stands in for. Reported *where the name
   is still in scope*, which is not where the error surfaces: `download` runs on its own task and
   `sync` awaits a `Result<Prepared>` whose `Err` side has no name in it at all, so `download`,
   `commit` and the version lookup each mark their own row (`blame`) rather than leaving it to a
   caller that cannot. Before this, a failed download in `sync` settled no row and wrote no line.
21. **A delete that cannot be done stops the uninstall.** The reference deletes on a best-effort
   basis, and so did this: every delete was `let _ =`, so `uninstall` printed
   `SUCCESS: Uninstalled x` and exited 0 with the file still on disk - having removed the config
   entry and lockfile that were the only record of it. On Windows that is the ordinary case, not
   a corner: a running executable refuses deletion with `os error 5`, and putting executables on
   `PATH` is most of what the tool does. Deleting is treated as being asked for a *state*, so a
   file that is already gone still counts as deleted - the case the best-effort handling existed
   for, now handled inside `delete_file_and_empty_folders` - and anything else stops the run with
   the config untouched, so closing the program and running it again finishes the job. The
   lockfile and empty-folder cleanup stay best-effort, since by then nothing they record is
   untrue.
22. **Errors say more than the reference's, always underneath its wording.** `CannotExtract` kept
   only "check that it's either a zip | tar | tar.gz", so a full disk, a held-open file and a
   genuinely corrupt archive were one sentence; it now carries its source, which is what let
   `stream_to_file` drop the `report_failures` flag whose single `false` caller existed to
   produce that sentence by losing the reason. `DeleteFailed` exists because a failed delete was
   reported as `ReadFile` - "Could not read" about a file being removed. `RepositoryNotFound`
   exists because a mistyped `repository` arrived as a complaint about a file at an empty
   version; `repository_exists` is asked only after a download has already failed, so it costs a
   request on a failing path and none on the ordinary one. `SaveFailed` and `DeleteFailed` add a
   line naming the likely cause when Windows reports `os error 5` or `32`. And the version clause
   of `FileDownloadFailed` is omitted when there is no version, rather than ending the sentence
   on "with version " and nothing else.
23. **`{version}` expands everywhere in a path.** The reference replaces only the first occurrence,
   so `a-{version}/b-{version}.zip` kept a literal `{version}` in its second half and could never
   match a real file. `{vendorFolder}` and `{release}/` still replace the first occurrence only.
24. **`install` refuses a repository the config already vendors under another name**, unless `-n`
   asks for a second entry. The reference borrows that entry's files and version and, when the
   version already matches, writes the lockfile and never the config. A second entry borrows files
   only. A name that already holds another repository is refused too, where the reference keeps
   the entry's own repository and installs that one instead. A locked entry is refused, as
   `update` refuses it. The lockfile is written only alongside a config that describes the same
   install.
25. **Installers.** A dependency with `install: installer` downloads its one file into a temporary
   folder, runs it silently in `commit`, and deletes it. Running in `commit` is deliberate: commits are
   already ordered and sequential, so installers run one at a time while later downloads carry
   on, and two never fight over the Windows Installer lock or raise UAC prompts at once. The lock
   entry keeps `files` empty and records an `installed` block instead. It holds the type and the
   Apps & Features key the install created, found by diffing every `Uninstall` key before and
   after. The key may appear a moment after the installer exits, so vendor looks again for up to
   four seconds.
   The uninstall command is read from that key when needed, since upgrades rewrite it. An MSIX
   package is tracked by its identity name. `needs_update` treats a program removed through
   Settings as stale, so `sync` reinstalls it.
   An installer cannot replace a running program's files and often exits 0 regardless, leaving
   the old program under an updated Apps & Features entry. So before it runs, vendor looks for
   processes started from the existing install's folder. It refuses while one runs, unless
   `vendorConfig.relaunchPrograms` or the entry's `install.relaunch` says to relaunch. Then it
   closes them through the Restart Manager and starts them again afterwards, even when the
   install fails. After it runs, a program whose file version is unchanged and is not the release
   fails the install. That file version only counts when it agreed with the entry's
   `DisplayVersion` beforehand, since some programs never bump it.
   An entry that already holds the release is recorded without running anything. Every check
   must pass, and any doubt runs the installer. Both the entry and the program's file version
   must name the release, the key must have the shape the installer type writes (`_is1` for
   Inno, a product code for MSI), a requested scope must match the hive, and the entry gives no
   `args`. `sync --force` always runs it.
   Installers launch through `ShellExecuteExW`, the one launcher that honours an executable's
   manifest and raises UAC for an installer that needs admin. That needs `unsafe`, so the crate
   moved from `forbid(unsafe_code)` to `deny`, with one module allowed. Inno and NSIS uninstallers
   copy themselves to the temporary folder and exit, so an uninstall waits for any process that
   started during it and runs from there. A dialog the silent switches cannot suppress then shows
   as an uninstall still running, not a finished one.
   An MSI with no `scope` is elevated unless its own properties declare a per-user install
   (`ALLUSERS` unset on a package whose summary needs no elevation, or `ALLUSERS=2` with
   `MSIINSTALLPERUSER=1`). A standard user who answers UAC with an administrator's credentials
   runs the installer as that administrator, so anything it writes to `HKCU` lands in the
   administrator's hive. vendor then finds no Apps & Features entry and warns that it cannot
   track the install.
   Running an installer runs downloaded code, so only the user's own config runs one by default.
   That is the config `-c` names, or `VENDOR_CONFIG` or `DEFAULT_VENDOR_CONFIG` points at
   (`ConfigFileSettings::personal`). A config found by
   searching needs trust (§26), so `git clone && vendor sync` runs no installer unasked.
   A lockfile travels with its project, so it never authorizes anything destructive outside the
   dependency folder. vendor keeps a local ownership record per dependency, keyed on a hash of
   the canonical config path and the dependency's name (`ownership.rs`, under
   `%LOCALAPPDATA%\vendorfiles` or `$XDG_STATE_HOME/vendorfiles`). It lists the Apps & Features
   key, MSIX family or Linux package an install created, the Start-menu shortcuts written, and
   the fonts registered. `uninstall` runs an uninstaller only when that record names the program;
   otherwise, and for an `installed` block written on another system, it forgets the program
   with a note. A program vendor found installed, or only upgraded, is tracked in the lockfile
   but never recorded, so it stays the user's. Moving the workspace loses its records, and vendor
   then leaves those things alone. Installs from builds before the record existed are treated
   the same way: unowned, with the note saying so. Writing files has its own gate,
   in §26.
26. **A project's config and lockfile stay inside the project.** The reference takes every path at
   its word, so a cloned `vendor.yml` could write `~/.bashrc`, and a committed lockfile could make
   a stale install delete it. The trust model:
   * The user's own config (`personal`, §25) is trusted, and so is any config given
     `--trust` for that run. Its paths are taken at their word, as before.
   * Any other config may write only inside the folder that holds it, and may run no installer.
     `Prepared::preflight` computes a `trust::Need` per dependency with work to do: the outside
     dependency folder, lockfile and outputs (a path under another listed one is dropped), or
     the installer's source. A need refuses with `VendorError::Untrusted`, carrying a
     `TrustRequest`, before anything is cleared. `sync` gathers every dependency's need into
     one request. Fonts default to the user's font folder, so a cloned font dependency needs
     trust too.
   * Core never prompts. The CLI catches `Untrusted`, and when it can ask (stdin and stderr are
     terminals, no `--plain`, `--json` or `--pr`) it lists the outside paths and installers once.
     A yes calls `TrustRequest::record`, then runs the same core operation again. The rerun is
     safe because nothing before preflight writes: version lookups and archive expansion only
     touch temporary folders, and the config and lockfile are written in `commit`. Commands that
     loop (`install a b`, `update a b`, `uninstall name:variant`) retry only the operation that
     failed. `uninstall` never asks, since it only skips what an untrusted config cannot vouch
     for. `--dry-run` never asks; `InstallPlan::untrusted` and `PlannedInstaller::Refused` show
     what would need trust.
   * A yes is kept in the dependency's ownership record (§25) as `trusted`, a SHA-256 of the
     sorted outside paths and the installer's source. A later need with the same hash passes
     preflight without asking. Any change, like a pull that adds a path, asks again. Keyed per
     dependency rather than per config, so updating one dependency does not invalidate another's
     answer. A recorded trust lifts only this gate: `delete_root` still treats the config as
     untrusted. `VENDOR_STATE_DIR` relocates the state folder, which the tests use.
   * A lockfile is data anyone can commit, so it never authorises a delete outside the folder it
     describes. `lockfile::delete_root` honours a recorded `savePath` only when it is the
     dependency's current folder, lies inside the config's folder, or the config is trusted.
     An output that climbs out of that folder, or is absolute, is deleted only when the config
     declares the same path too. `clear_previous` and `uninstall` both go through this rule.
