---
created_on: 2026-10-14 21:55
last_modified: 2026-11-30 15:20
status: current
---

# workspace-overlay-cli

Linux CLI consumer of the internal `crates/workspace-overlay` package in this repository's Cargo workspace. Keep filesystem, Git, mount and registry behavior in that library.

## Commands

- Prepare dependencies: `just setup`.
- Build release binaries: `just build`; outputs `bin/workspace-overlay` and developer helper `bin/workspace-overlay-fixture`.
- Dev bootstrap: `just dev-bootstrap` (builds a binary stamped `999.0.0-dev--<release>+<sha>` through `WORKSPACE_OVERLAY_VERSION` and registers it with `dotfiles tool dev use`; optional argument selects the dotfiles project). Use `dotfiles tool dev off workspace-overlay` in that project to resume managed releases. Test the script with `just test-bootstrap`.
- Run: `just cli overlay status`; compact mode: `just run-ai overlay status`.
- Reusable demonstration workspace: `just run`, `just status`, `just stop`; `just run --project alpha` narrows the foreground session.
- Native disposable end-to-end tests: `just test-local`.
- All target and documentation tests: `just test`.
- Formatting: `just fmt`.
- Strict formatting, Clippy, tests and line coverage: `just check`.
- CI (`.github/workflows/ci.yml`) runs `just check` for pull requests and pushes to `main`.
- Release: set the version in `Cargo.toml`, update the README download URLs, and push an annotated `vX.Y.Z` tag with release notes. `.github/workflows/release.yml` repeats the CI checks and publishes static Linux amd64 and arm64 archives named `workspace-overlay_<version>_linux_<arch>.tar.gz` with `checksums.txt`.

## Setup

- Use Rust, Cargo, just and cargo-llvm-cov with LLVM tools. Runtime tests require Linux, accessible `/dev/fuse`, Git, findmnt, flock, fusermount3 and psmisc fuser.
- The workspace contains the CLI and `crates/workspace-overlay`; shared dependencies outside this repository remain native path dependencies. Scope formatters to the affected package.
- The last Go revision is on the `go-legacy` branch. Existing configurations, state records and Git exclusion blocks written by it must keep working.
- Keep development builds local; never replace release or dotfiles shim payloads through development recipes.
- Windows and macOS are not targets: the runtime is Linux FUSE.

## CLI boundaries

- Preserve subject-first `overlay mount`, `overlay unmount`, `overlay status`, root raw `--version` / `-v` and embedded `skill`. The source project's explicit embedded-guide contract overrides generic CLI skill-install output guidance.
- Keep the guide at `skills/workspace-overlay/SKILL.md` as the only text source; embed it with `include_str!`. Synchronize it in the same change as commands, arguments, flags, defaults, environment, output or side effects. Test generated help queries and the live command interface.
- Print returned errors exactly once in the executable's `main`. Parse failures print usage before the error; runtime errors omit usage. Retain independent operation and signal-thread close failures.
- Route human display paths and messages through `cli-command-kit`. Preserve native `OsString` and `PathBuf` filesystem arguments. Status is TSV in both output modes.
- The developer fixture helper emits an exact native absolute configuration pathname followed by newline for machine consumption; keep that machine pathname unfolded. Its optional directory defaults to `dev-workspace`; its help, raw version and embedded skill remain offline.
- Prompt only for human mode when stdin and stderr are terminals. Read failures and signals arriving during a prompt must decline authorization. Register each prompt's signal input separately: a previous interrupt may already have requested session cleanup and must still allow its question to be shown.
- Keep signal registrations, delivery threads and child processes owned and joined. A busy cleanup failure must retain library recovery records and leave holder processes running unless the user confirms termination.
- Native tests must use disposable projects, child processes and PTYs. Preserve edited `dev-workspace` fixtures; never reset or clean a user's reusable demonstration repository in the test recipe.

## Verification and boundaries

- For executable behavior changes, add or update meaningful behavioral tests and apply the coverage scope and metrics in the `programming` skill. Record failing-before and passing-after evidence, including a demonstrated failure with the behavior temporarily disabled and exact restoration afterward.
- Use the parent build slots and storage policy. Keep evidence in `.tmp/`, binaries in ignored `bin/`, and active incremental artifacts intact.
- Do not force or lazily detach mounts, terminate unrelated processes, modify excluded dotfiles, or claim macOS runtime support.
- Never: publish releases, tags, packages, or production deployments automatically without explicit user authorization.
- Persist standing project rules here; keep task history, progress and test results outside agent instructions.
