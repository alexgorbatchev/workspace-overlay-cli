`workspace-overlay` gives developers and coding agents a writable, layered view of project directories. Keep shared instructions, skills, and project-specific files in separate source directories, then expose them together in each project and its Git worktrees. This is useful when you are working on open source or enterprise projects and can't commit your AI files into the project. It especially useful if your workspace consists of multiple repositories and you want to have workspace and per-project AI files.

# What It Does

- **Shared overlays:** Apply ordered overlay directories to any configured projects.
- **Recursive merges:** Merge directories at every depth. Text files that collide are joined end-to-end; binary collisions show an explanation instead of content.
- **Writable files:** Save edits to the most-specific contributing layer while preserving earlier contributions.
- **Live worktrees:** Detect registered Git worktrees and mount the same configured overlay sources into each checkout.
- **Protected sources:** Reject deleting or moving existing overlay files through mounted projects; entries created through a mount stay removable until it stops.
- **Temporary Git exclusions:** Hide overlay-only paths from Git while mounted and remove managed exclusions on shutdown.

# How It Works

- Describe projects and ordered overlays in `workspace-overlay.toml`. Paths are relative to that file, so every worktree uses the original sources without `.ai` symlinks.
- Put shared files in a workspace source such as `.ai/workspace/`, and project files in a source such as `.ai/alpha/`. Store skills inside each source's `.agents/skills/` directory.
- Run `workspace-overlay overlay mount`. It serves every configured project and its registered worktrees in the foreground.
- Read and edit files at their normal project paths. For example, `alpha/AGENTS.md` contains the backing project's bytes followed by every matching overlay contribution, in declaration order.
- Use `overlay status` to inspect mounts. Press Ctrl-C in the mounting terminal or run `overlay unmount` to stop them and clean up managed Git exclusions.

# How it Really Works

- The mounted view covers the existing project directory. Ordinary project-file edits persist in that directory; overlay edits persist in their source directories. Unmounting reveals the backing project again.
- Text files that collide are joined in order. For common text formats each overlay's part is wrapped in a start and an end marker line written in the format's own comment syntax, each naming the overlay and the path of its source file, as in `<!-- BEGIN WORKSPACE-OVERLAY: workspace (../.ai/workspace/AGENTS.md) -->` and `<!-- END WORKSPACE-OVERLAY: workspace (../.ai/workspace/AGENTS.md) -->`: Markdown, HTML, XML, and SVG use `<!-- -->`; TOML, YAML, shell, Python, Ruby, `.env`, ignore files, Dockerfiles, and Makefiles use `#`; Go, TypeScript, JavaScript, Rust, C, C++, Java, and CSS use `//`. The project's own text comes first and is the only part without markers. Where the project has no copy of the file, the document consists of the marked overlay parts alone, and text written above the first marker becomes the project's copy. A file that a single overlay supplies is served as it is, without markers. Other text files are joined end to end with no separators, so include any needed newline in the source files.
- Saving a file with markers sends each part to its source: text above the first marker to the project, text between an overlay's markers to that overlay, and text that follows an end marker, such as an appended line, to the overlay it follows. This holds however the file is saved: written in place, removed and written again, or written to a temporary file that is renamed over it. A save in which a marker is missing or out of order is rejected with a permission error; the path inside a marker may differ, so a document can be copied between worktrees. Binary files are never joined: when a path has copies in more than one layer and at least one is binary, reading that path returns an explanation that lists every copy and how to resolve the collision, the path rejects writes, and each open logs the collision to stderr. A copy counts as binary when its first 512 bytes do not look like text.
- A file that comes from a single layer is served unchanged and behaves like an ordinary file, including shared memory mappings; free-space queries on a mounted project report the project's own filesystem. A joined file is held in memory while open and is limited to 64 MiB: opening a larger one, or writing or truncating one past that size, fails with "file too large".
- A file that is a directory in one layer and a regular file in another returns an I/O error when accessed; the containing directory remains listable.
- A full-document save to a merged file without markers must preserve every earlier contribution exactly as its prefix. Only the final contribution is replaced. To edit an earlier contribution, edit its source directly. Append and atomic editor saves are supported; truncating a merged file to zero clears only its final contribution, for a document with markers once the empty file is closed.
- A merged file reports one hard link for each layer that contributes to it. Programs that keep hard links intact therefore write it in place instead of replacing it; Vim and Neovim do so with their default settings.
- Removing a merged file removes only the project's copy. In a file with markers the project section is then empty and every overlay section stays marked, until the mount stops or the project has the file again. Text written above the first marker becomes the project's copy again, so a program that removes the file and writes it again saves each section to its own source.
- A mount cannot be removed while a process is using it, for example a shell or an editor whose working directory is inside the project. Stopping `overlay mount` with Ctrl-C, or running `overlay unmount`, then lists each such process with its PID, command, and working directory. On a terminal it shows them as a table and asks `Stop these processes and unmount? [y/N]`; answering `y` asks them to exit, kills any still running after 3 seconds, and unmounts. Declining, or running with `AGENT=1` or without a terminal, changes nothing, and `overlay unmount` asks again whenever you run it: the error names the processes, and a mount whose `overlay mount` has exited stays in place, answering "transport endpoint is not connected", until they exit and `overlay unmount` removes it. The project's own files are never affected.
- New files go into the backing project when their parent has project backing; otherwise they go into the most-specific overlay directory. A restricted overlay glob must include any new overlay path.
- Existing overlay files and directories cannot be deleted or moved away through a project mount. Delete or move them in the source directory. Stop the project's overlays before recursively removing one of its worktrees.
- Entries created through a mount inside an overlay directory, such as an editor's swap file or a file written under a temporary name, can be renamed to a free name and removed through that mount until it stops. A file renamed over an existing overlay document replaces that document's final contribution (an atomic save), and the document stays protected.
- Filesystem events trigger worktree and source reconciliation after a 200 ms debounce. A 30-second fallback scan covers missed events. Checkout locations come from `git worktree list --porcelain -z`; they can be outside the workspace.
- A linked worktree that cannot be mounted safely (it lies inside another mount target, it contains an overlay source, or, when it is added while the project is mounted, its path is already a mount of another filesystem) is skipped with a `Skipping worktree` message on stderr while the project and every other project keep running. It is tried again after Git unregisters and registers it again. Overlapping projects are rejected before anything is mounted.
- `.git` always comes from the backing project. Overlay-only paths get marked blocks in Git's shared `info/exclude`; existing user entries are preserved. Because worktrees share this file, a rule can also hide a matching untracked backing path in another worktree. Tracked files are unaffected by ignore rules. See [Git's ignore documentation](https://git-scm.com/docs/gitignore).
- The configuration file's directory and the project and source paths are resolved through symbolic links, so a workspace reached through a symlink works, and status and mount messages show resolved paths. A configuration file that is itself a symlink resolves its relative paths from the directory the link is in, so a workspace can link to a file kept elsewhere.
- Mount ownership and exact exclusion blocks are recorded under `$XDG_STATE_HOME/workspace-overlay/` (`~/.local/state/workspace-overlay/` when `XDG_STATE_HOME` is unset, empty, or relative), one set of files per workspace and project, removed when the overlay stops cleanly. `overlay mount --replace` first stops the selected projects' existing overlays and then validates and mounts. After forced termination, both `overlay unmount` and `overlay mount --replace` recover. Incomplete cleanup retains its record; edited managed blocks require manual resolution.
- `overlay status` always prints one line per target: the target path, a tab, and the filesystem type (`unmounted` when inactive). `--worktrees=false` only limits discovery to primary projects; recorded mounts are still listed. Status and unmount also inspect previously recorded mounts, including worktrees excluded from fresh discovery.
- Mount messages and diagnostics go to stderr. Paths beneath your home directory use `~/`. Successful commands and clean shutdown exit with status 0. Failed operations print only `ERR: <message>` on stderr and exit with status 1; mistyped commands additionally print the command's usage on stderr before the error line.
- Set `AGENT=1`, `true`, or `yes` for compact help. `workspace-overlay skill` prints the embedded operating guide in either mode and works offline.

# Installation

Download the prebuilt static Linux binary for your architecture from the [latest release](https://github.com/alexgorbatchev/workspace-overlay-cli/releases/latest).

```sh
# Linux (x86-64)
curl -sSL https://github.com/alexgorbatchev/workspace-overlay-cli/releases/download/v0.1.0/workspace-overlay_0.1.0_linux_amd64.tar.gz | tar -xz -C ~/.local/bin workspace-overlay

# Linux (ARM64)
curl -sSL https://github.com/alexgorbatchev/workspace-overlay-cli/releases/download/v0.1.0/workspace-overlay_0.1.0_linux_arm64.tar.gz | tar -xz -C ~/.local/bin workspace-overlay
```

The tool is written in Rust. The last Go revision is on the `go-legacy` branch; both read the same configuration and state files.

# Setup

- Linux with accessible [`/dev/fuse`](https://docs.kernel.org/filesystems/fuse/fuse.html) for mounting the project view.
- [`fusermount3`](https://github.com/libfuse/libfuse) on `PATH` for mounting and unmounting. The CLI invokes it for you.
- [`findmnt`](https://man7.org/linux/man-pages/man8/findmnt.8.html) on `PATH` for mount inspection.
- [`fuser`](https://man7.org/linux/man-pages/man1/fuser.1.html) on `PATH` (the `psmisc` package) for naming the processes that keep a mount busy. Without it, a busy unmount fails without saying who is using the mount.
- [`git`](https://git-scm.com/docs/git-worktree) on `PATH` for versioned projects, worktree discovery, and repository exclusions. Unversioned projects mount without Git metadata.
- Existing, readable project and source directories; writable sources for overlay edits.

# Quick Start

Run from the directory containing `workspace-overlay.toml`, with the executable on `PATH`:

```sh
# Check the selected project before mounting.
workspace-overlay overlay status --project alpha --worktrees=false
```

```sh
# Serve all configured projects and worktrees in the foreground.
workspace-overlay overlay mount
```

In another terminal in the same workspace:

```sh
# Inspect all registered and recorded mounts.
workspace-overlay overlay status

# Stop all configured projects and their recorded mounts.
workspace-overlay overlay unmount
```

For an explicit configuration path or a narrower mount:

```sh
workspace-overlay overlay mount --config workspace-overlay.toml --project alpha
```

# Configuration

Copy [workspace-overlay.example.toml](workspace-overlay.example.toml) into your workspace as `workspace-overlay.toml`, then adjust its paths and selectors. Create the configured source directories before mounting. All relative paths resolve from the configuration file's directory; for a symlinked configuration file, that is the directory holding the link.

Example `workspace-overlay.toml`:

```toml
version = 1

[defaults]
collision = "concat"
write = "most-specific"

[projects.alpha]
path = "alpha"

[projects.beta]
path = "beta"

[[overlays]]
name = "workspace"
source = ".ai/workspace"
projects = ["*"]
glob = "**/*"

[[overlays]]
name = "beta"
source = ".ai/beta"
projects = ["beta"]
glob = "**/*"

[[overlays]]
name = "alpha"
source = ".ai/alpha"
projects = ["alpha"]
glob = "**/*"
```

Each project requires a `path`. Each overlay requires a unique `name`, a `source`, and `projects` glob selectors that match configured project names. Overlay declaration order determines concatenation order after the backing project.

`glob` defaults to `**/*`, includes dotfolders, and selects source paths at any depth. Use relative forward-slash patterns; `.` and `..` components are rejected. For example, `glob = ".agents/skills/**"` selects only skills and their ancestor directories.

Add `[[markers]]` tables to choose the marker lines yourself. Each needs a `glob`, matched against the file's name and its path in the project, and `start` and `end` lines in which `{name}` stands for the overlay and `{path}` for its source file. They take precedence over the built-in markers for the files they match:

```toml
[[markers]]
glob = "*.txt"
start = "=== BEGIN {name} ({path}) ==="
end = "=== END {name} ==="
```

Per-overlay `collision` and `write` fields override `[defaults]`. The supported values are `concat` and `most-specific`, respectively. Unknown TOML fields, invalid patterns, overlapping mount targets, and sources inside mount targets are rejected.

## Overlay scope and performance

Restrict each overlay's `glob` to the paths it needs to supply. The default `**/*` allows future overlay contributions anywhere, even when the source currently contains only `AGENTS.md` and skills. This prevents attribute caching and failed-lookup caching for ordinary project paths: Git sees the backing project, other callers see the merged view, and the kernel shares these caches across callers.

Every overlay applied to a project must exclude a path and its descendants before that path qualifies for attribute caching. With overlays limited to `AGENTS.md` and `.agents/**`, unrelated directories such as `src/` and `node_modules/` qualify when their backing directories are watched. The mount root remains uncached for attributes because it can contain overlay entries. Broad globs still benefit from project-backed entry caching, unchanged project-file data caching, and directory enumeration that avoids eagerly fetching every child's attributes.

If the sources contain only root-level `AGENTS.md` and files under `.agents/`, replace the broad overlay blocks with separate entries sharing each source. Keep the existing project definitions and put workspace contributions before project contributions:

```toml
[[overlays]]
name = "workspace"
source = ".ai/workspace"
projects = ["*"]
glob = "AGENTS.md"

[[overlays]]
name = "workspace-skills"
source = ".ai/workspace"
projects = ["*"]
glob = ".agents/**"

[[overlays]]
name = "alpha"
source = ".ai/alpha"
projects = ["alpha"]
glob = "AGENTS.md"

[[overlays]]
name = "alpha-skills"
source = ".ai/alpha"
projects = ["alpha"]
glob = ".agents/**"
```

Apply the same split to any other project overlay. Each entry needs a unique name; retaining the original name for `AGENTS.md` preserves its section labels. Marked files supplied by the added entries use their new names.

Use separate entries for these two scopes. A brace pattern such as `glob = "{AGENTS.md,.agents/**}"` selects the files correctly, but the current cache eligibility check cannot prove unrelated paths safe when brace alternatives contain `/`, so it leaves their attributes and failed lookups uncached.

Inspect the source contents before narrowing the globs. Files outside the selected scopes are excluded, including future additions; extend the configuration when another overlay path is needed. Apply configuration changes by stopping and mounting again, or with `workspace-overlay overlay mount --replace` using the same configuration and project selection.

# Limitations

The runtime requires Linux. Directory moves across layers, hard links to merged files, rename flags, special-file creation, and native extended attributes are unsupported. Open merged files retain their original snapshots; reopen them to read updated source contributions. Merged files are held in memory and limited to 64 MiB total.

When the calling process is Git, `workspace-overlay` serves the base project layer directly, so Git status stays clean, and checkouts, stashes, and other operations that rewrite project files succeed even where an overlay has a file of the same name. Overlay contributions can be delineated with start and end markers with relative paths from the project directory.

# Options & Flags

Root options:

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--help` | `-h` | `false` | Print help for any command. |
| `--version` | `-v` | `false` | Print the raw version: the release version, or the stamp of a build registered with `just dev-bootstrap`. |

`workspace-overlay overlay` and its commands:

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--config <path>` | | Empty | Discover the nearest `workspace-overlay.toml` in the current or parent directories. |
| `--project <name>` | | Empty | Select all configured projects; supply a configured name to narrow the selection. |

`workspace-overlay overlay mount`:

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--worktrees` | | `true` | Discover and monitor Git worktrees; use `--worktrees=false` to mount primary projects only. |
| `--replace` | | `false` | Stop existing overlays and recover stale registrations before mounting. Foreign filesystems are refused. |

`workspace-overlay overlay status` and `workspace-overlay overlay unmount`:

| Flag | Short | Default | Description |
| :--- | :--- | :--- | :--- |
| `--worktrees` | | `true` | Include Git worktree discovery. Recorded mounts remain included when false; unmount stops the selected owner and its mounts. |

These overlay commands accept no positional arguments. Both switches also take a value, as in `--replace=false`. `workspace-overlay help [command]` prints command help. `workspace-overlay skill` prints the operating guide, `workspace-overlay skill install <dir>` installs it, and `workspace-overlay completion <shell>` prints a completion script.

# License

[MIT](LICENSE), copyright 2026 Alex Gorbatchev.
