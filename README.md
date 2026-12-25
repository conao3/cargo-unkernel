<p align="center">
  <img src="docs/assets/banner.png" alt="cargo-unkernel: Run aarch64 Linux Rust tests on a real Linux kernel with no Docker or VM" width="880">
</p>

<p align="center"><strong>Run aarch64 Linux Rust tests on a real Linux kernel with no Docker or VM</strong></p>

<p align="center">
  <a href="https://crates.io/crates/cargo-unkernel"><img src="https://img.shields.io/crates/v/cargo-unkernel" alt="crates.io"></a>
  <a href="https://github.com/conao3/cargo-unkernel/releases"><img src="https://img.shields.io/github/v/release/conao3/cargo-unkernel" alt="GitHub Release"></a>
  <a href="https://github.com/conao3/cargo-unkernel/actions/workflows/ci.yml"><img src="https://github.com/conao3/cargo-unkernel/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/cargo-unkernel" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="https://github.com/conao3/cargo-unkernel/stargazers"><img src="https://img.shields.io/github/stars/conao3/cargo-unkernel?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> |
  <a href="#features">Features</a> |
  <a href="#subcommands">Subcommands</a> |
  <a href="#notes--differences-from-native-execution">Notes</a> |
  <a href="#licensing">Licensing</a>
</p>

# cargo-unkernel

Run Linux `aarch64` Cargo binaries and tests (`aarch64-unknown-linux-musl` and `aarch64-unknown-linux-gnu`) inside a real Linux kernel powered by [`unkernel-rs`](https://github.com/NJannasch/unkernel-rs), with **no Docker, no VM, no KVM, no WSL2, and no root**.

## Quick Start

### Option 1: Zero-config Cargo wrapper (recommended)

Install from crates.io with `cargo install cargo-unkernel --locked`, or use
`cargo binstall cargo-unkernel` for a prebuilt binary from GitHub Releases.

Install the Rust target once and run `cargo unkernel test` directly, with no `.cargo/config.toml` edits required:

```bash
rustup target add aarch64-unknown-linux-musl

cargo unkernel test
cargo unkernel run -- --help
```

`cargo unkernel test` automatically:
1. Resolves the linker without clobbering existing Cargo config (`rustc` sysroot `rust-lld` for pure-Rust `musl`, or `cargo-zigbuild` / cross-gcc for C `-sys` crates and `--glibc`).
2. Starts an ephemeral in-process warm session server for the duration of the Cargo run so multi-binary test suites pay kernel/snapshot load only once (~20–30 ms per test binary instead of ~390 ms).
3. Tears down the session VM cleanly when Cargo exits.

Put runner options before Cargo options. Use `--cargo-args` when a flag should go
to Cargo rather than to the runner, such as Cargo's own `--verbose` or `--help`:

```bash
cargo unkernel test --mem 512 --cargo-args --verbose --lib my_test -- --nocapture
cargo unkernel test --cargo-args --help
cargo unkernel test --no-run
```

The regular `--` still separates Cargo options from test or program arguments.
Invocations that run no guest binary (`--no-run`, `nextest archive`) do not start
a guest session.

Relative host paths in `--mount`, `--bundle`, `--distro-file`, and `--cache-dir`
refer to the directory where you run `cargo unkernel`, for every workspace member.

### Option 2: `.cargo/config.toml` Cargo runner

Generate or add the runner config (`cargo unkernel init --write`):

```toml
[target.aarch64-unknown-linux-musl]
linker = "rust-lld"
runner = "cargo-unkernel"
```

Then use standard Cargo commands directly:

```bash
cargo test --target aarch64-unknown-linux-musl
cargo run --target aarch64-unknown-linux-musl -- --help
```

Optional warm-up before the first run (downloads and SHA-256 verifies `unkernel.wasm` + `alpine.erofs`, AOT-compiles `.cwasm`, and creates a reusable `.ukram` live-RAM checkpoint):

```bash
cargo unkernel warm
cargo unkernel doctor
```

## Features

- **Zero-infrastructure real Linux kernel:** Boots Linux in Wasmtime via `unkernel-rs` across Linux, macOS, and Windows.
- **Fast repeat runs via `.ukram` live-RAM snapshots & ephemeral session server:**
  - Standalone runner mode automatically caches clean base `.ukram` snapshots under `~/.cache/unkernel-rs/cargo-unkernel/snapshots/` (with single-flight file locking and `0700`/`0600` permissions) and restores via `kw_resume`.
  - `cargo unkernel test` / `bench` / `nextest` runs an in-process session server sharing a warm VM (`--isolation session`, default) or restoring fresh VMs from in-memory RAM snapshots (`--isolation binary`).
- **Auto distro detection (`--distro auto`, default):** Inspects ELF `PT_INTERP` before booting. Static/musl binaries run on Alpine (default 256 MiB), glibc (`ld-linux-aarch64`) binaries automatically select Debian (default 384 MiB), and `--glibc` targets `aarch64-unknown-linux-gnu`.
- **Cargo-friendly workspace & path mapping:** Uses `cargo metadata` (in wrapper mode) or nearest-workspace discovery, mirrors safe Unix paths so compile-time `env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_*")` work seamlessly, ensures writable `CARGO_TARGET_TMPDIR`, and filters/rewrites `LD_LIBRARY_PATH` and `CARGO_*` runtime variables.
- **Controlled isolation & opt-ins:**
  - Network is **air-gapped by default** (`--net` / `--allow-host <domain>` to opt in).
  - Workspace defaults to read-write (`--rw`, matching native `cargo test`); pass **`--cow`** (in-memory Copy-on-Write with `--show-diff` / `--commit-cow`) or **`--ro`** when you need a filesystem write boundary against host files.
  - Supports hard timeouts (`--timeout-ms`, exits `124`), outer Linux Landlock sandboxing (`--sandbox`), and distinct runner infrastructure exit code (`125`).

## Subcommands

- `cargo unkernel test [OPTS] [CARGO_ARGS...]`: Build and run `cargo test` with warm session server.
- `cargo unkernel run [OPTS] [CARGO_ARGS...]`: Build and run `cargo run` inside unkernel.
- `cargo unkernel build [OPTS] [CARGO_ARGS...]`: Cross-compile using the resolved linker (`rust-lld` / `cargo-zigbuild` / cross-gcc).
- `cargo unkernel bench [OPTS] [CARGO_ARGS...]`: Build and run `cargo bench`.
- `cargo unkernel nextest [OPTS] [NEXTEST_ARGS...]`: Run `cargo nextest` with the warm session server.
- `cargo-unkernel [OPTS] <BINARY> [ARGS...]` / `cargo unkernel runner [OPTS] <BINARY> [ARGS...]`: Direct Cargo runner invocation (all args after `<BINARY>` forwarded verbatim).
- `cargo unkernel warm [--distro alpine|debian|all|none]`: Pre-download artifacts and create `.ukram` snapshots.
- `cargo unkernel cache status | clean`: Inspect or clean cached `.ukram` snapshots.
- `cargo unkernel exec [OPTS] -- <CMD> [ARGS...]`: Run an ad-hoc command in the mounted workspace.
- `cargo unkernel init [--write] [--glibc]`: Print or append `.cargo/config.toml` runner config (`--force` replaces an existing file entirely).
- `cargo unkernel doctor`: Diagnose targets, linkers, `$HOME` `.cwasm` key permissions, and cache state.

## Notes & Differences from Native Execution

- **Trust boundary:** Default workspace mode is `:rw` (matching native `cargo test`), which exposes workspace files (including `.git` and `.cargo/config.toml`) read-write. Use `--cow` or `--ro` (plus `--sandbox` on Linux) for untrusted code.
- **Background processes:** Guest background processes left running after the main test binary exits are terminated immediately on VM exit.
- **No PTY by default:** Stdio is bridged via raw pipes (so `libtest` defaults to monochrome output unless `--color always` or `CLICOLOR_FORCE=1` is passed).
- **Windows path mirroring & permissions:** Windows drive paths (`C:\...`) cannot be mirrored verbatim into Linux and map to `/workspace`; runtime `std::env::var("CARGO_MANIFEST_DIR")` is rewritten, while compile-time `env!("CARGO_MANIFEST_DIR")` macros bake Windows paths. Because 9P host files on Windows lack Unix `+x` bits, `cargo-unkernel` automatically stages the executed binary and runtime `CARGO_BIN_EXE_*` / `NEXTEST_BIN_EXE_*` binaries into guest tmpfs (`/tmp`) with `0755` permissions (prefer `std::env::var("CARGO_BIN_EXE_...")` over `env!(...)` in integration tests targeting Windows hosts).
- **Guest `/tmp` & vCPUs:** Guest `/tmp` is RAM-backed `tmpfs` (~half of `--mem`), and `--cpus` defaults to `1` (pass `--cpus 4` for parallel `libtest` execution).

## Releasing

After CI passes on `main`, maintainers can run the Release workflow with
`patch`, `minor`, or `major` as the version bump.

```bash
gh workflow run release.yml --ref main -f version_bump=patch
```

The workflow verifies the package, pushes the version commit and annotated tag
together, and publishes to crates.io using Trusted Publishing. It attaches four
binary archives and `SHA256SUMS.txt` to the GitHub Release. If a step fails after
the tag is pushed, re-run the failed jobs in the same workflow run.

## Licensing

`cargo-unkernel` is licensed under **Apache-2.0** ([LICENSE](LICENSE)).

`cargo-unkernel` doesn't bundle `unkernel.wasm` or Linux distribution images. At runtime, `unkernel-rs` downloads and SHA-256 verifies upstream artifacts into the user's local cache directory (`~/.cache/unkernel-rs`):

- `unkernel.wasm` (Linux kernel) is licensed under **GPL-2.0-only** (`pithings/unkernel`).
- Distribution images (`alpine.erofs`, `debian.erofs`) remain under their respective upstream package licenses.
- Cached `.ukram` live-RAM snapshots live strictly in the local user cache directory and must not be redistributed without complying with the applicable upstream GPL-2.0 / distribution license terms.
