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
  <a href="docs/notes.md">Notes</a> |
  <a href="#licensing">Licensing</a>
</p>

# cargo-unkernel

Testing Linux `aarch64` Rust crates from macOS, Windows, or non-root Linux CI normally requires Docker, QEMU, or KVM. `cargo-unkernel` runs `aarch64-unknown-linux-musl` and `aarch64-unknown-linux-gnu` binaries and tests inside a real Linux kernel via [`unkernel-rs`](https://github.com/NJannasch/unkernel-rs) in Wasmtime, with **no Docker, no VM, no KVM, no WSL2, and no root**.

## Quick Start

Install from crates.io (or `cargo binstall cargo-unkernel` for a prebuilt binary), add the Rust target once, and run tests with zero `.cargo/config.toml` edits:

```bash
cargo install cargo-unkernel --locked
rustup target add aarch64-unknown-linux-musl

cargo unkernel test
cargo unkernel run -- --help
```

`cargo unkernel test` resolves the linker automatically (`rust-lld` for pure-Rust `musl`, or `cargo-zigbuild` / cross-gcc for C `-sys` crates and `--glibc`), runs an ephemeral in-process warm session server so multi-binary test suites pay kernel load only once (~20 to 30 ms per test binary compared to ~390 ms cold), and tears the VM down on exit.

### Alternative: `.cargo/config.toml` Cargo runner

```bash
cargo unkernel init --write
cargo test --target aarch64-unknown-linux-musl
```

Optional pre-warming and diagnostics (downloads and SHA-256 verifies `unkernel.wasm` + `alpine.erofs`, AOT-compiles `.cwasm`, and creates a reusable `.ukram` live-RAM checkpoint):

```bash
cargo unkernel warm
cargo unkernel doctor
```

## Features

- **Real Linux kernel in Wasmtime**: Runs across Linux, macOS, and Windows without Docker, KVM, or elevated privileges.
- **Fast repeat runs via `.ukram` snapshots**: Standalone runner mode caches base `.ukram` RAM checkpoints under `~/.cache/unkernel-rs/cargo-unkernel/snapshots/` (`kw_resume`); wrapper mode shares a warm VM (`--isolation session`, default) or restores per-binary RAM snapshots (`--isolation binary`).
- **Auto distro detection (`--distro auto`)**: Inspects ELF `PT_INTERP` before booting. Static/musl binaries use Alpine (256 MiB default); glibc binaries select Debian (384 MiB default) and `--glibc` targets `aarch64-unknown-linux-gnu`.
- **Workspace and Cargo path mapping**: Mirrors Unix workspace paths so `env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_*")` resolve cleanly, provides writable `CARGO_TARGET_TMPDIR`, and rewrites `LD_LIBRARY_PATH` and `CARGO_*` variables.
- **Controlled isolation**: Network is air-gapped by default (`--net` / `--allow-host <domain>` to opt in). Workspace defaults to `--rw`, with `--cow` (Copy-on-Write plus `--show-diff` / `--commit-cow`), `--ro`, hard timeouts (`--timeout-ms`, exit `124`), Linux Landlock (`--sandbox`), and runner error exit code `125`.

## Subcommands

| Command | Description |
|---|---|
| `cargo unkernel test [OPTS] [CARGO_ARGS...]` | Build and run `cargo test` with warm session server |
| `cargo unkernel run [OPTS] [CARGO_ARGS...]` | Build and run `cargo run` inside unkernel |
| `cargo unkernel build [OPTS] [CARGO_ARGS...]` | Cross-compile using the resolved linker |
| `cargo unkernel bench [OPTS] [CARGO_ARGS...]` | Build and run `cargo bench` |
| `cargo unkernel nextest [OPTS] [NEXTEST_ARGS...]` | Run `cargo nextest` with the warm session server |
| `cargo unkernel runner [OPTS] <BIN> [ARGS...]` | Direct Cargo runner invocation (also `cargo-unkernel <BIN>`) |
| `cargo unkernel warm [--distro alpine\|debian\|all\|none]` | Pre-download artifacts and build `.ukram` snapshots |
| `cargo unkernel cache status \| clean` | Inspect or clean cached `.ukram` snapshots |
| `cargo unkernel exec [OPTS] -- <CMD> [ARGS...]` | Run an ad-hoc command in the mounted workspace |
| `cargo unkernel init [--write] [--glibc]` | Print or append `.cargo/config.toml` runner config |
| `cargo unkernel doctor` | Diagnose targets, linkers, `.cwasm` key permissions, and cache |

See [docs/notes.md](docs/notes.md) for argument forwarding (`--cargo-args`), differences from native execution (Windows path mirroring, `/tmp`, PTY, trust boundary), and releasing.

## Licensing

`cargo-unkernel` is licensed under **Apache-2.0** ([LICENSE](LICENSE)).

`cargo-unkernel` does not bundle `unkernel.wasm` or Linux distribution images. At runtime, `unkernel-rs` downloads and SHA-256 verifies upstream artifacts into `~/.cache/unkernel-rs`:

- `unkernel.wasm` (Linux kernel): **GPL-2.0-only** (`pithings/unkernel`).
- Distribution images (`alpine.erofs`, `debian.erofs`): respective upstream package licenses.
- Cached `.ukram` live-RAM snapshots stay in your local cache directory and must not be redistributed without complying with upstream GPL-2.0 and distribution license terms.
