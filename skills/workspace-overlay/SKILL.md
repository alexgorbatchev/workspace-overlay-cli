---
name: workspace-overlay
description: Use when mounting, inspecting, or stopping workspace-overlay and editing its merged project view.
author: alexgorbatchev
metadata:
  created_on: 2026-10-06 16:00
  last_modified: 2026-12-16 08:10
  status: current
---

`workspace-overlay` mounts each configured project (and its Git worktrees) as a FUSE view that merges the
project with overlay source directories. It needs Linux with accessible `/dev/fuse` and `git`, `findmnt`
and `fusermount3` on `PATH`; `fuser` (psmisc) names processes that keep a mount busy. Run it where
`workspace-overlay.toml` is in the current or a parent directory, or pass `--config`.

## Commands

- `workspace-overlay overlay mount`: serve every selected project and worktree in the foreground until
  SIGINT/SIGTERM, which stops all mounts cleanly. A mount failure stops the group and reports only the
  failing project's error. Refuses a target mounted with another filesystem type, and one already
  overlay-mounted unless `--replace`. External unmount of a primary project stops its mounts; of a linked
  worktree, suppresses it until Git unregisters and re-registers it.
- `workspace-overlay overlay unmount`: stop selected owner processes, clean their mounts and Git
  exclusions, and recover mounts recorded by terminated owners. Succeeds for unmounted targets; refuses
  filesystems other than `fuse.workspace-overlay`.
- `workspace-overlay overlay status`: one tab-separated line per target, path then filesystem type, or
  `unmounted`; includes recorded mounts Git no longer lists. Exit 0 even when unmounted.
- Flags for all `overlay` commands:
  - `--config` (path, default empty): empty discovers the nearest `workspace-overlay.toml`. Paths in it
    resolve relative to the directory holding the file; a symlinked config file resolves from where the
    link is.
  - `--project` (string, default empty): empty selects every configured project; a name must exist in
    `[projects]`.
  - `--worktrees` (bool, default true): include registered Git worktrees (`--worktrees=false` for primary
    projects only; status and unmount still include recorded mounts). Bare, prunable and initializing
    worktrees are skipped.
  - `--replace` (bool, default false, mount only): stop selected owners and recover stale registrations
    before mounting; use it to apply configuration changes.
- Generated commands: `workspace-overlay help [COMMAND]...`, `workspace-overlay completion <shell>`,
  `workspace-overlay skill` (prints this guide, offline) and `workspace-overlay skill install <dir>`
  (installs into `<dir>/workspace-overlay` with Git, refuses an existing one, prints `installed: <path>`).
  `--help` / `-h` (bool, default false) works everywhere; root `--version` / `-v` (bool, default false)
  prints the raw version.

`AGENT=1` (also `true`, `yes`) selects compact help. Failures print only `ERR: <message>` to stderr and
exit 1; a mistyped command line prints usage first. Home paths display as `~`. State lives in
`$XDG_STATE_HOME/workspace-overlay/` (`~/.local/state/workspace-overlay/` when `XDG_STATE_HOME` is unset,
empty or relative). After forced termination, recover with `overlay unmount` or `overlay mount --replace`;
a changed managed exclude block is an error for manual resolution.

## Busy mounts

Unmounting fails while a process uses the mount (working directory, open file or mapping); this affects
`overlay unmount`, `overlay mount --replace` and a stopped `overlay mount`. The error reads
`<unmount failure>; <target> is in use by:` then `  pid <pid>: <command line> (in <working directory>)`
per process (or `install fuser to see which processes use <target>`), and exits 1; the processes keep
running. A stopped mount then answers `transport endpoint is not connected`; the backing project is
intact. End the listed processes, then run `overlay unmount`. In agent mode or without a terminal it
never prompts; a human terminal is asked whether to kill the processes.

## Configuration

TOML `version = 1`; `[projects.<name>]` with required `path`; optional `[[markers]]` with `glob`, `start`
and `end`; ordered `[[overlays]]` with unique `name`, `source`, `projects` (glob selectors) and optional
`glob` (default `**/*`). `[defaults]` sets `collision = "concat"` and `write = "most-specific"`, the only
supported policies. Globs are relative, forward-slash, without `.` or `..`; recursive globs include
dotfolders. Project and source paths resolve through symlinks. Unknown fields, invalid globs, overlapping
mount targets and sources inside their targets are rejected.

Narrow each overlay's `glob` to what its source supplies: paths an overlay glob could match stay uncached,
so the default `**/*` makes the whole view slower. For a source holding only `AGENTS.md` and `.agents/`,
split it into two entries with the same source and selectors (keep the original name on the `AGENTS.md`
entry so section labels stay the same):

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
```

Do not use `glob = "{AGENTS.md,.agents/**}"`: braces containing `/` defeat cache eligibility. Narrowing
hides existing and future overlay files outside the globs. Store skills in source `.agents/skills/`.

## Reading the merged view

- A file in one layer is served unchanged. Directories merge recursively. A path that is a directory in
  one layer and a file in another gives an I/O error. `.git` always comes from the project.
- Colliding text files read as project bytes, then each overlay's bytes in declaration order. Files that
  match `[[markers]]` or the built-in rules wrap each overlay section in start and end markers naming the
  overlay and the path: `*.{md,markdown}` and `*.{html,htm,xml,svg}` use
  `<!-- BEGIN WORKSPACE-OVERLAY: {name} ({path}) -->` / `<!-- END WORKSPACE-OVERLAY: {name} ({path}) -->`;
  `*.{toml,yaml,yml,sh,bash,zsh,py,rb,env,env.*,*ignore}` and `{Dockerfile,Makefile}*` use
  `# BEGIN ...` / `# END ...`; `*.{go,ts,js,tsx,jsx,rs,c,cpp,h,hpp,java,css,scss,less}` use `// BEGIN ...` /
  `// END ...`. Other colliding text files join without markers.
- Binary collisions (a copy whose first 512 bytes do not look like text) are never joined: reading returns
  an explanation listing every copy, and writes fail with a permission error.
- Git sees only the project's backing bytes, so `git status` stays clean and checkouts work; files Git
  creates go into the project. Overlay-only paths are hidden from Git through a managed block in
  `info/exclude`, removed on clean stop.

## Editing through the mount

- Project-only files write to the project; overlay files to their most-specific contribution. New
  entries go to the project when the parent exists there, otherwise to the most-specific overlay
  directory, which the overlay's glob must include.
- In marked documents, edits inside a section save to that section's source, and text after an end marker
  joins that section. Missing, broken or reordered markers make the save fail with a permission error;
  the path inside a marker may differ (copied documents) and CRLF is fine. Unmarked collisions accept
  full-document saves only when earlier contributions stay unchanged at the start.
- Direct writes, append, truncate and atomic rename-over saves work; Vim and Neovim write in place by
  default. Writes are staged until flush, fsync or close. Merged files are limited to 64 MiB
  (`file too large`). Truncating to zero clears only the final contribution.
- Unlinking a colliding file removes the project copy only. Overlay-only paths cannot be unlinked through
  the mount (except entries created through this mount); edit source directories directly to delete or
  move overlay files.
- Stop overlays before recursively deleting a worktree. Cross-layer directory moves, links to merged
  files, rename flags, special files and extended attributes are unsupported.
- Changes in overlay sources and Git worktrees are picked up through file watching (fallback every 30
  seconds). Metadata may be stale for up to one second. A linked worktree inside another mount target,
  containing an overlay source or already mounted is skipped with `Skipping worktree <path>: <reason>`.

## Contributing fixes

When you verify a bug in this tool or a mismatch between this skill and the tool, fix it in
<https://github.com/alexgorbatchev/workspace-overlay-cli> with a regression test that fails without the fix, and open a
pull request. Use a minimal sanitized reproduction; keep raw logs, transcripts, credentials, private
endpoints and caller data out of the pull request.
