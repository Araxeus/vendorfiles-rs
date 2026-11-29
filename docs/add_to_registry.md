# Adding to the registry

The registry is the list of programs that `vendor add <name>` knows by name. It lives in
[`registry.yml`](../registry.yml) at the root of this repository.

To add a program, open a pull request with a new entry. Once it is merged, `vendor add <name>`
works for everyone. No new release of vendorfiles is needed.

## A basic entry

Most programs need only a few lines. This is the entry for `fd`:

```yaml
  fd:
    description: "Fast, user-friendly alternative to find"
    aliases: [fdfind, fd-find]
    repository: https://github.com/sharkdp/fd
    asset: "{release}/fd-v{version}-{target}{ext}"
    member: "fd-v{version}-{target}/fd{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
      macos-aarch64: aarch64-apple-darwin
      linux-x86_64: x86_64-unknown-linux-gnu
```

| Field | What it holds |
| --- | --- |
| `description` | One short line on what the program does |
| `aliases` | Other names `vendor add` accepts for the program |
| `repository` | The program's GitHub repository |
| `asset` | The release asset to download |
| `member` | The file to take out of that asset |
| `targets` | The hosts the program supports, each mapped to its `{target}` |

`vendor search` matches the words in `description`, so use the words someone would search for.
The `gdu` entry says "disk usage", which is how `vendor search disk` finds it.

Three placeholders fill in the host's details:

| Placeholder | Becomes |
| --- | --- |
| `{target}` | The value the host maps to in `targets`, like `x86_64-pc-windows-msvc` |
| `{ext}` | `.zip` on Windows and `.tar.gz` elsewhere |
| `{exe}` | `.exe` on Windows and nothing elsewhere |

If a project's asset names don't follow one pattern, give each host its own `asset` and `member`
instead. The `ox`, `herdr` and `programz` entries below do this.

## Programs that ship a bare binary

Some projects publish the executable itself instead of an archive. Leave `member` out for these.
Use `as` when the file's name is not the command you would type.

```yaml
  ox:
    repository: https://github.com/curlpipe/ox
    targets:
      windows-x86_64:
        asset: "{release}/ox.exe"
      macos-x86_64:
        asset: "{release}/ox-macos"
        as: "ox"
```

A Linux AppImage is one of these. It is a single executable that carries its own files, so vendor
saves it like any other binary and marks it executable. Name it with `as`, since its file name
carries the version.

## Programs that need more than one file

Some executables can't run alone. Give `member` a list, and every path in it keeps its folders
instead of being flattened to a file name.

`herdr.exe` is one of these. It loads the `conpty/` folder shipped next to it, and that folder
holds two builds of `OpenConsole.exe`. Without their folders, the two would overwrite each other.

```yaml
  herdr:
    repository: https://github.com/herdrdev/herdr
    targets:
      windows-x86_64:
        asset: "{release}/herdr-windows-x86_64.zip"
        member:
          - herdr.exe
          - conpty/conpty.dll
          - conpty/x64/OpenConsole.exe
          - conpty/arm64/OpenConsole.exe
      linux-x86_64:
        asset: "{release}/herdr-linux-x86_64"
        as: herdr
```

## Programs that need a whole folder

A toolchain or editor can need thousands of files beside its executable. End `member` with `/` to
take a whole folder, and list its commands in `bin`. The folder then lands in `libexec/<name>/`,
and each command gets a link at the top of your vendor folder:

```yaml
  helix:
    repository: https://github.com/helix-editor/helix
    bin: ["hx{exe}"]
    targets:
      windows-x86_64:
        asset: "{release}/helix-{version}-x86_64-windows.zip"
        member: "helix-{version}-x86_64-windows/"
```

- `bin` paths are relative to the folder `member` takes. `{exe}` adds `.exe` on Windows, where a
  command may also be a `.cmd`, `.bat` or `.ps1`.
- A host whose tree is laid out differently sets its own `bin`, which replaces the program's, as
  `python.exe` on Windows does beside `bin/python3` elsewhere.
- Leave `bin` out for a folder that holds only a few files to run, like OpenSSH's. Its files land
  at the top of the vendor folder, so the archive's versioned folder drops out, as it does for one
  file.
- `./` takes every file in the archive, for one that has no top folder.
- A `*` or `?` takes every file that matches, like `"*.dll"`.
- In a list, a folder or pattern keeps its path from the archive root.
- In a map, a folder or pattern goes to a destination that ends in `/`, like `"include/": "include/"`.

`vendor update` replaces the folder's files, and deletes the ones the new release no longer has.

An entry with `install: installer` runs it on Windows hosts only. Other hosts keep their files, so
one entry can run go's `.msi` on Windows and take go's folder, with `bin`, everywhere else.

`install: font` installs the files as fonts on every host. `shortcut` adds a menu entry, as in a
config. Its paths are the files the entry writes, inside the tree for a `bin` entry, and `{exe}`
works in them. `install: package` stays out of the registry, since a target names no
distribution.

CI downloads each entry's archive to check its members. For an archive too large to fetch on every
run, put `# ci: skip-archive-check` on its own line just above the program's name. CI still checks
that its assets exist.

## Renaming files and using several assets

Give `member` a map to choose where each file goes. That's how a file buried deep in the archive
arrives under the name you want.

When a release splits what one host needs across several assets, list them under that host.

```yaml
  programz:
    repository: https://github.com/example/programz
    targets:
      windows-x86_64:
        - asset: "{release}/programz-win.zip"
          member:
            x64/programz.exe: program.exe    # renamed out of a subdirectory
            data.bin: data.bin               # taken as it stands
        - asset: "{release}/programz-extra.dll"
```

A few rules apply to `member` and `as`:

- Every path is relative to the archive root, on both sides of a map. A path that climbs out of
  the archive is refused.
- `as` renames one downloaded file. It is refused next to a `member` list or map, because those
  name several files.
- A single `member` lands under its file name, so the archive's versioned folder doesn't end up in
  your vendor folder.

An `asset` with `*` or `?` is a glob pattern, for projects whose asset names don't follow the tag.
It must match exactly one asset, and CI fails when it matches several. A pattern with no `member`
needs `as`, because the name it matches changes every release:

```yaml
      windows-x86_64:
        asset: "{release}/WinMerge-*-x64-PerUser-Setup.exe"
        as: WinMerge-Setup.exe
```

## Repositories with more than one kind of release

Some repositories publish releases for several programs. `releaseRegex` says which tags belong to
yours. The Bitwarden SDK repository, for example, tags its CLI releases `bws-v1.2.3`:

```yaml
  bitwarden-secrets-cli:
    aliases: [bws]
    repository: https://github.com/bitwarden/sdk
    releaseRegex: '^bws-v\d+\.\d+\.\d+$'
    asset: "{release}/bws-{target}-{version}.zip"
    member: "bws{exe}"
    targets:
      windows-x86_64: x86_64-pc-windows-msvc
```

## Files from the repository itself

To vendor a file from the repository instead of a release asset, use `path`. With
`hashVersionFile: true` the file is tracked by commit, so it needs no `targets`.

```yaml
  some-theme:
    repository: https://github.com/example/themes
    path: themes/example.json
    hashVersionFile: true      # track the file by commit; no `targets` needed
```

A file that works in one place only, like an agent skill, names that place with `vendorFolder`. It
must be a folder under the home folder, and needs `version: 3`:

```yaml
  vendor-skill:
    repository: https://github.com/Araxeus/vendorfiles-rs
    path: .agents/skills/vendor/SKILL.md
    hashVersionFile: true
    vendorFolder: ~/.claude/skills/vendor
```

## Programs that aren't on GitHub releases

A program that ships from its own site sets `url` instead of `repository`, and `latest` for
where its latest version comes from. Its assets are URLs, usually `{url}` or `{url}/...`:

```yaml
  filepilot:
    description: File manager for Windows
    url: https://filepilot.tech/download/v{version}
    latest: { url: https://filepilot.tech/download/latest, regex: 'v(\d+\.\d+\.\d+)' }
    targets:
      windows-x86_64: { asset: "{url}", as: FPilot.exe }
```

- `latest` can be a page, a URL that redirects to a versioned file, or a `.git` repository
  whose newest tag is the version.
- `latest.regex`, `latest.selector` and `latest.json` pick the version out of a page. The
  README section "Downloading from other sites" explains each.
- A `url` program takes no `path`, `releaseRegex`, `hashVersionFile` or `{release}/` assets.
- The first `url` program raises `version` at the top of `registry.yml` to `3`. Older builds then
  say to update instead of failing on a key they don't know.

CI checks it the same way as a GitHub program: it looks the version up through `latest`, then
requests every host's asset.

## Programs with variants

A project that ships one archive per variant, like a font per archive, gets one entry instead of
one per variant. `variants` names an example, and `{variant}` stands for whatever the user types
after `name:`. `flavors` maps the part after `/` to `{flavor}`, with `""` for a bare variant:

```yaml
  nerd-font:
    description: Nerd Fonts, one family per variant
    repository: https://github.com/ryanoasis/nerd-fonts
    variants:
      example: JetBrainsMono
      flavors: { "": NerdFont, Mono: NerdFontMono, Propo: NerdFontPropo }
    asset: "{release}/{variant}.tar.xz"
    member: ["{variant}{flavor}-*.ttf"]
    install: font
```

`vendor add nerd-font:JetBrainsMono/Mono` then fetches `JetBrainsMono.tar.xz` and takes
`JetBrainsMonoNerdFontMono-*.ttf`. A variant needs `version: 3`.

## Testing your entry

[`registry.schema.json`](../registry.schema.json) describes the format, and `registry.yml` points
at it. An editor with YAML language-server support therefore flags a wrong field or a malformed
host key as you type, before CI and before the pull request.

Then try the entry. `--dry-run` shows what `vendor add` would put in your config. It doesn't
contact GitHub or touch a file, so it's the quickest check:

```bash
VENDOR_REGISTRY=./registry.yml vendor add <name> --dry-run
```

```console
$ vendor add bws --dry-run
INFO: bitwarden-secrets-cli would be added as:
{
  "bitwarden-secrets-cli": {
    "repository": "https://github.com/bitwarden/sdk",
    "files": [
      {
        "{release}/bws-x86_64-unknown-linux-gnu-{version}.zip": {
          "bws": "bws"
        }
      }
    ],
    "releaseRegex": "^bws-v\\d+\\.\\d+\\.\\d+$"
  }
}
INFO: files would be written to /home/you/project/vendor/bitwarden-secrets-cli
INFO: nothing was downloaded or written
```

When the entry looks right, install it for real:

```bash
VENDOR_REGISTRY=./registry.yml vendor add <name>
```

Last, regenerate the README's list of programs. CI fails while the list is out of date.

```bash
cargo xtask readme
```

## What CI checks

| When | What runs |
| --- | --- |
| Every pull request | The file must parse, each entry must resolve for every host it lists, and anything with a `member` must be an archive the extractor can open. |
| A pull request that changes `registry.yml` | The checks also query GitHub. The asset each entry names must exist for every host it claims, and its members are downloaded and checked on one platform. |
| Every week | The same checks run again, because a project can rename its assets without anyone touching this repository. |

Members are checked on one platform only, because checking all of them would mean downloading
every asset. If an entry's layout differs between platforms, check it by hand. `microsoft/edit`
and `sinelaw/fresh` both nest their binary on one platform and not on another.

## How vendor uses the registry

- `install`/`add`, `search` and `completions` read the registry. `sync` and `update` never do.
- The registry is cached for a day, so most installs make no request for it. After a day,
  `vendor` asks whether it changed. `--refresh` forces that check.
- If the registry can't be reached, `vendor` says so and goes on with its normal GitHub search.
  Being offline only costs you the short names.
- An entry can only say what to fetch. The format has no `vendorFolder`, and unknown keys are
  refused, so a registry can never change where files are written on your machine.
