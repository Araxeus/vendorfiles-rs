# Adding to the registry

The registry is the list of programs you can install with `vendor add <name>`. It's in
[`registry.yml`](../registry.yml) at the root of this repository.

To add a program, open a pull request with a new entry. Once it's merged, `vendor add <name>` works for
everyone, without a new release of vendorfiles.

## A basic entry

Most programs only need a few lines. This is the entry for `fd`:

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

| Field | What it does |
| --- | --- |
| `description` | Says what the program does, in one short line |
| `aliases` | Other names `vendor add` accepts |
| `repository` | The program's GitHub repository |
| `asset` | The release asset to download |
| `member` | The file to extract from the asset |
| `targets` | The platforms the program supports, each with its `{target}` value |

`vendor search` matches the words in `description`, so use the words people search for. The `gdu`
entry says "disk usage", so `vendor search disk` finds it.

These placeholders change for each platform:

| Placeholder | Becomes |
| --- | --- |
| `{target}` | The platform's value in `targets`, like `x86_64-pc-windows-msvc` |
| `{ext}` | `.zip` on Windows, and `.tar.gz` elsewhere |
| `{exe}` | `.exe` on Windows, and nothing elsewhere |

If a project's asset names don't follow one pattern, give each platform its own `asset` and `member`,
like the `ox`, `herdr` and `programz` entries below.

## Programs that ship a bare binary

Some projects publish the executable itself instead of an archive. Leave out `member` for these. If the
file's name isn't the command you'd type, rename it with `as`.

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

A Linux AppImage works the same way. `vendor` saves it and marks it as executable. Name it with `as`,
because its file name includes the version.

## Programs that need more than one file

Some programs need other files next to them. Give `member` a list, and each file keeps its folders.

For example, `herdr.exe` loads files from the `conpty/` folder next to it. That folder has two
`OpenConsole.exe` files, in different subfolders. Without their folders, one would overwrite the other.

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

Toolchains and editors can need thousands of files next to the executable. End `member` with `/` to
take a whole folder, and list the executables in `bin`. The folder is saved in `libexec/<name>/`, and
each executable is linked at the top of your vendor folder:

```yaml
  helix:
    repository: https://github.com/helix-editor/helix
    bin: ["hx{exe}"]
    targets:
      windows-x86_64:
        asset: "{release}/helix-{version}-x86_64-windows.zip"
        member: "helix-{version}-x86_64-windows/"
```

- `bin` paths are relative to the folder that `member` takes.
- `{exe}` adds `.exe` on Windows. On Windows, an executable can also be a `.cmd`, `.bat` or `.ps1`
  file.
- A platform with a different layout can set its own `bin`, which replaces the program's. Python does
  this, because it has `python.exe` on Windows and `bin/python3` elsewhere.
- For a folder with only a few files to run, like OpenSSH's, leave out `bin`. The files are saved
  directly in the vendor folder.

You can also take part of an archive:

- `./` takes every file, for an archive with no top folder.
- `*` and `?` take the files that match, like `"*.dll"`.
- In a list, folders and patterns keep their paths from the archive root.
- In a map, folders and patterns go to a destination that ends in `/`, like `"include/": "include/"`.

## Installers, fonts and shortcuts

- `install: installer` only runs the installer on Windows. Other platforms keep the files, so one entry
  can run Go's `.msi` on Windows, and use Go's folder with `bin` everywhere else.
- `install: font` installs the files as fonts on every platform.
- `shortcut` works the same as in a config. Its paths are files the entry saves, inside the folder for a
  `bin` entry, and `{exe}` works in them.
- `install: package` isn't allowed, because an entry can't know which Linux distribution it runs on.

## Renaming files and using several assets

To choose where each file goes, give `member` a map. For example, you can take a file from deep inside
the archive and save it under a new name.

If a release splits one platform's files across several assets, list each asset under that platform.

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

- Paths are relative to the archive root, on both sides of a map. A path that leads out of the archive
  is refused.
- `as` renames a single downloaded file, so you can't use it with a `member` list or map.
- A single `member` is saved under its file name, without the archive's folders.

If an asset's name changes in ways `{version}` can't cover, use `*` or `?` in `asset`. The pattern
must match exactly one asset. Without a `member`, it needs `as`, because the matching name changes with
every release:

```yaml
      windows-x86_64:
        asset: "{release}/WinMerge-*-x64-PerUser-Setup.exe"
        as: WinMerge-Setup.exe
```

## Repositories with more than one kind of release

Some repositories publish releases for several programs. Use `releaseRegex` to choose your program's
tags. For example, the Bitwarden SDK repository tags its CLI releases `bws-v1.2.3`:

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

To download a file from the repository instead of a release asset, use `path`. With
`hashVersionFile: true`, it follows the file's commits, so it doesn't need `targets`.

```yaml
  some-theme:
    repository: https://github.com/example/themes
    path: themes/example.json
    hashVersionFile: true      # track the file by commit; no `targets` needed
```

A file that only works in one place, like an agent skill, sets `vendorFolder` to that place. The folder
must be inside the home folder, and `registry.yml` must be at `version: 3`:

```yaml
  vendor-skill:
    repository: https://github.com/Araxeus/vendorfiles-rs
    path: .agents/skills/vendor/SKILL.md
    hashVersionFile: true
    vendorFolder: ~/.claude/skills/vendor
```

## Programs that aren't on GitHub releases

For a program that's downloaded from its own site, set `url` instead of `repository`, and set `latest`
to where its newest version is found. Its assets are URLs, usually `{url}` or `{url}/...`:

```yaml
  filepilot:
    description: File manager for Windows
    url: https://filepilot.tech/download/v{version}
    latest: { url: https://filepilot.tech/download/latest, regex: 'v(\d+\.\d+\.\d+)' }
    targets:
      windows-x86_64: { asset: "{url}", as: FPilot.exe }
```

- `latest` can be a page, a URL that redirects to a file with the version in its name, or a `.git`
  repository whose newest tag is the version.
- `latest.regex`, `latest.selector` and `latest.json` find the version on a page. The README section
  "Downloading from other sites" explains each one.
- A `url` program can't use `path`, `releaseRegex`, `hashVersionFile` or `{release}/` assets.
- The first `url` program changes `version` at the top of `registry.yml` to `3`. Older versions of
  `vendor` then ask you to update, instead of failing on a key they don't know.

CI checks these programs too. It finds the version through `latest`, then requests every platform's
asset.

## Programs with variants

Some projects ship one archive per variant, like one per font. They get a single entry instead of one
for each variant. In `variants`, `example` names one variant, and `{variant}` is replaced by whatever
the user types after `name:`. `flavors` maps the part after `/` to `{flavor}`, with `""` for no
flavor:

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

`vendor add nerd-font:JetBrainsMono/Mono` then downloads `JetBrainsMono.tar.xz` and extracts
`JetBrainsMonoNerdFontMono-*.ttf`. Variants need `registry.yml` to be at `version: 3`.

## Testing your entry

[`registry.schema.json`](../registry.schema.json) describes the format, and `registry.yml` links to it.
If your editor supports the YAML language server, it flags a wrong field as you type.

Then try the entry. `--dry-run` shows what `vendor add` would write to your config, without downloading
or writing anything:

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

Last, update the README's list of programs. CI fails if the list is out of date.

```bash
cargo xtask readme
```

## What CI checks

| When | What runs |
| --- | --- |
| Every pull request | The file must be valid, every entry must work for each platform it lists, and every asset with a `member` must be an archive `vendor` can open |
| A pull request that changes `registry.yml` | CI also checks on GitHub that every asset exists for every platform, and downloads the archives to check their members on one platform |
| Every week | The same checks run again, because a project can rename its assets at any time |

CI checks members on one platform only, because checking every platform would mean downloading every
asset. If an archive is laid out differently on another platform, check it yourself. `microsoft/edit`
and `sinelaw/fresh` both put their binary in a subfolder on one platform only.

If an archive is too large to download on every run, put `# ci: skip-archive-check` on its own line,
just above the program's name. CI still checks that its assets exist.

If one release is missing a platform by accident, put `# ci: allow-missing <tag> <host>...` in the
same place, like `# ci: allow-missing v0.26.0 macos-x86_64 macos-aarch64`. CI checks those platforms
again from the next release.

## How vendor uses the registry

- `install`, `search` and `completions` read the registry. `sync` and `update` never do.
- The registry is cached for a day, so most installs don't download it. `--refresh` checks for changes
  sooner.
- If `vendor` can't reach the registry, it says so and searches GitHub instead.
- An entry can only choose where files are saved with `vendorFolder`, and only inside your home folder.
  Unknown keys are refused.
