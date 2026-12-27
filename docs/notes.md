# Notes and Execution Details

## Differences from Native Execution

- **Trust boundary**: Default workspace mode is `:rw` (matching native `cargo test`), exposing workspace files including `.git` and `.cargo/config.toml` read-write. Use `--cow` (in-memory Copy-on-Write with `--show-diff` / `--commit-cow`) or `--ro`, plus `--sandbox` on Linux, for untrusted code.
- **Background processes**: Guest background processes still running after the main test binary exits are terminated immediately on VM exit.
- **No PTY by default**: Stdio is bridged over raw pipes, so `libtest` defaults to monochrome output unless `--color always` or `CLICOLOR_FORCE=1` is passed.
- **Windows path mirroring and permissions**: Windows drive paths (`C:\...`) cannot be mirrored verbatim into Linux and map to `/workspace`. Runtime `std::env::var("CARGO_MANIFEST_DIR")` is rewritten, while compile-time `env!("CARGO_MANIFEST_DIR")` bakes Windows paths. Because 9P host files on Windows lack Unix `+x` bits, `cargo-unkernel` stages the executed binary and runtime `CARGO_BIN_EXE_*` / `NEXTEST_BIN_EXE_*` binaries into guest tmpfs (`/tmp`) with `0755` permissions. Prefer `std::env::var("CARGO_BIN_EXE_...")` over `env!(...)` in integration tests targeting Windows hosts.
- **Guest `/tmp` and vCPUs**: Guest `/tmp` is RAM-backed `tmpfs` (about half of `--mem`). `--cpus` defaults to `1`; pass `--cpus 4` for parallel `libtest` execution.

## Argument Forwarding and Path Rules

Put runner options before Cargo options. Use `--cargo-args` when a flag should go to Cargo rather than the runner, such as Cargo's own `--verbose` or `--help`:

```bash
cargo unkernel test --mem 512 --cargo-args --verbose --lib my_test -- --nocapture
cargo unkernel test --cargo-args --help
cargo unkernel test --no-run
```

The standard `--` separates Cargo options from test or program arguments. Invocations that execute no guest binary (`--no-run`, `nextest archive`) do not start a guest session.

Relative host paths in `--mount`, `--bundle`, `--distro-file`, and `--cache-dir` resolve relative to the directory where you invoke `cargo unkernel`, across all workspace members.

## Releasing

After CI passes on `main`, trigger the Release workflow with `patch`, `minor`, or `major`:

```bash
gh workflow run release.yml --ref main -f version_bump=patch
```

The workflow verifies the package, pushes the version commit and annotated tag together, publishes to crates.io via Trusted Publishing, and attaches four binary archives plus `SHA256SUMS.txt` to the GitHub Release. If a step fails after the tag is pushed, re-run the failed jobs in the same workflow run.
