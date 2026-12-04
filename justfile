mod workspace_overlay 'crates/workspace-overlay/justfile'

set dotenv-load := false

default:
    @just --list

# Prepare development dependencies
setup:
    rustup component add clippy rustfmt llvm-tools-preview
    command -v cargo-llvm-cov >/dev/null || cargo install --locked cargo-llvm-cov
    cargo fetch --locked

build:
    cargo build --package workspace-overlay-cli --release --bins --locked
    mkdir -p bin
    cp target/release/workspace-overlay target/release/workspace-overlay-fixture bin/

# Build and register a protected workspace-overlay development override
dev-bootstrap $dotfiles_dir=(env_var("HOME") / ".dotfiles"):
    base="$(git describe --tags --abbrev=0 --match 'v[0-9]*' 2>/dev/null || echo v0.0.0)" && revision="$(git rev-parse --short HEAD 2>/dev/null || echo dev)" && WORKSPACE_OVERLAY_VERSION="999.0.0-dev--${base#v}+$revision" cargo build --package workspace-overlay-cli --release --bin workspace-overlay --locked
    mkdir -p bin
    cp target/release/workspace-overlay bin/
    bun run ./scripts/devBootstrap.ts

# Serve the shared verification workspace
run *args:
    cargo run --package workspace-overlay-cli --bin workspace-overlay-fixture --locked -- dev-workspace
    cargo run --package workspace-overlay-cli --bin workspace-overlay --locked -- overlay mount --config dev-workspace/workspace-overlay.toml --replace {{ args }}

stop *args:
    cargo run --package workspace-overlay-cli --bin workspace-overlay --locked -- overlay unmount --config dev-workspace/workspace-overlay.toml {{ args }}

status *args:
    cargo run --package workspace-overlay-cli --bin workspace-overlay --locked -- overlay status --config dev-workspace/workspace-overlay.toml {{ args }}

cli *args:
    cargo run --package workspace-overlay-cli --bin workspace-overlay --locked -- {{ args }}

run-ai *args:
    AGENT=1 cargo run --package workspace-overlay-cli --bin workspace-overlay --locked -- {{ args }}

# Exercise disposable real workspaces without resetting an edited dev-workspace.
test-local *args:
    cargo test --package workspace-overlay-cli --test runtime --locked -- {{ args }}

test-bootstrap:
    bun test ./scripts/devBootstrap.test.ts

[private]
_test:
    mkdir -p .tmp
    cargo test --package workspace-overlay-cli --all-targets --locked
    cargo test --package workspace-overlay-cli --doc --locked

[private]
_fmt-check:
    cargo fmt --package workspace-overlay-cli -- --check

[private]
_lint:
    cargo clippy --package workspace-overlay-cli --all-targets --locked -- -D warnings

coverage:
    mkdir -p .tmp
    cargo llvm-cov --package workspace-overlay-cli --exclude-from-report workspace-overlay --all-targets --locked --fail-under-lines 90

check: _fmt-check _lint _test coverage
    just workspace_overlay check

test: _test
    just workspace_overlay test

lint: _lint
    just workspace_overlay lint

fmt:
    cargo fmt --package workspace-overlay-cli --package workspace-overlay

fmt-check: _fmt-check
    just workspace_overlay fmt-check

# Remove ignored, reinstallable outputs and expired scratch files
clean:
    #!/bin/sh
    set -eu
    git config --no-includes --file .cleanup --list >/dev/null
    targets=$(git config --no-includes --file .cleanup --get-all clean.path) || test "$?" -eq 1
    printf '%s\n' "$targets" | while IFS= read -r target; do
        case "$target" in
            '') continue ;;
            /*|../*|*/../*|*/..|..|.|./*|*/./*) exit 1 ;;
            */) [ -d "$target" ] && [ ! -L "${target%/}" ] || continue ;;
            *) [ -f "$target" ] && [ ! -L "$target" ] || continue ;;
        esac
        git --literal-pathspecs clean -fdX -- "$target"
    done
    if [ -d .tmp ] && [ ! -L .tmp ] && git check-ignore -q -- .tmp/; then
        find .tmp -xdev -mindepth 1 -maxdepth 1 -type f -mtime +0 -ctime +0 \
            -exec git --literal-pathspecs clean -fX -- {} +
    fi
