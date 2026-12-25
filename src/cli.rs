use std::collections::HashSet;
use std::path::{Path, PathBuf};

use clap::parser::ValueSource;
use clap::{ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use unkernel_rs::DEFAULT_UNKERNEL_VERSION;

/// Env var carrying serialized runner flags from `cargo unkernel test|run|...` to `cargo-unkernel <bin>`.
pub const CARGO_UNKERNEL_OPTS_ENV: &str = "CARGO_UNKERNEL_OPTS";

const CARGO_ARGS_SEPARATOR: &str = "--cargo-args";
const WRAPPER_AFTER_HELP: &str = "Put runner options before Cargo options; use --cargo-args \
to explicitly start the Cargo argument list. Use -- as usual before test or program arguments.";

/// Default RAM in MiB for Alpine / minimal initrd guests.
pub const DEFAULT_MEM_MIB: u32 = 256;
/// Default RAM in MiB when `--distro auto` selects Debian glibc rootfs.
pub const DEFAULT_DEBIAN_MEM_MIB: u32 = 384;

/// Mount mode for the workspace / project directory inside the guest Linux VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum MountMode {
    /// Read-write mount (default, matches normal `cargo run` / `cargo test` semantics).
    #[default]
    Rw,
    /// In-memory Copy-on-Write overlay (guest writes never mutate host files unless committed).
    Cow,
    /// Read-only mount (guest writes to workspace fail with EROFS).
    Ro,
}

impl MountMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rw => "rw",
            Self::Cow => "cow",
            Self::Ro => "ro",
        }
    }
}

/// Linker selection mode for `cargo unkernel test | run | build | bench | nextest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum LinkerChoice {
    /// Respect existing user linker config, else auto-pick zigbuild (if C deps/gnu), cross-gcc, or sysroot rust-lld.
    #[default]
    Auto,
    /// Force `cargo-zigbuild` (`zig cc`) linker/CC shim.
    Zig,
    /// Force `rustc` sysroot `rust-lld` (pure-Rust musl targets).
    Lld,
    /// Force cross-gcc (`aarch64-linux-musl-gcc` / `aarch64-linux-gnu-gcc`).
    Gcc,
    /// Do not inject any linker configuration.
    None,
}

/// VM isolation policy inside the `cargo unkernel test` / `nextest` ephemeral session server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum SessionIsolation {
    /// Reuse one restored Linux VM across all test binaries in the Cargo run (fastest; matches native `cargo test`).
    #[default]
    Session,
    /// Restore a fresh pristine VM from the in-memory `RamSnapshot` for every test binary.
    Binary,
}

/// Shared VM configuration options (accepted by runner, wrapper, `warm`, and `exec`).
#[derive(Args, Debug, Clone)]
pub struct VmArgs {
    /// Guest Linux RAM in MiB (48..=2048; default: 256, or 384 when --distro auto picks debian).
    #[arg(long, env = "CARGO_UNKERNEL_MEM", value_parser = clap::value_parser!(u32).range(48..=2048))]
    pub mem: Option<u32>,

    /// Guest virtual CPUs (1..=16).
    #[arg(
        long,
        env = "CARGO_UNKERNEL_CPUS",
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(unkernel_rs::host::MAX_VCPUS))
    )]
    pub cpus: u32,

    /// Guest distro rootfs image ("auto", "alpine", "debian", or "none"; `warm` also accepts "all").
    #[arg(long, env = "CARGO_UNKERNEL_DISTRO", default_value = "auto")]
    pub distro: String,

    /// Explicit path to a local .erofs / .ext4 distro image.
    #[arg(long, env = "CARGO_UNKERNEL_DISTRO_FILE")]
    pub distro_file: Option<PathBuf>,

    /// Explicit path to a local unkernel.wasm bundle.
    #[arg(long, env = "CARGO_UNKERNEL_BUNDLE")]
    pub bundle: Option<PathBuf>,

    /// Override the unkernel-rs / cargo-unkernel artifact cache directory.
    #[arg(long, env = "CARGO_UNKERNEL_CACHE_DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Upstream unkernel release version to fetch and verify.
    #[arg(
        long,
        env = "CARGO_UNKERNEL_VERSION",
        default_value = DEFAULT_UNKERNEL_VERSION
    )]
    pub unkernel_version: String,

    /// Never access the network for artifact downloads; fail if not already cached.
    #[arg(long, env = "CARGO_UNKERNEL_OFFLINE", value_parser = clap::builder::BoolishValueParser::new())]
    pub offline: bool,

    /// Force recompilation of the guest kernel .cwasm cache.
    #[arg(long)]
    pub rebuild_cache: bool,

    /// Compile the kernel from Wasm without reading or writing compiled code on disk.
    #[arg(long)]
    pub no_disk_cache: bool,

    /// Disable Cranelift guest aarch64 JIT (run interpreter-only).
    #[arg(long, env = "CARGO_UNKERNEL_NO_JIT", value_parser = clap::builder::BoolishValueParser::new())]
    pub no_jit: bool,

    /// Disable live-RAM (.ukram) warm boot snapshot caching.
    #[arg(long, env = "CARGO_UNKERNEL_NO_SNAPSHOT", value_parser = clap::builder::BoolishValueParser::new())]
    pub no_snapshot: bool,

    /// Force regeneration of the cached .ukram live-RAM snapshot.
    #[arg(long)]
    pub rebuild_snapshot: bool,

    /// Enable opt-in outbound networking (air-gapped by default).
    #[arg(long, env = "CARGO_UNKERNEL_NET", value_parser = clap::builder::BoolishValueParser::new())]
    pub net: bool,

    /// Allow outbound DNS/TCP only to these domains/subdomains (repeatable; implies --net).
    #[arg(
        long = "allow-host",
        env = "CARGO_UNKERNEL_ALLOW_HOSTS",
        value_delimiter = ','
    )]
    pub allow_hosts: Vec<String>,

    /// Allow outbound connections to private/LAN/loopback IPv4 ranges when --net is enabled.
    #[arg(long, env = "CARGO_UNKERNEL_ALLOW_LAN", value_parser = clap::builder::BoolishValueParser::new())]
    pub allow_lan: bool,

    /// Hard VM wall-clock timeout in milliseconds (enforced via Wasmtime epoch interruption).
    #[arg(long, env = "CARGO_UNKERNEL_TIMEOUT_MS")]
    pub timeout_ms: Option<u64>,

    /// Enable outer Linux Landlock + PR_SET_NO_NEW_PRIVS self-sandboxing.
    #[arg(long, env = "CARGO_UNKERNEL_SANDBOX", value_parser = clap::builder::BoolishValueParser::new())]
    pub sandbox: bool,

    /// Require Landlock sandboxing (fail closed if unsupported).
    #[arg(long, env = "CARGO_UNKERNEL_REQUIRE_SANDBOX", value_parser = clap::builder::BoolishValueParser::new())]
    pub require_sandbox: bool,

    /// Forward raw Linux kernel dmesg/console output to host stderr.
    #[arg(long, env = "CARGO_UNKERNEL_CONSOLE", value_parser = clap::builder::BoolishValueParser::new())]
    pub console: bool,

    /// Print runner diagnostics (mounts, snapshot hit/miss, timings) to stderr.
    #[arg(short = 'v', long, env = "CARGO_UNKERNEL_VERBOSE", value_parser = clap::builder::BoolishValueParser::new())]
    pub verbose: bool,
}

impl VmArgs {
    /// Resolve relative host paths against `base` (absolute paths are unchanged).
    pub fn resolve_host_paths(&mut self, base: &Path) {
        for path in [&mut self.distro_file, &mut self.bundle, &mut self.cache_dir]
            .into_iter()
            .flatten()
        {
            *path = base.join(&*path);
        }
    }

    /// Resolve memory ceiling for a given effective distro name.
    pub fn effective_mem(&self, resolved_distro: Option<&str>) -> u32 {
        if let Some(m) = self.mem {
            return m;
        }
        if resolved_distro == Some("debian") {
            DEFAULT_DEBIAN_MEM_MIB
        } else {
            DEFAULT_MEM_MIB
        }
    }
}

/// Options specific to executing a Cargo binary or guest command.
#[derive(Args, Debug, Clone)]
pub struct RunOptions {
    #[command(flatten)]
    pub vm: VmArgs,

    /// Workspace mount mode: rw (default), cow (Copy-on-Write), or ro (read-only).
    #[arg(
        long,
        value_enum,
        env = "CARGO_UNKERNEL_MOUNT_MODE",
        default_value_t = MountMode::Rw
    )]
    pub mount_mode: MountMode,

    /// Shorthand for --mount-mode cow (stage workspace edits in memory without touching host files).
    #[arg(long, env = "CARGO_UNKERNEL_COW", value_parser = clap::builder::BoolishValueParser::new())]
    pub cow: bool,

    /// Shorthand for --mount-mode ro.
    #[arg(long)]
    pub ro: bool,

    /// Shorthand for --mount-mode rw.
    #[arg(long)]
    pub rw: bool,

    /// Additional 9P2000.L mounts in HOST_DIR:GUEST_PATH[:ro|rw|cow] format.
    #[arg(short = 'm', long = "mount")]
    pub mounts: Vec<String>,

    /// Print staged Copy-on-Write workspace diff to stderr after execution (requires --cow).
    #[arg(long, env = "CARGO_UNKERNEL_SHOW_DIFF", value_parser = clap::builder::BoolishValueParser::new())]
    pub show_diff: bool,

    /// Commit staged Copy-on-Write workspace changes back to host when exit code is 0 (requires --cow).
    #[arg(long, env = "CARGO_UNKERNEL_COMMIT_COW", value_parser = clap::builder::BoolishValueParser::new())]
    pub commit_cow: bool,

    /// Mount workspace at /workspace instead of mirroring the host Unix path.
    #[arg(long, env = "CARGO_UNKERNEL_NO_MIRROR_PATHS", value_parser = clap::builder::BoolishValueParser::new())]
    pub no_mirror_paths: bool,

    /// Set or forward an environment variable (KEY=VAL sets value; KEY forwards from host env).
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,

    /// Forward host environment variables matching exact names or PREFIX_* globs (repeatable).
    #[arg(
        long = "env-pass",
        env = "CARGO_UNKERNEL_ENV_PASS",
        value_delimiter = ','
    )]
    pub env_pass: Vec<String>,

    /// Forward all host environment variables (except OS-breaking vars like PATH, LD_*).
    #[arg(long, env = "CARGO_UNKERNEL_PASS_ALL_ENV", value_parser = clap::builder::BoolishValueParser::new())]
    pub pass_all_env: bool,

    /// Override guest working directory.
    #[arg(long, env = "CARGO_UNKERNEL_CWD")]
    pub cwd: Option<String>,

    /// Guest user name or UID to run as (default: guest default).
    #[arg(short = 'u', long, env = "CARGO_UNKERNEL_USER")]
    pub user: Option<String>,

    /// Skip pre-boot ELF architecture/linker validation.
    #[arg(long)]
    pub skip_elf_check: bool,

    /// Resolved effective mount mode computed with CLI > env precedence (internal).
    #[arg(skip)]
    pub resolved_mount_mode: Option<MountMode>,
}

impl RunOptions {
    pub fn effective_mount_mode(&self) -> MountMode {
        if let Some(m) = self.resolved_mount_mode {
            return m;
        }
        if self.cow {
            MountMode::Cow
        } else if self.ro {
            MountMode::Ro
        } else if self.rw {
            MountMode::Rw
        } else {
            self.mount_mode
        }
    }

    /// Resolve mount mode precedence using clap's `ValueSource`:
    /// any mount flag passed explicitly on the CLI beats any env-sourced value.
    fn resolve_mount_mode_from_matches(
        &mut self,
        matches: &clap::ArgMatches,
    ) -> Result<(), clap::Error> {
        let cli_flags: Vec<(&str, MountMode)> = [
            ("cow", self.cow.then_some(MountMode::Cow)),
            ("ro", self.ro.then_some(MountMode::Ro)),
            ("rw", self.rw.then_some(MountMode::Rw)),
            ("mount_mode", Some(self.mount_mode)),
        ]
        .into_iter()
        .filter_map(|(id, mode)| {
            if matches.value_source(id) == Some(ValueSource::CommandLine) {
                mode.map(|m| (id, m))
            } else {
                None
            }
        })
        .collect();

        if cli_flags.len() > 1 {
            let names = cli_flags
                .iter()
                .map(|(n, _)| format!("--{}", n.replace('_', "-")))
                .collect::<Vec<_>>()
                .join(" and ");
            return Err(RunOnlyCli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("conflicting mount mode flags on command line: {names}"),
            ));
        }

        if let Some((_, mode)) = cli_flags.first() {
            self.resolved_mount_mode = Some(*mode);
            return Ok(());
        }

        // Fall back to env-sourced flags (CARGO_UNKERNEL_COW or CARGO_UNKERNEL_MOUNT_MODE).
        if self.cow {
            self.resolved_mount_mode = Some(MountMode::Cow);
        } else {
            self.resolved_mount_mode = Some(self.mount_mode);
        }
        Ok(())
    }

    /// Validate option invariants (e.g. `--show-diff` / `--commit-cow` require cow mode).
    pub fn validate(&self) -> Result<(), clap::Error> {
        let mode = self.effective_mount_mode();
        if (self.show_diff || self.commit_cow) && mode != MountMode::Cow {
            return Err(RunOnlyCli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                format!(
                    "--show-diff and --commit-cow require Copy-on-Write mode (--cow / --mount-mode cow), \
                     but effective mount mode is {}",
                    mode.as_str()
                ),
            ));
        }
        Ok(())
    }
}

/// Extra options specific to the `cargo unkernel test | run | build | bench | nextest` wrapper.
#[derive(Args, Debug, Clone)]
pub struct WrapperOptions {
    #[command(flatten)]
    pub run: RunOptions,

    /// Target triple to build and run (default: aarch64-unknown-linux-musl, or aarch64-unknown-linux-gnu with --glibc).
    #[arg(long)]
    pub target: Option<String>,

    /// Shorthand for --target aarch64-unknown-linux-gnu (uses Debian glibc guest).
    #[arg(long)]
    pub glibc: bool,

    /// Linker selection strategy (auto, zig, lld, gcc, none).
    #[arg(long, value_enum, default_value_t = LinkerChoice::Auto)]
    pub linker: LinkerChoice,

    /// Disable the in-process warm session server (boot/restore independently per test binary).
    #[arg(long, env = "CARGO_UNKERNEL_NO_SESSION", value_parser = clap::builder::BoolishValueParser::new())]
    pub no_session: bool,

    /// VM isolation policy for the session server (`session` shares one VM per Cargo run; `binary` restores a fresh VM per binary).
    #[arg(long, value_enum, env = "CARGO_UNKERNEL_ISOLATION", default_value_t = SessionIsolation::Session)]
    pub isolation: SessionIsolation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CargoWrapKind {
    Test,
    Run,
    Build,
    Bench,
    Nextest,
}

impl CargoWrapKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Run => "run",
            Self::Build => "build",
            Self::Bench => "bench",
            Self::Nextest => "nextest",
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "cargo-unkernel",
    version,
    about = "Cargo runner & wrapper to execute aarch64 Linux binaries inside a real Linux 7.x kernel via unkernel-rs",
    long_about = "Cargo runner & zero-config Cargo wrapper for executing aarch64 Linux binaries and tests inside a real Linux 7.x kernel via unkernel-rs: no Docker, no VM, no KVM.\n\n\
Zero-config usage:\n  cargo unkernel test\n  cargo unkernel run -- --help\n\n\
Or configure .cargo/config.toml:\n  [target.aarch64-unknown-linux-musl]\n  linker = \"rust-lld\"\n  runner = \"cargo-unkernel\""
)]
pub struct TopCli {
    #[command(subcommand)]
    pub command: TopCommand,
}

#[derive(Subcommand, Debug)]
pub enum TopCommand {
    /// Build and run `cargo test` inside unkernel with zero `.cargo/config.toml` setup.
    #[command(after_help = WRAPPER_AFTER_HELP)]
    Test {
        #[command(flatten)]
        opts: WrapperOptions,

        /// Arguments forwarded verbatim to `cargo test`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },

    /// Build and run `cargo run` inside unkernel with zero `.cargo/config.toml` setup.
    #[command(after_help = WRAPPER_AFTER_HELP)]
    Run {
        #[command(flatten)]
        opts: WrapperOptions,

        /// Arguments forwarded verbatim to `cargo run`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },

    /// Cross-compile for `aarch64-unknown-linux-musl` (or `--glibc`) using the resolved linker.
    #[command(after_help = WRAPPER_AFTER_HELP)]
    Build {
        #[command(flatten)]
        opts: WrapperOptions,

        /// Arguments forwarded verbatim to `cargo build`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },

    /// Build and run `cargo bench` inside unkernel.
    #[command(after_help = WRAPPER_AFTER_HELP)]
    Bench {
        #[command(flatten)]
        opts: WrapperOptions,

        /// Arguments forwarded verbatim to `cargo bench`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },

    /// Run `cargo nextest run` inside unkernel with the warm session server.
    #[command(after_help = WRAPPER_AFTER_HELP)]
    Nextest {
        #[command(flatten)]
        opts: WrapperOptions,

        /// Arguments forwarded verbatim to `cargo nextest`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },

    /// Execute a prebuilt Linux aarch64 binary inside unkernel (explicit Cargo runner subcommand).
    Runner {
        #[command(flatten)]
        opts: RunOptions,

        /// Path to the Linux binary to execute.
        binary: PathBuf,

        /// Arguments forwarded verbatim to the guest binary.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Pre-download unkernel.wasm + distro, compile .cwasm, and build the warm .ukram RAM snapshot.
    #[command(alias = "fetch")]
    Warm {
        #[command(flatten)]
        vm: VmArgs,
    },

    /// Inspect or clean cached .ukram warm boot snapshots.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },

    /// Execute an arbitrary command inside unkernel with the current workspace mounted.
    Exec {
        #[command(flatten)]
        opts: RunOptions,

        /// Command and arguments to execute inside the guest Linux VM.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Print or write a `.cargo/config.toml` runner snippet for the current project.
    Init {
        /// Write directly to `.cargo/config.toml` (refuses to overwrite existing target section unless `--force`).
        #[arg(long)]
        write: bool,

        /// Replace the entire `.cargo/config.toml` if it already exists, discarding its other settings.
        #[arg(long)]
        force: bool,

        /// Configure `aarch64-unknown-linux-gnu` instead of `aarch64-unknown-linux-musl`.
        #[arg(long)]
        glibc: bool,
    },

    /// Check Rust target stdlibs, linkers (`rust-lld`, `cargo-zigbuild`, cross-gcc), `$HOME` permissions, and cache state.
    Doctor {
        /// Override the cache directory to inspect.
        #[arg(long, env = "CARGO_UNKERNEL_CACHE_DIR")]
        cache_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum CacheAction {
    /// Show cached artifacts and warm .ukram snapshots.
    Status {
        /// Override the cache directory.
        #[arg(long, env = "CARGO_UNKERNEL_CACHE_DIR")]
        cache_dir: Option<PathBuf>,
    },
    /// Remove cached cargo-unkernel .ukram warm boot snapshots (and leftover temp files).
    Clean {
        /// Override the cache directory.
        #[arg(long, env = "CARGO_UNKERNEL_CACHE_DIR")]
        cache_dir: Option<PathBuf>,
    },
}

#[derive(Parser, Debug)]
#[command(name = "cargo-unkernel")]
struct RunOnlyCli {
    #[command(flatten)]
    opts: RunOptions,
}

#[derive(Parser, Debug)]
#[command(name = "cargo-unkernel")]
struct WrapperOnlyCli {
    #[command(flatten)]
    opts: WrapperOptions,
}

/// Parsed command ready for dispatch.
#[derive(Debug)]
pub enum ParsedCommand {
    RunBinary {
        opts: Box<RunOptions>,
        binary: PathBuf,
        args: Vec<String>,
    },
    CargoWrap {
        kind: CargoWrapKind,
        opts: Box<WrapperOptions>,
        /// Raw runner flags before the first Cargo arg (forwarded to runner via `CARGO_UNKERNEL_OPTS`).
        forwarded_runner_args: Vec<String>,
        cargo_args: Vec<String>,
    },
    Warm(Box<VmArgs>),
    Cache(CacheAction),
    Exec {
        opts: Box<RunOptions>,
        program: String,
        args: Vec<String>,
    },
    Init {
        write: bool,
        force: bool,
        glibc: bool,
    },
    Doctor {
        cache_dir: Option<PathBuf>,
    },
}

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "test", "run", "build", "bench", "nextest", "runner", "warm", "fetch", "cache", "exec", "init",
    "doctor", "help",
];

struct FlagSpec {
    long_value: HashSet<String>,
    short_value: HashSet<char>,
    known_long: HashSet<String>,
    known_short: HashSet<char>,
}

impl FlagSpec {
    fn from_command(cmd: &clap::Command) -> Self {
        let mut long_value = HashSet::new();
        let mut short_value = HashSet::new();
        let mut known_long = HashSet::new();
        let mut known_short = HashSet::new();

        for arg in cmd.get_arguments() {
            let takes_value = matches!(arg.get_action(), ArgAction::Set | ArgAction::Append);
            if let Some(long) = arg.get_long() {
                let f = format!("--{long}");
                known_long.insert(f.clone());
                if takes_value {
                    long_value.insert(f);
                }
            }
            for alias in arg.get_all_aliases().into_iter().flatten() {
                let f = format!("--{alias}");
                known_long.insert(f.clone());
                if takes_value {
                    long_value.insert(f);
                }
            }
            if let Some(ch) = arg.get_short() {
                known_short.insert(ch);
                if takes_value {
                    short_value.insert(ch);
                }
            }
            for ch in arg.get_all_short_aliases().into_iter().flatten() {
                known_short.insert(ch);
                if takes_value {
                    short_value.insert(ch);
                }
            }
        }

        // Standard help/version flags are never value-taking.
        known_long.insert("--help".into());
        known_long.insert("--version".into());
        known_short.insert('h');
        known_short.insert('V');

        Self {
            long_value,
            short_value,
            known_long,
            known_short,
        }
    }

    fn is_known_option_token(&self, tok: &str) -> bool {
        if let Some(rest) = tok.strip_prefix("--") {
            let name = rest.split('=').next().unwrap_or(rest);
            return self.known_long.contains(&format!("--{name}"));
        }
        if let Some(rest) = tok.strip_prefix('-') {
            if rest.is_empty() {
                return false;
            }
            for c in rest.chars() {
                if !self.known_short.contains(&c) {
                    return false;
                }
                if self.short_value.contains(&c) {
                    // Remainder of token is the attached value (e.g. `-eFOO=bar`).
                    return true;
                }
            }
            return true;
        }
        false
    }

    /// Return how many argv tokens this option consumes (1 for `--flag=val` or bool, 2 for `--flag val`).
    fn option_stride(&self, tok: &str) -> usize {
        if tok.starts_with("--") {
            if tok.contains('=') {
                1
            } else if self.long_value.contains(tok) {
                2
            } else {
                1
            }
        } else if let Some(rest) = tok.strip_prefix('-') {
            let chars: Vec<char> = rest.chars().collect();
            for (idx, ch) in chars.iter().enumerate() {
                if self.short_value.contains(ch) {
                    // If it's the last char (e.g. `-ve`), the value is in the next token.
                    return if idx + 1 == chars.len() { 2 } else { 1 };
                }
            }
            1
        } else {
            1
        }
    }
}

fn is_subcommand_name(token: &str) -> bool {
    !token.contains('/') && !token.contains('\\') && KNOWN_SUBCOMMANDS.contains(&token)
}

enum FirstPositional {
    None,
    At { index: usize, after_dash_dash: bool },
}

fn find_first_positional(slice: &[String], spec: &FlagSpec) -> FirstPositional {
    let mut i = 0;
    while i < slice.len() {
        let tok = slice[i].as_str();
        if tok == "--" {
            return if i + 1 < slice.len() {
                FirstPositional::At {
                    index: i + 1,
                    after_dash_dash: true,
                }
            } else {
                FirstPositional::None
            };
        }
        if tok.starts_with('-') && tok != "-" {
            i += spec.option_stride(tok);
            continue;
        }
        return FirstPositional::At {
            index: i,
            after_dash_dash: false,
        };
    }
    FirstPositional::None
}

/// Split wrapper options (belonging to `cargo-unkernel`) from trailing Cargo arguments.
/// Stops at the first token that is NOT a known `WrapperOptions` flag (or at `--`).
/// An explicit `--cargo-args` ends the wrapper options without becoming a Cargo argument.
fn split_wrapper_and_cargo_args(slice: &[String], spec: &FlagSpec) -> (Vec<String>, Vec<String>) {
    let mut i = 0;
    while i < slice.len() {
        let tok = slice[i].as_str();
        if tok == CARGO_ARGS_SEPARATOR {
            return (slice[..i].to_vec(), slice[i + 1..].to_vec());
        }
        if tok == "--" {
            // `--` itself belongs to Cargo (separates cargo args from test/bin args).
            break;
        }
        if tok == "--help" || tok == "-h" {
            // Let clap print wrapper subcommand help.
            return (slice[..=i].to_vec(), Vec::new());
        }
        if tok.starts_with('-') && tok != "-" && spec.is_known_option_token(tok) {
            let stride = spec.option_stride(tok);
            i = (i + stride).min(slice.len());
            continue;
        }
        break;
    }
    (slice[..i].to_vec(), slice[i..].to_vec())
}

/// Filter wrapper-only flags out of a slice so only `RunOptions` flags remain for
/// forwarding via `CARGO_UNKERNEL_OPTS` to the invoked runner binary.
fn extract_forwarded_runner_args(
    wrapper_opts_slice: &[String],
    run_spec: &FlagSpec,
) -> Vec<String> {
    let wrapper_spec = FlagSpec::from_command(&WrapperOnlyCli::command());
    let mut out = Vec::new();
    let mut i = 0;
    while i < wrapper_opts_slice.len() {
        let tok = &wrapper_opts_slice[i];
        let stride = wrapper_spec.option_stride(tok);
        let end = (i + stride).min(wrapper_opts_slice.len());
        if run_spec.is_known_option_token(tok) && tok != "--help" && tok != "-h" {
            out.extend_from_slice(&wrapper_opts_slice[i..end]);
        }
        i = end;
    }
    out
}

fn load_injected_opts_from_env() -> Result<Vec<String>, clap::Error> {
    let Ok(raw) = std::env::var(CARGO_UNKERNEL_OPTS_ENV) else {
        return Ok(Vec::new());
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(&raw).map_err(|e| {
        RunOnlyCli::command().error(
            clap::error::ErrorKind::InvalidValue,
            format!("invalid JSON in {CARGO_UNKERNEL_OPTS_ENV}: {e}"),
        )
    })
}

/// Parse CLI arguments supporting both Cargo runner mode (`cargo-unkernel [OPTS] <BIN> [ARGS...]`)
/// and Cargo subcommand mode (`cargo unkernel <SUBCOMMAND> ...`).
///
/// Guarantees that any flags after `<BINARY>` (including `--help`, `-V`, `--nocapture`, `--`)
/// are forwarded verbatim to the guest binary and never intercepted by `cargo-unkernel`.
pub fn parse_from<I, T>(iter: I) -> Result<ParsedCommand, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<String>,
{
    let injected = load_injected_opts_from_env()?;
    parse_from_with_injected(iter, &injected)
}

pub fn parse_from_with_injected<I, T>(
    iter: I,
    injected_runner_opts: &[String],
) -> Result<ParsedCommand, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<String>,
{
    let mut raw: Vec<String> = iter.into_iter().map(Into::into).collect();
    if raw.is_empty() {
        raw.push("cargo-unkernel".to_string());
    }
    let bin_name = raw[0].clone();

    // Support `cargo unkernel ...` where Cargo passes `"unkernel"` unconditionally as argv[1].
    let mut rest: &[String] = &raw[1..];
    if rest.first().map(String::as_str) == Some("unkernel") {
        rest = &rest[1..];
    }

    // Use WrapperOnlyCli spec so wrapper flags before a subcommand (e.g. `cargo unkernel --linker zig test`
    // or `cargo unkernel --isolation binary test`) are recognized during pre-subcommand scanning.
    let pre_scan_spec = FlagSpec::from_command(&WrapperOnlyCli::command());

    // Locate first positional token (even if flags preceded a subcommand, e.g. `cargo unkernel -v warm`).
    match find_first_positional(rest, &pre_scan_spec) {
        FirstPositional::None => {
            // If `--help` / `--version` / no args, delegate to TopCli; if runner flags were passed
            // without `<BINARY>` (e.g. `cargo-unkernel --cow`), show clear `runner` usage error.
            let has_help_or_ver = rest
                .iter()
                .any(|t| matches!(t.as_str(), "-h" | "--help" | "-V" | "--version"));
            if rest.is_empty() || (rest.len() == 1 && has_help_or_ver) {
                let mut full = Vec::with_capacity(rest.len() + 1);
                full.push(bin_name);
                full.extend_from_slice(rest);
                return parse_top_cli(full);
            }
            let mut full = Vec::with_capacity(rest.len() + 2);
            full.push(bin_name);
            full.push("runner".to_string());
            full.extend_from_slice(rest);
            parse_top_cli(full)
        }
        FirstPositional::At {
            index,
            after_dash_dash,
        } => {
            if !after_dash_dash && is_subcommand_name(&rest[index]) {
                let subcmd = rest[index].as_str();
                // Reorder any flags before subcmd after subcmd: `[flags..., subcmd, tail...]` -> `[subcmd, flags..., tail...]`.
                let mut reordered_tail = Vec::with_capacity(rest.len() - 1);
                reordered_tail.extend_from_slice(&rest[..index]);
                reordered_tail.extend_from_slice(&rest[index + 1..]);

                match subcmd {
                    "runner" => parse_run_slice(&bin_name, &reordered_tail, injected_runner_opts),
                    "exec" => parse_exec_slice(&bin_name, &reordered_tail),
                    "test" => parse_wrapper_slice(&bin_name, CargoWrapKind::Test, &reordered_tail),
                    "run" => parse_wrapper_slice(&bin_name, CargoWrapKind::Run, &reordered_tail),
                    "build" => {
                        parse_wrapper_slice(&bin_name, CargoWrapKind::Build, &reordered_tail)
                    }
                    "bench" => {
                        parse_wrapper_slice(&bin_name, CargoWrapKind::Bench, &reordered_tail)
                    }
                    "nextest" => {
                        parse_wrapper_slice(&bin_name, CargoWrapKind::Nextest, &reordered_tail)
                    }
                    _ => {
                        let mut full = Vec::with_capacity(reordered_tail.len() + 2);
                        full.push(bin_name);
                        full.push(subcmd.to_string());
                        full.extend(reordered_tail);
                        parse_top_cli(full)
                    }
                }
            } else {
                // Direct Cargo runner mode: `cargo-unkernel [OPTS] [--] <BINARY> [ARGS...]`.
                parse_run_slice(&bin_name, rest, injected_runner_opts)
            }
        }
    }
}

fn parse_top_cli(full: Vec<String>) -> Result<ParsedCommand, clap::Error> {
    let top = TopCli::try_parse_from(full)?;
    Ok(match top.command {
        TopCommand::Warm { vm } => ParsedCommand::Warm(Box::new(vm)),
        TopCommand::Cache { action } => ParsedCommand::Cache(action),
        TopCommand::Init {
            write,
            force,
            glibc,
        } => ParsedCommand::Init {
            write,
            force,
            glibc,
        },
        TopCommand::Doctor { cache_dir } => ParsedCommand::Doctor { cache_dir },
        TopCommand::Runner { opts, binary, args } => {
            opts.validate()?;
            ParsedCommand::RunBinary {
                opts: Box::new(opts),
                binary,
                args,
            }
        }
        TopCommand::Exec { opts, cmd } => {
            opts.validate()?;
            let mut it = cmd.into_iter();
            let program = it.next().unwrap_or_default();
            ParsedCommand::Exec {
                opts: Box::new(opts),
                program,
                args: it.collect(),
            }
        }
        TopCommand::Test { opts, cargo_args } => ParsedCommand::CargoWrap {
            kind: CargoWrapKind::Test,
            opts: Box::new(opts),
            forwarded_runner_args: Vec::new(),
            cargo_args,
        },
        TopCommand::Run { opts, cargo_args } => ParsedCommand::CargoWrap {
            kind: CargoWrapKind::Run,
            opts: Box::new(opts),
            forwarded_runner_args: Vec::new(),
            cargo_args,
        },
        TopCommand::Build { opts, cargo_args } => ParsedCommand::CargoWrap {
            kind: CargoWrapKind::Build,
            opts: Box::new(opts),
            forwarded_runner_args: Vec::new(),
            cargo_args,
        },
        TopCommand::Bench { opts, cargo_args } => ParsedCommand::CargoWrap {
            kind: CargoWrapKind::Bench,
            opts: Box::new(opts),
            forwarded_runner_args: Vec::new(),
            cargo_args,
        },
        TopCommand::Nextest { opts, cargo_args } => ParsedCommand::CargoWrap {
            kind: CargoWrapKind::Nextest,
            opts: Box::new(opts),
            forwarded_runner_args: Vec::new(),
            cargo_args,
        },
    })
}

fn parse_run_options(opt_argv: Vec<String>) -> Result<RunOptions, clap::Error> {
    let matches = RunOnlyCli::command().try_get_matches_from(opt_argv)?;
    let mut parsed = RunOnlyCli::from_arg_matches(&matches)?;
    parsed.opts.resolve_mount_mode_from_matches(&matches)?;
    parsed.opts.validate()?;
    Ok(parsed.opts)
}

fn strip_mount_mode_flags(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if matches!(tok, "--cow" | "--ro" | "--rw") || tok.starts_with("--mount-mode=") {
            i += 1;
            continue;
        }
        if tok == "--mount-mode" {
            i += 2;
            continue;
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

fn has_mount_mode_flag(tokens: &[String]) -> bool {
    tokens.iter().any(|t| {
        matches!(t.as_str(), "--cow" | "--ro" | "--rw" | "--mount-mode")
            || t.starts_with("--mount-mode=")
    })
}

fn parse_run_slice(
    bin_name: &str,
    slice: &[String],
    injected_runner_opts: &[String],
) -> Result<ParsedCommand, clap::Error> {
    let run_spec = FlagSpec::from_command(&RunOnlyCli::command());
    match find_first_positional(slice, &run_spec) {
        FirstPositional::None => {
            let mut full = Vec::with_capacity(slice.len() + 2);
            full.push(bin_name.to_string());
            full.push("runner".to_string());
            full.extend_from_slice(slice);
            parse_top_cli(full)
        }
        FirstPositional::At {
            index,
            after_dash_dash,
        } => {
            let opt_end = if after_dash_dash { index - 1 } else { index };
            let cli_opts = &slice[..opt_end];
            // If explicit CLI specifies a mount mode, let it override any mount mode injected
            // via `CARGO_UNKERNEL_OPTS` instead of triggering an ArgumentConflict.
            let effective_injected = if has_mount_mode_flag(cli_opts) {
                strip_mount_mode_flags(injected_runner_opts)
            } else {
                injected_runner_opts.to_vec()
            };
            let mut opt_argv = Vec::with_capacity(1 + effective_injected.len() + opt_end);
            opt_argv.push(bin_name.to_string());
            opt_argv.extend(effective_injected);
            opt_argv.extend_from_slice(cli_opts);
            let opts = parse_run_options(opt_argv)?;
            let binary = PathBuf::from(&slice[index]);
            let args = slice[index + 1..].to_vec();
            Ok(ParsedCommand::RunBinary {
                opts: Box::new(opts),
                binary,
                args,
            })
        }
    }
}

fn parse_exec_slice(bin_name: &str, slice: &[String]) -> Result<ParsedCommand, clap::Error> {
    let run_spec = FlagSpec::from_command(&RunOnlyCli::command());
    match find_first_positional(slice, &run_spec) {
        FirstPositional::None => {
            let mut full = Vec::with_capacity(slice.len() + 2);
            full.push(bin_name.to_string());
            full.push("exec".to_string());
            full.extend_from_slice(slice);
            parse_top_cli(full)
        }
        FirstPositional::At {
            index,
            after_dash_dash,
        } => {
            let opt_end = if after_dash_dash { index - 1 } else { index };
            let mut opt_argv = Vec::with_capacity(opt_end + 1);
            opt_argv.push(bin_name.to_string());
            opt_argv.extend_from_slice(&slice[..opt_end]);
            let opts = parse_run_options(opt_argv)?;
            let program = slice[index].clone();
            let args = slice[index + 1..].to_vec();
            Ok(ParsedCommand::Exec {
                opts: Box::new(opts),
                program,
                args,
            })
        }
    }
}

fn parse_wrapper_slice(
    bin_name: &str,
    kind: CargoWrapKind,
    slice: &[String],
) -> Result<ParsedCommand, clap::Error> {
    let wrapper_spec = FlagSpec::from_command(&WrapperOnlyCli::command());
    let run_spec = FlagSpec::from_command(&RunOnlyCli::command());

    let (opt_slice, cargo_args) = split_wrapper_and_cargo_args(slice, &wrapper_spec);

    // If `--help` / `-h` was asked for the wrapper subcommand itself, render `TopCli` subcommand help.
    if opt_slice.iter().any(|t| t == "--help" || t == "-h") {
        let mut full = vec![bin_name.to_string(), kind.as_str().to_string()];
        full.extend(opt_slice);
        return parse_top_cli(full);
    }

    let mut opt_argv = Vec::with_capacity(opt_slice.len() + 1);
    opt_argv.push(bin_name.to_string());
    opt_argv.extend_from_slice(&opt_slice);

    let matches = WrapperOnlyCli::command().try_get_matches_from(opt_argv)?;
    let mut parsed = WrapperOnlyCli::from_arg_matches(&matches)?;
    parsed.opts.run.resolve_mount_mode_from_matches(&matches)?;
    parsed.opts.run.validate()?;

    let forwarded_runner_args = extract_forwarded_runner_args(&opt_slice, &run_spec);

    Ok(ParsedCommand::CargoWrap {
        kind,
        opts: Box::new(parsed.opts),
        forwarded_runner_args,
        cargo_args,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_cargo_runner_forwards_help_and_test_flags_verbatim() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "target/aarch64-unknown-linux-musl/debug/deps/my_crate-abc123",
                "--nocapture",
                "--help",
                "--test-threads=1",
                "--exact",
                "tests::my_test",
            ],
            &[],
        )
        .expect("parse direct runner args");

        match cmd {
            ParsedCommand::RunBinary { opts, binary, args } => {
                assert_eq!(
                    binary,
                    PathBuf::from("target/aarch64-unknown-linux-musl/debug/deps/my_crate-abc123")
                );
                assert_eq!(
                    args,
                    vec![
                        "--nocapture",
                        "--help",
                        "--test-threads=1",
                        "--exact",
                        "tests::my_test"
                    ]
                );
                assert_eq!(opts.vm.mem, None);
                assert_eq!(opts.vm.effective_mem(Some("alpine")), 256);
                assert_eq!(opts.vm.effective_mem(Some("debian")), 384);
                assert_eq!(opts.vm.distro, "auto");
                assert_eq!(opts.effective_mount_mode(), MountMode::Rw);
                assert!(!opts.vm.net);
            }
            other => panic!("expected RunBinary, got {other:?}"),
        }
    }

    #[test]
    fn supports_clustered_short_flags_and_flags_before_subcommand() {
        let cmd = parse_from_with_injected(
            ["cargo-unkernel", "-ve", "FOO=bar", "/tmp/app", "--help"],
            &[],
        )
        .expect("parse clustered -ve");
        match cmd {
            ParsedCommand::RunBinary { opts, binary, args } => {
                assert!(opts.vm.verbose);
                assert_eq!(opts.env, vec!["FOO=bar"]);
                assert_eq!(binary, PathBuf::from("/tmp/app"));
                assert_eq!(args, vec!["--help"]);
            }
            other => panic!("expected RunBinary, got {other:?}"),
        }

        let cmd2 = parse_from_with_injected(
            ["cargo-unkernel", "unkernel", "-v", "warm", "--mem", "128"],
            &[],
        )
        .expect("parse flag before subcommand");
        match cmd2 {
            ParsedCommand::Warm(vm) => {
                assert!(vm.verbose);
                assert_eq!(vm.mem, Some(128));
            }
            other => panic!("expected Warm, got {other:?}"),
        }
    }

    #[test]
    fn wrapper_subcommands_split_unkernel_and_cargo_args() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "unkernel",
                "test",
                "--cow",
                "--mem",
                "512",
                "--lib",
                "--",
                "--nocapture",
            ],
            &[],
        )
        .expect("parse cargo unkernel test");
        match cmd {
            ParsedCommand::CargoWrap {
                kind,
                opts,
                forwarded_runner_args,
                cargo_args,
            } => {
                assert_eq!(kind, CargoWrapKind::Test);
                assert_eq!(opts.run.effective_mount_mode(), MountMode::Cow);
                assert_eq!(opts.run.vm.mem, Some(512));
                assert_eq!(forwarded_runner_args, vec!["--cow", "--mem", "512"]);
                assert_eq!(cargo_args, vec!["--lib", "--", "--nocapture"]);
            }
            other => panic!("expected CargoWrap, got {other:?}"),
        }
    }

    #[test]
    fn explicit_cargo_args_separator_preserves_overlapping_flags_and_harness_args() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "unkernel",
                "test",
                "--mem",
                "512",
                "--cargo-args",
                "--verbose",
                "--offline",
                "--lib",
                "tests::example",
                "--",
                "--cargo-args",
                "--exact",
            ],
            &[],
        )
        .expect("parse explicit Cargo arguments");
        let ParsedCommand::CargoWrap {
            opts,
            forwarded_runner_args,
            cargo_args,
            ..
        } = cmd
        else {
            panic!("expected CargoWrap");
        };
        assert_eq!(opts.run.vm.mem, Some(512));
        assert_eq!(forwarded_runner_args, ["--mem", "512"]);
        assert_eq!(
            cargo_args,
            [
                "--verbose",
                "--offline",
                "--lib",
                "tests::example",
                "--",
                "--cargo-args",
                "--exact",
            ]
        );
    }

    #[test]
    fn explicit_runner_subcommand_forwards_binary_flags() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "runner",
                "--cow",
                "./target/demo",
                "--help",
                "--flag",
            ],
            &[],
        )
        .expect("parse explicit runner");
        match cmd {
            ParsedCommand::RunBinary { opts, binary, args } => {
                assert_eq!(opts.effective_mount_mode(), MountMode::Cow);
                assert_eq!(binary, PathBuf::from("./target/demo"));
                assert_eq!(args, vec!["--help", "--flag"]);
            }
            other => panic!("expected RunBinary, got {other:?}"),
        }
    }

    #[test]
    fn show_diff_without_cow_is_rejected() {
        let err = parse_from_with_injected(["cargo-unkernel", "--show-diff", "/tmp/app"], &[])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn cli_mount_mode_conflicts_on_double_cli_flags() {
        let err = parse_from_with_injected(["cargo-unkernel", "--cow", "--ro", "/tmp/app"], &[])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn relative_host_paths_resolve_against_the_given_base() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "--bundle",
                "k.wasm",
                "--cache-dir",
                "cache",
                "/tmp/app",
            ],
            &[],
        )
        .expect("parse relative paths");
        let ParsedCommand::RunBinary { mut opts, .. } = cmd else {
            panic!("expected RunBinary");
        };
        let base = std::env::temp_dir();
        let absolute = base.join("elsewhere").join("d.erofs");
        opts.vm.distro_file = Some(absolute.clone());
        opts.vm.resolve_host_paths(&base);
        assert_eq!(opts.vm.bundle, Some(base.join("k.wasm")));
        assert_eq!(opts.vm.cache_dir, Some(base.join("cache")));
        assert_eq!(opts.vm.distro_file, Some(absolute));
    }

    #[test]
    fn dynamic_flag_spec_stays_in_sync_with_clap() {
        let spec = FlagSpec::from_command(&RunOnlyCli::command());
        assert!(spec.long_value.contains("--mem"));
        assert!(spec.long_value.contains("--mount"));
        assert!(spec.short_value.contains(&'m'));
        assert!(spec.short_value.contains(&'e'));
        assert!(spec.short_value.contains(&'u'));
        assert!(!spec.long_value.contains("--cow"));
        assert!(!spec.short_value.contains(&'v'));
    }

    #[test]
    fn exec_subcommand_forwards_command_flags() {
        let cmd = parse_from_with_injected(
            [
                "cargo-unkernel",
                "exec",
                "--mem",
                "192",
                "--",
                "uname",
                "-a",
                "--help",
            ],
            &[],
        )
        .expect("parse exec");
        match cmd {
            ParsedCommand::Exec {
                opts,
                program,
                args,
            } => {
                assert_eq!(opts.vm.mem, Some(192));
                assert_eq!(program, "uname");
                assert_eq!(args, vec!["-a", "--help"]);
            }
            other => panic!("expected Exec, got {other:?}"),
        }
    }

    #[test]
    fn top_level_help_returns_display_help_error() {
        let err = parse_from_with_injected(["cargo-unkernel", "--help"], &[]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
