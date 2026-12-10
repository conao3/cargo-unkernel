# cargo-unkernel

Run `aarch64-unknown-linux-musl` Cargo binaries and tests inside a real Linux 7.x kernel powered by [`unkernel-rs`](https://github.com/NJannasch/unkernel-rs) — with **no Docker, no VM, no KVM, no WSL2, and no root**.

## Quick Start

Add `cargo-unkernel` as the target runner in `.cargo/config.toml`:

```toml
[target.aarch64-unknown-linux-musl]
linker = "rust-lld"
runner = "cargo-unkernel"
```

> `rust-lld` ships with `rustc` and links pure-Rust `aarch64-unknown-linux-musl` binaries statically with no external C cross-compiler. For crates with C dependencies (`ring`, `openssl-sys`, etc.), pair with `cargo-zigbuild` or `aarch64-linux-musl-gcc`.

Then run tests or binaries on macOS, Windows, or Linux directly:

```bash
rustup target add aarch64-unknown-linux-musl
cargo test --target aarch64-unknown-linux-musl
cargo run --target aarch64-unknown-linux-musl -- --help
```

Optional warm-up before the first run (downloads and SHA-256 verifies `unkernel.wasm` + `alpine.erofs`, AOT-compiles `.cwasm`, and creates a reusable `.ukram` live-RAM checkpoint):

```bash
cargo unkernel warm
```

## Features

- **Zero-infrastructure real Linux kernel:** Boots Linux 7.x in Wasmtime via `unkernel-rs` across macOS, Windows, and Linux.
- **Fast repeat runs via `.ukram` live-RAM snapshots:** Automatically caches a clean base VM RAM snapshot under `~/.cache/unkernel-rs/cargo-unkernel/snapshots/` and restores subsequent runs via `kw_resume` instead of cold-booting Linux every time.
- **Cargo-friendly workspace & path mapping:** Automatically discovers the Cargo workspace root, mounts it over 9P2000.L (mirroring safe Unix paths so `env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_*")` work seamlessly, falling back to `/workspace` on Windows), and rewrites path-bearing `CARGO_*` runtime variables.
- **Live stdio streaming & accurate exit codes:** Bridges `stdin`, `stdout`, and `stderr` over `kwtty` pipes with separated streams and preserves exit codes and signal terminations (`128 + sig`).
- **Safe defaults with explicit opt-ins:**
  - Air-gapped networking by default (`--net` / `--allow-host <domain>` to opt in).
  - Copy-on-Write workspace mode (`--cow` / `--show-diff` / `--commit-cow`) or read-only mode (`--ro`).
  - Configurable RAM (`--mem`, default `256` MiB), vCPUs (`--cpus`, default `1`), hard timeout (`--timeout-ms`), and outer Linux Landlock sandbox (`--sandbox`).
  - Controlled environment passthrough (`RUST_BACKTRACE`, `RUST_LOG`, `RUST_TEST_*`, `CARGO_PKG_*`, plus `-e KEY=VAL`, `--env-pass PREFIX_*`, or `--pass-all-env`).

## Configuration

Flags can be set in `.cargo/config.toml` or via `CARGO_UNKERNEL_*` environment variables:

```toml
[target.aarch64-unknown-linux-musl]
runner = ["cargo-unkernel", "--mem", "256", "--cow"]
```

Or per invocation:

```bash
CARGO_UNKERNEL_COW=1 CARGO_UNKERNEL_VERBOSE=1 cargo test --target aarch64-unknown-linux-musl
```

## Subcommands

Both `cargo-unkernel <subcmd>` and `cargo unkernel <subcmd>` are supported:

- `cargo-unkernel [OPTIONS] <BINARY> [ARGS...]` — Direct Cargo runner mode (all arguments after `<BINARY>` are passed verbatim to the guest binary).
- `cargo unkernel run [OPTIONS] <BINARY> [ARGS...]` — Explicit run subcommand.
- `cargo unkernel warm [VM_OPTIONS]` — Pre-download artifacts and create the `.ukram` warm snapshot.
- `cargo unkernel cache status | clean` — Inspect or remove cached `.ukram` snapshots.
- `cargo unkernel exec [OPTIONS] -- <CMD> [ARGS...]` — Run an ad-hoc command in the mounted workspace.

## Licensing

`cargo-unkernel` is dual-licensed under **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0** ([LICENSE-APACHE](LICENSE-APACHE)).

`cargo-unkernel` does **not** bundle `unkernel.wasm` or Linux distribution images. At runtime, `unkernel-rs` downloads and SHA-256 verifies upstream artifacts into the user's local cache directory (`~/.cache/unkernel-rs`):

- `unkernel.wasm` (Linux 7.x kernel) is licensed under **GPL-2.0-only** (`pithings/unkernel`).
- Distribution images (`alpine.erofs`, `debian.erofs`) remain under their respective upstream package licenses.
- Cached `.ukram` live-RAM snapshots live strictly in the local user cache directory and must not be redistributed without complying with the applicable upstream GPL-2.0 / distribution license terms.
