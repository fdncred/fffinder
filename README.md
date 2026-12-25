<img src="assets/app-icon.svg" alt="fffinder icon" width="80" height="80">

# fffinder

A Finder-style file browser for macOS, Linux, and Windows with fuzzy search over your whole home folder and Nushell built in. It's written in Rust with [fff-search](https://crates.io/crates/fff-search) and [GPUI Kit](https://github.com/longbridge/gpui-kit).

This page is the short version. [The manual](docs/manual.md) covers every view, shortcut, setting, and command.

![Icon view in dark mode](docs/images/icons-dark.png)

## Features

- **Search** by name, typos allowed, or by file contents. On the development Mac, indexing 310,000 files takes 3 seconds and searching them takes 25 to 35 ms. The index follows changes on disk.
- **Browse** as icons, a list, columns, or a gallery, with tabs, split view, groups, and a sidebar that can be a folder tree.
- **Preview** with Space: code, Markdown, PDFs, fonts, archives, media, SQLite databases, and spreadsheets. Cmd+Space explores JSON, CSV, TOML, and YAML level by level.
- **Manage files** with undo and redo, batch rename, zip and tar, Get Info, a Trash with Put Back, and SMB, SFTP, and WebDAV servers. Replacing a file moves the old one to the Trash.
- **Run in a terminal** with `fffinder --term`, in kitty, Ghostty, WezTerm, or Windows Terminal 1.22 and later. This needs a build with `--features term`. See [In a terminal](docs/manual.md#in-a-terminal).

![Search results](docs/images/search-dark.png)

![The sidebar as a folder tree, opened down to the folder the window shows](docs/images/tree-dark.png)

![fffinder --term running in a Ghostty tab](docs/images/term-dark.png)

## Install

Download a [release](https://github.com/fdncred/fffinder/releases) for x86_64 or ARM64, or use [cargo-binstall](https://github.com/cargo-bins/cargo-binstall):

```nu
cargo binstall --git https://github.com/fdncred/fffinder fffinder
```

Linux also needs a Vulkan or OpenGL driver.

On macOS, give fffinder Full Disk Access in System Settings > Privacy & Security, then reopen it. Until you do, it [holds off indexing](docs/manual.md#full-disk-access-on-macos) and asks for access.

### From source

You need Rust 1.95, Nushell 0.116, and [your platform's build tools](docs/manual.md#building).

```nu
nu scripts/install.nu            # into ~/.cargo/bin; add --term for terminal mode
nu scripts/bundle.nu             # or make dist/fffinder.app on macOS, a .desktop folder on Linux
```

## Search syntax

| Type            | Meaning                                                 |
| --------------- | ------------------------------------------------------- |
| `budget report` | Fuzzy words. Every word must match.                     |
| `*.pdf *.md`    | Either extension.                                       |
| `src/**/*.rs`   | A glob against the path inside the search location.     |
| `/notes/ todo`  | Only paths inside a folder named `notes`.               |
| `git:modified`  | Git status: `modified`, `untracked`, `staged`, `clean`. |
| `!*.log !test`  | Exclude an extension, glob, folder, or text.            |

## Keyboard

Use Ctrl instead of Cmd on Linux and Windows. Cmd+/ shows help in the app, and the manual lists [every shortcut](docs/manual.md#keyboard-shortcuts).

| Keys           | Action                        |
| -------------- | ----------------------------- |
| Cmd+F          | Search                        |
| Cmd+Alt+F      | Filter with Nushell           |
| Cmd+1 to Cmd+4 | Icons, list, columns, gallery |
| Space          | Quick Look                    |
| Cmd+Shift+G    | Go to folder                  |
| F2             | Rename                        |
| Ctrl+`         | Nushell panel                 |
| Cmd+Alt+T      | Open Nushell here             |
| Cmd+,          | Settings                      |

## Nushell

### In the app

- The panel (Ctrl+`) runs a pipeline with the selected files as `$in`, such as `where size > 1mb | sort-by modified`.
- Filters (Cmd+Alt+F) narrow a folder or search with a condition such as `size > 10mb`. Save one in the sidebar as a Smart Folder.
- F2 on several files renames them with a closure, such as `{|f| $f.name | str downcase }`, and previews the new names.
- Commands you export from [`actions.nu`](docs/manual.md#nushell-actions) appear in the context menu.

![Nushell pipeline panel](docs/images/nushell-dark.png)

### In your shell

The `fff` module searches the running app's index. Get `nu/fff.nu` from this repository or a release archive and load it in your config:

```nu
use /path/to/fffinder/nu/fff.nu *
fff keybindings      # Ctrl+T inserts picked paths, Alt+C picks a folder to cd into
```

```nu
fff find budget --kind document        # search names
fff search TODO FIXME --context 1      # search contents
fff selection | get path               # what's selected in the front window
ls **/*.log | where size > 10mb | fff show --title 'Big logs'
fff pick *.csv | open $in              # choose a file in the window, use it here
```

The manual lists [every `fff` command](docs/manual.md#the-fff-nushell-module). Other tools can use the same [local HTTP socket](docs/protocol.md), which is experimental and may change.

## Limits

- The index [skips some files](docs/manual.md#what-the-index-skips): hidden files, files in `.gitignore`, and folders such as `node_modules`.
- Searches can't filter by size or date. Use a Nushell filter on the results.
- The first scan has to finish before searches return results. Later launches start from the saved index.
- Only the macOS build gets daily use. CI tests Linux and Windows, but expect rough edges.

## Development

```nu
nu scripts/build.nu --test --lint    # build, test, clippy
cargo run -- ~/src --query readme    # run from source
```

The app is in `src/`, and the search engine wrapper and file operations are in `crates/fffinder-core`. The manual covers [the tests and example tools](docs/manual.md#development).
