# Development

Commands for building, testing, and running `tbf-new` locally.
Project rules and invariants live in [AGENTS.md](AGENTS.md); this file is
only the command reference.

## Prerequisites

```bash
# Stable toolchain plus clippy and rustfmt components
rustup toolchain install stable
rustup component add clippy rustfmt

# Linux only: .cargo/config.toml links with mold
sudo apt-get install -y clang mold pkg-config libssl-dev
mold --version
```

Verify the toolchain:

```bash
rustc --version
cargo --version
rustup show
```

## Everyday loop

```bash
cargo check --all-targets        # type-check without linking (fastest feedback)
cargo build                      # debug build -> target/debug/tbf-new
cargo build --all-targets        # include tests and examples
cargo test                       # unit tests + doctests (never touches the network)
cargo clippy --all-targets -- -D warnings
cargo fmt --all                  # format in place (rustfmt.toml: 100 cols)
cargo fmt --all -- --check       # check formatting without changing files
```

Run a single test by name substring:

```bash
cargo test range_len             # tests whose name contains "range_len"
cargo test --doc                 # doctests only
cargo test -- --nocapture        # show println!/eprintln! output from tests
```

With a backtrace on failure:

```bash
RUST_BACKTRACE=1 cargo test some_failing_test
```

## Run the CLI locally

```bash
cargo run -- --help
cargo run -- --version
cargo run -- exact --help        # help for any subcommand
```

Examples (these probe live Twitch/CDN endpoints, so treat them as manual
smoke tests, not as part of the automated test suite):

```bash
# Exact timestamp lookup
cargo run -- exact arquel 316969565142 "2026-09-30 10:00"

# Same, with a wider offset window and JSON output (stdout stays machine-readable)
cargo run -- --window 60 --json exact arquel 316969565142 "2026-09-30 10:00"

# Range scan; --all keeps scanning after the first hit, --yes skips the
# large-range confirmation prompt
cargo run -- bruteforce arquel 316969565142 1790752800 1790752900
cargo run -- bruteforce --all --yes arquel 316969565142 1790752800 1790752900

# Clips in a VOD offset range (seconds)
cargo run -- clipforce 316969565142 0 3600

# Live stream, channel VOD list, tracker page, playlist fix
cargo run -- live arquel
cargo run -- vods --type archive arquel
cargo run -- vods --months 12 arquel        # deeper hidden-history scan (default 3)
cargo run -- vods --source sullygnome arquel  # one tracker source only (default: all)
cargo run -- link https://streamscharts.com/channels/arquel/streams/316969565142
cargo run -- fix "https://example.com/playlist.m3u8" fixed_playlist.m3u8
```

Global flags can go before or after the subcommand: `--threads`/`-t`
(concurrency, default 100), `--simple`/`-s` (minimal output),
`--progressbar`/`-p`, `--window`, `--cdn` (repeatable, capped at 64 hosts),
`--cookies`, `--json`, `--yes` (scan commands). Per-command applicability is
documented in each subcommand's `--help`.

Environment fallbacks: `TBF_CDNS` (comma-separated, same as `--cdn`) and
`TBF_COOKIES` (same as `--cookies`, tracker requests only).

Exit codes: `0` found, `1` clean miss, `2` error (network outage is an
error, never a miss). Check after a run with:

```bash
cargo run --quiet -- exact arquel 316969565142 "2026-09-30 10:00"; echo "exit: $?"
```

With no subcommand, `cargo run` starts the interactive prompt mode
(dialoguer prompts, no TUI).

## Release build

```bash
cargo build --release            # target/release/tbf-new (fat LTO, stripped)
./target/release/tbf-new --help
```

## Dependencies and toolchain updates

```bash
rustup update stable             # update rustc/cargo/rustup itself
cargo update --dry-run --verbose # preview lockfile updates; "available:" = behind latest
cargo update                     # apply them to Cargo.lock within Cargo.toml constraints
cargo tree --depth 1             # direct dependencies and resolved versions
cargo tree --invert scraper      # who depends on a given crate
```

To check a breaking-version bump (edit the constraint in `Cargo.toml`
first, then `cargo update`, then run the full test suite):

```bash
cargo +1.88 test --locked        # verify the declared MSRV (rust-version) still holds
```

Note: the lockfile is resolved to the highest versions compatible with
`rust-version` in `Cargo.toml`, so `MSRV` breakage shows up as pinned older
versions rather than build failures.

## Documentation

```bash
cargo doc --workspace --no-deps --open
```

## Pre-commit checklist (mirrors CI and AGENTS.md)

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo build --locked
cargo test --locked
```

CI (`.github/workflows/ci.yml`) runs exactly these four commands on
ubuntu-latest with the stable toolchain.

## Editor

Zed tasks are preconfigured in `.zed/tasks.json` (check, build, test,
clippy strict, fmt check, doc, run) and rust-analyzer is configured in
`.zed/settings.json` to run clippy with `-D warnings` on save/diagnostics.
Run them from the command palette via "task: spawn".

## Cleanup

```bash
cargo clean                      # remove target/ (full rebuild next time)
du -sh target                    # check build directory size
```
