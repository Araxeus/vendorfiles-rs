---
name: vendor
description: Use when installing programs or files with the `vendor` CLI (vendorfiles), including adding a tool by name or from a GitHub repository, writing or editing a vendor.json, vendor.yml or vendor.toml, vendoring files, folders or release assets into a project, setting up global programs on PATH, and updating, checking, listing or removing what vendor installed.
---

# Using vendor

`vendor` downloads files, release assets and archive members that a config lists, and records what
it wrote in `vendor-lock.json`. The README is the full reference, also published at
<https://araxeus.github.io/vendorfiles-rs/>. Check a key there before using one this skill doesn't
show, and run `vendor help <command>` for a command's options.

## 1. Find the config first

`vendor` reads `vendor.toml`, `vendor.yml`, `vendor.yaml`, `vendor.json`, `vendor.json5` or
a `package.json` with vendor keys in the current folder. It doesn't search parent folders. Without one, it falls back
to `DEFAULT_VENDOR_CONFIG`, which is often the user's machine-wide config for programs on PATH.

Run `vendor config` before anything that writes, and say which file it printed. A command run in
the wrong folder can install into or delete from that machine-wide config. Pass `-c <file or
folder>` to name the config outright.

To try something without touching a real config, make a scratch folder holding
`{"vendorDependencies":{}}` as `vendor.json`, and pass `-c <scratch>` to every command.

## 2. Install a program by name

The registry knows common programs by name, and picks the right asset for this platform.

```bash
vendor search disk            # names, aliases and description words
vendor add rg fd              # rg is an alias of ripgrep
vendor add fd@v10.2.0         # pin a version
vendor add rg --dry-run       # print the entry, version and downloads, change nothing
vendor add nerd-font:FiraCode/Mono  # one variant of a program that ships several
```

`vendor add` writes an ordinary config entry, so editing it later works like any other entry.

The registry lives in `registry.yml` in <https://github.com/Araxeus/vendorfiles-rs>. When a program
is missing or its entry is wrong, two paths exist:
- **Now:** write the entry in the config by hand, as in section 3.
- **For everyone:** change `registry.yml` and open a pull request upstream. Clone the repository
  and follow its `add-to-registry` skill (`.agents/skills/add-to-registry/SKILL.md`), which covers
  researching assets, writing the entry and testing it. Ask the user before forking or opening
  the pull request.

## 3. Install from a repository

```bash
vendor add owner/repo -f LICENSE docs/        # repository files and folders
vendor add owner/repo@v1.2.0 -f "{release}/tool-{version}-x64.exe" -n tool
```

`-f` lists the files and `-n` names the entry. Anything past a plain list goes in the config:

```yaml
vendorDependencies:
  tool:
    repository: https://github.com/owner/repo
    files:
      - LICENSE                                   # a repository file
      - docs/                                     # a folder, kept as docs/
      - "src/*.css"                               # a glob
      - "{release}/tool-{version}-linux.tar.gz":  # a release asset, then members inside it
          "tool-{version}/tool": tool
```

- `{release}/` marks a release asset. `{version}` is the tag's dotted numbers, `v1.2.3` gives
  `1.2.3`, and `{tag}` is the whole tag.
- Under an archive, a map renames members and a list keeps their paths. A member ending in `/`
  takes a folder.
- Add `vendorFolder` to choose where files land. Files go to `./vendor/<name>/` by default.

A program off GitHub sets `url` instead of `repository`, plus `latest` for where its latest
version comes from:

```yaml
  kubectl:
    url: https://dl.k8s.io/release/{tag}/bin/windows/amd64/kubectl.exe
    latest: https://dl.k8s.io/release/stable.txt
    files: kubectl.exe
```

`latest` also takes an object, `{ url, regex, selector, json }`, whose `regex`, `selector` or
`json` picks the version out of a page, HTML element or JSON answer. Named groups in `regex` and
`latest.find` lookups read more values, like a file name or a checksum, into `{name}`
placeholders. The README section "Downloading from other sites" explains each.

## 4. Other keys

| Key | What it does |
| --- | --- |
| `locked: true` | `vendor update` skips the dependency |
| `alias` | Other names for it, usable in any command |
| `hashVersionFile: true` | Tracks a repository file's commits instead of releases |
| `releaseRegex` | Which release tags count as the latest |
| `bin` | Files inside a tree to run as commands, linked at the top of the folder |
| `install: true` | Installs the download instead of keeping it: a silent installer on Windows, or a `.deb` or `.rpm` through apt, dnf or zypper on Linux. `installer` means the same |
| `install: font` | Installs the files as fonts for the current user, with no admin |
| `install: package` | Like `true`, but only for a `.deb` or `.rpm` |
| `shortcut` | Start-menu or `.desktop` shortcuts: `true` for each `bin` command, or paths |
| `default` | Values for every dependency that doesn't set them |
| `vendorConfig.vendorFolder` | The base folder for every dependency |

An installer runs code from the internet on the user's machine. Ask before installing one. A
config vendor found by searching, rather than through `-c`, `VENDOR_CONFIG` or
`DEFAULT_VENDOR_CONFIG`, needs trust to run them: a yes at vendor's prompt, or `--trust`.

## 5. Commands

| Command | What it does |
| --- | --- |
| `vendor init -y` | Creates a config in the current folder. Name a format, file or folder to choose |
| `vendor sync` | Downloads whatever is missing or out of date. `-f` downloads everything again |
| `vendor outdated` | Lists dependencies with a newer version |
| `vendor update [names]` | Moves dependencies to their latest version, all of them without names |
| `vendor uninstall <names>` | Deletes the files and the config entry. `--keep` leaves the files. `--dry-run` lists them |
| `vendor list` | Prints the dependencies |
| `vendor config` | Prints the config's path. `vendor config edit` opens it |
| `vendor login` | Saves a GitHub token, which raises the API rate limit |

`-p` prints plain lines instead of the live display, which suits logs and agents.

## 6. Global programs

To install programs for the whole machine, point one config's folder at a folder on PATH, and set
`DEFAULT_VENDOR_CONFIG` to that config so `vendor` finds it from anywhere:

```yaml
vendorConfig:
  vendorFolder: /usr/local/bin
default:
  vendorFolder: "{vendorFolder}"
  locked: false
```

`vendor add rg fd` then puts `rg` and `fd` straight on PATH, and `vendor update` upgrades them. The
install script sets this up. Programs that need their whole folder, like go, keep it in
`libexec/<name>/` and link their commands at the top.

## 7. Report

Say which config changed, what was installed and where, and what you ran to check it, such as the
program's `--version`. Say plainly when a step failed or was skipped.
