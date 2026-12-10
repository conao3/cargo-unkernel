use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};
use unkernel_rs::DEFAULT_UNKERNEL_VERSION;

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

/// Shared VM configuration options (accepted by `run`, direct runner mode, `warm`, and `exec`).
#[derive(Args, Debug, Clone)]
pub struct VmArgs {
    /// Guest Linux RAM in MiB (48..=2048).
    #[arg(long, env = "CARGO_UNKERNEL_MEM", default_value_t = 256)]
    pub mem: u32,

    /// Guest virtual CPUs (1..=16).
    #[arg(
        long,
        env = "CARGO_UNKERNEL_CPUS",
        default_value_t = 1,
        value_parser = clap::value_parser!(u32).range(1..=i64::from(unkernel_rs::host::MAX_VCPUS))
    )]
    pub cpus: u32,

    /// Guest distro rootfs image ("alpine", "debian", or "none").
    #[arg(long, env = "CARGO_UNKERNEL_DISTRO", default_value = "alpine")]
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
    #[arg(long = "allow-host")]
    pub allow_hosts: Vec<String>,

    /// Allow outbound connections to private/LAN/loopback IPv4 ranges when --net is enabled.
    #[arg(long)]
    pub allow_lan: bool,

    /// Hard VM wall-clock timeout in milliseconds (enforced via Wasmtime epoch interruption).
    #[arg(long, env = "CARGO_UNKERNEL_TIMEOUT_MS")]
    pub timeout_ms: Option<u64>,

    /// Enable outer Linux Landlock + PR_SET_NO_NEW_PRIVS self-sandboxing.
    #[arg(long, env = "CARGO_UNKERNEL_SANDBOX", value_parser = clap::builder::BoolishValueParser::new())]
    pub sandbox: bool,

    /// Require Landlock sandboxing (fail closed if unsupported).
    #[arg(long)]
    pub require_sandbox: bool,

    /// Forward raw Linux kernel dmesg/console output to host stderr.
    #[arg(long, env = "CARGO_UNKERNEL_CONSOLE", value_parser = clap::builder::BoolishValueParser::new())]
    pub console: bool,

    /// Print runner diagnostics (mounts, snapshot hit/miss, timings) to stderr.
    #[arg(short = 'v', long, env = "CARGO_UNKERNEL_VERBOSE", value_parser = clap::builder::BoolishValueParser::new())]
    pub verbose: bool,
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
    #[arg(long, env = "CARGO_UNKERNEL_COW", value_parser = clap::builder::BoolishValueParser::new(), conflicts_with_all = ["ro", "rw"])]
    pub cow: bool,

    /// Shorthand for --mount-mode ro.
    #[arg(long, conflicts_with_all = ["cow", "rw"])]
    pub ro: bool,

    /// Shorthand for --mount-mode rw.
    #[arg(long, conflicts_with_all = ["cow", "ro"])]
    pub rw: bool,

    /// Additional 9P2000.L mounts in HOST_DIR:GUEST_PATH[:ro|rw|cow] format.
    #[arg(short = 'm', long = "mount")]
    pub mounts: Vec<String>,

    /// Print staged Copy-on-Write workspace diff to stderr after execution.
    #[arg(long)]
    pub show_diff: bool,

    /// Commit staged Copy-on-Write workspace changes back to host when exit code is 0.
    #[arg(long)]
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
    #[arg(long)]
    pub cwd: Option<String>,

    /// Guest user name or UID to run as (default: guest default).
    #[arg(short = 'u', long)]
    pub user: Option<String>,

    /// Skip pre-boot ELF architecture/linker validation.
    #[arg(long)]
    pub skip_elf_check: bool,
}

impl RunOptions {
    pub fn effective_mount_mode(&self) -> MountMode {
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
}

#[derive(Parser, Debug)]
#[command(
    name = "cargo-unkernel",
    version,
    about = "Cargo runner for executing aarch64 Linux binaries inside a real Linux 7.x kernel via unkernel-rs",
    long_about = "Cargo runner for executing aarch64-unknown-linux-musl binaries and tests inside a real Linux 7.x kernel via unkernel-rs — no Docker, no VM, no KVM.\n\n\
Usage in .cargo/config.toml:\n  [target.aarch64-unknown-linux-musl]\n  runner = \"cargo-unkernel\"\n\n\
Direct invocation:\n  cargo-unkernel [OPTIONS] <BINARY> [ARGS...]\n  cargo unkernel <SUBCOMMAND> [OPTIONS]"
)]
pub struct TopCli {
    #[command(subcommand)]
    pub command: TopCommand,
}

#[derive(Subcommand, Debug)]
pub enum TopCommand {
    /// Execute a Linux aarch64 binary inside unkernel (same as direct Cargo runner mode).
    Run {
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
}

#[derive(Subcommand, Debug)]
pub enum CacheAction {
    /// Show cached artifacts and warm .ukram snapshots.
    Status {
        /// Override the cache directory.
        #[arg(long, env = "CARGO_UNKERNEL_CACHE_DIR")]
        cache_dir: Option<PathBuf>,
    },
    /// Remove cached cargo-unkernel .ukram warm boot snapshots.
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
#[command(name = "cargo-unkernel exec")]
struct ExecOnlyCli {
    #[command(flatten)]
    opts: RunOptions,
}

/// Parsed command ready for dispatch.
#[derive(Debug)]
pub enum ParsedCommand {
    Run {
        opts: Box<RunOptions>,
        binary: PathBuf,
        args: Vec<String>,
    },
    Warm(Box<VmArgs>),
    Cache(CacheAction),
    Exec {
        opts: Box<RunOptions>,
        program: String,
        args: Vec<String>,
    },
}

const KNOWN_SUBCOMMANDS: &[&str] = &["run", "warm", "fetch", "cache", "exec", "help"];

fn flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--mem"
            | "--cpus"
            | "--distro"
            | "--distro-file"
            | "--bundle"
            | "--cache-dir"
            | "--unkernel-version"
            | "--mount-mode"
            | "-m"
            | "--mount"
            | "--allow-host"
            | "--timeout-ms"
            | "-e"
            | "--env"
            | "--env-pass"
            | "--cwd"
            | "-u"
            | "--user"
    )
}

fn looks_like_subcommand(token: &str) -> bool {
    if !KNOWN_SUBCOMMANDS.contains(&token) {
        return false;
    }
    if token.contains('/') || token.contains('\\') {
        return false;
    }
    !Path::new(token).is_file()
}

/// Find the index of the first positional argument (or the first token after `--`)
/// within `slice`, skipping known runner options and their values.
enum FirstPositional {
    None,
    At { index: usize, after_dash_dash: bool },
}

fn find_first_positional(slice: &[String]) -> FirstPositional {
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
            if tok.contains('=') {
                i += 1;
            } else if flag_takes_value(tok) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        return FirstPositional::At {
            index: i,
            after_dash_dash: false,
        };
    }
    FirstPositional::None
}

/// Parse CLI arguments supporting both Cargo runner mode (`cargo-unkernel [OPTS] <BIN> [ARGS...]`)
/// and Cargo subcommand mode (`cargo unkernel <SUBCOMMAND|BIN> ...`).
///
/// Guarantees that any flags after `<BINARY>` (including `--help`, `-V`, `--nocapture`, `--`)
/// are forwarded verbatim to the guest binary and never intercepted by `cargo-unkernel`.
pub fn parse_from<I, T>(iter: I) -> Result<ParsedCommand, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<String>,
{
    let mut raw: Vec<String> = iter.into_iter().map(Into::into).collect();
    if raw.is_empty() {
        raw.push("cargo-unkernel".to_string());
    }
    let bin_name = raw[0].clone();

    // Support `cargo unkernel ...` where Cargo passes `"unkernel"` as argv[1].
    let mut rest: &[String] = &raw[1..];
    if rest.first().map(String::as_str) == Some("unkernel") && !Path::new("unkernel").is_file() {
        rest = &rest[1..];
    }

    // Check if the first positional token is an explicit subcommand.
    if let Some(first) = rest.first()
        && looks_like_subcommand(first)
    {
        match first.as_str() {
            "run" => {
                let after_run = &rest[1..];
                return parse_run_slice(&bin_name, after_run, true);
            }
            "exec" => {
                let after_exec = &rest[1..];
                return parse_exec_slice(&bin_name, after_exec);
            }
            _ => {
                let mut full = Vec::with_capacity(rest.len() + 1);
                full.push(bin_name);
                full.extend_from_slice(rest);
                let top = TopCli::try_parse_from(full)?;
                return Ok(match top.command {
                    TopCommand::Warm { vm } => ParsedCommand::Warm(Box::new(vm)),
                    TopCommand::Cache { action } => ParsedCommand::Cache(action),
                    TopCommand::Run { opts, binary, args } => ParsedCommand::Run {
                        opts: Box::new(opts),
                        binary,
                        args,
                    },
                    TopCommand::Exec { opts, cmd } => {
                        let mut it = cmd.into_iter();
                        let program = it.next().unwrap_or_default();
                        ParsedCommand::Exec {
                            opts: Box::new(opts),
                            program,
                            args: it.collect(),
                        }
                    }
                });
            }
        }
    }

    // Direct Cargo runner mode: `cargo-unkernel [OPTS] [--] <BINARY> [ARGS...]`.
    match find_first_positional(rest) {
        FirstPositional::None => {
            // No positional binary (e.g., `--help`, `--version`, or missing args):
            // delegate to TopCli for standard help/version/usage error output.
            let mut full = Vec::with_capacity(rest.len() + 1);
            full.push(bin_name);
            full.extend_from_slice(rest);
            let top = TopCli::try_parse_from(full)?;
            Ok(match top.command {
                TopCommand::Warm { vm } => ParsedCommand::Warm(Box::new(vm)),
                TopCommand::Cache { action } => ParsedCommand::Cache(action),
                TopCommand::Run { opts, binary, args } => ParsedCommand::Run {
                    opts: Box::new(opts),
                    binary,
                    args,
                },
                TopCommand::Exec { opts, cmd } => {
                    let mut it = cmd.into_iter();
                    let program = it.next().unwrap_or_default();
                    ParsedCommand::Exec {
                        opts: Box::new(opts),
                        program,
                        args: it.collect(),
                    }
                }
            })
        }
        FirstPositional::At { .. } => parse_run_slice(&bin_name, rest, false),
    }
}

fn parse_run_slice(
    bin_name: &str,
    slice: &[String],
    explicit_subcommand: bool,
) -> Result<ParsedCommand, clap::Error> {
    match find_first_positional(slice) {
        FirstPositional::None => {
            // Let TopCli produce the standard help or missing-arg error for `run`.
            let mut full = Vec::with_capacity(slice.len() + 2);
            full.push(bin_name.to_string());
            if explicit_subcommand {
                full.push("run".to_string());
            } else {
                full.push("run".to_string());
            }
            full.extend_from_slice(slice);
            let top = TopCli::try_parse_from(full)?;
            match top.command {
                TopCommand::Run { opts, binary, args } => Ok(ParsedCommand::Run {
                    opts: Box::new(opts),
                    binary,
                    args,
                }),
                _ => unreachable!(),
            }
        }
        FirstPositional::At {
            index,
            after_dash_dash,
        } => {
            let opt_end = if after_dash_dash { index - 1 } else { index };
            let mut opt_argv = Vec::with_capacity(opt_end + 1);
            opt_argv.push(bin_name.to_string());
            opt_argv.extend_from_slice(&slice[..opt_end]);
            let parsed = RunOnlyCli::try_parse_from(opt_argv)?;
            let binary = PathBuf::from(&slice[index]);
            let args = slice[index + 1..].to_vec();
            Ok(ParsedCommand::Run {
                opts: Box::new(parsed.opts),
                binary,
                args,
            })
        }
    }
}

fn parse_exec_slice(bin_name: &str, slice: &[String]) -> Result<ParsedCommand, clap::Error> {
    match find_first_positional(slice) {
        FirstPositional::None => {
            let mut full = Vec::with_capacity(slice.len() + 2);
            full.push(bin_name.to_string());
            full.push("exec".to_string());
            full.extend_from_slice(slice);
            let top = TopCli::try_parse_from(full)?;
            match top.command {
                TopCommand::Exec { opts, cmd } => {
                    let mut it = cmd.into_iter();
                    let program = it.next().unwrap_or_default();
                    Ok(ParsedCommand::Exec {
                        opts: Box::new(opts),
                        program,
                        args: it.collect(),
                    })
                }
                _ => unreachable!(),
            }
        }
        FirstPositional::At {
            index,
            after_dash_dash,
        } => {
            let opt_end = if after_dash_dash { index - 1 } else { index };
            let mut opt_argv = Vec::with_capacity(opt_end + 1);
            opt_argv.push(bin_name.to_string());
            opt_argv.extend_from_slice(&slice[..opt_end]);
            let parsed = ExecOnlyCli::try_parse_from(opt_argv)?;
            let program = slice[index].clone();
            let args = slice[index + 1..].to_vec();
            Ok(ParsedCommand::Exec {
                opts: Box::new(parsed.opts),
                program,
                args,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_cargo_runner_forwards_help_and_test_flags_verbatim() {
        let cmd = parse_from([
            "cargo-unkernel",
            "target/aarch64-unknown-linux-musl/debug/deps/my_crate-abc123",
            "--nocapture",
            "--help",
            "--test-threads=1",
            "--exact",
            "tests::my_test",
        ])
        .expect("parse direct runner args");

        match cmd {
            ParsedCommand::Run { opts, binary, args } => {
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
                assert_eq!(opts.vm.mem, 256);
                assert_eq!(opts.effective_mount_mode(), MountMode::Rw);
                assert!(!opts.vm.net);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn direct_cargo_runner_parses_runner_flags_before_binary() {
        let cmd = parse_from([
            "cargo-unkernel",
            "--mem",
            "512",
            "--cpus",
            "2",
            "--cow",
            "-e",
            "FOO=bar",
            "--",
            "/tmp/app",
            "-v",
            "--version",
        ])
        .expect("parse runner flags + binary");

        match cmd {
            ParsedCommand::Run { opts, binary, args } => {
                assert_eq!(opts.vm.mem, 512);
                assert_eq!(opts.vm.cpus, 2);
                assert_eq!(opts.effective_mount_mode(), MountMode::Cow);
                assert_eq!(opts.env, vec!["FOO=bar"]);
                assert_eq!(binary, PathBuf::from("/tmp/app"));
                assert_eq!(args, vec!["-v", "--version"]);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn cargo_subcommand_prefix_is_stripped() {
        let cmd = parse_from(["cargo-unkernel", "unkernel", "warm", "--mem", "128"])
            .expect("parse cargo unkernel warm");
        match cmd {
            ParsedCommand::Warm(vm) => {
                assert_eq!(vm.mem, 128);
            }
            other => panic!("expected Warm, got {other:?}"),
        }

        let cmd2 = parse_from(["cargo-unkernel", "unkernel", "cache", "status"])
            .expect("parse cargo unkernel cache status");
        assert!(matches!(
            cmd2,
            ParsedCommand::Cache(CacheAction::Status { .. })
        ));
    }

    #[test]
    fn explicit_run_subcommand_forwards_binary_flags() {
        let cmd = parse_from([
            "cargo-unkernel",
            "run",
            "--cow",
            "./target/demo",
            "--help",
            "--flag",
        ])
        .expect("parse explicit run");
        match cmd {
            ParsedCommand::Run { opts, binary, args } => {
                assert_eq!(opts.effective_mount_mode(), MountMode::Cow);
                assert_eq!(binary, PathBuf::from("./target/demo"));
                assert_eq!(args, vec!["--help", "--flag"]);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn exec_subcommand_forwards_command_flags() {
        let cmd = parse_from([
            "cargo-unkernel",
            "exec",
            "--mem",
            "192",
            "--",
            "uname",
            "-a",
            "--help",
        ])
        .expect("parse exec");
        match cmd {
            ParsedCommand::Exec {
                opts,
                program,
                args,
            } => {
                assert_eq!(opts.vm.mem, 192);
                assert_eq!(program, "uname");
                assert_eq!(args, vec!["-a", "--help"]);
            }
            other => panic!("expected Exec, got {other:?}"),
        }
    }

    #[test]
    fn top_level_help_returns_display_help_error() {
        let err = parse_from(["cargo-unkernel", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
