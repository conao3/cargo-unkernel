//! Zero-config `cargo unkernel test | run | build | bench | nextest | init | doctor` wrapper.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result, anyhow, bail};
use unkernel_rs::{VmConfig, default_cache_dir};

use crate::cli::{CARGO_UNKERNEL_OPTS_ENV, CargoWrapKind, LinkerChoice, WrapperOptions};
use crate::paths::canonicalize_best_effort;
use crate::runner::parse_extra_mounts;
use crate::session::{
    SESSION_ADDR_ENV, SESSION_TOKEN_ENV, SESSION_VERSION_ENV, SessionServerHandle,
    build_session_mounts,
};
use crate::snapshot::{SnapshotOptions, can_use_snapshot, list_snapshots, snapshot_cache_dir};

pub const DEFAULT_MUSL_TARGET: &str = "aarch64-unknown-linux-musl";
pub const DEFAULT_GNU_TARGET: &str = "aarch64-unknown-linux-gnu";
/// Pin glibc version when using Zig for Debian 13 (`debian.erofs`) compatibility.
const ZIG_GNU_GLIBC_VERSION: &str = "2.36";

/// Ground-truth env vars exported by the wrapper for the invoked `cargo-unkernel` runner.
pub const WORKSPACE_ROOT_ENV: &str = "CARGO_UNKERNEL_WORKSPACE_ROOT";
pub const TARGET_DIR_ENV: &str = "CARGO_UNKERNEL_TARGET_DIR";
/// Directory the wrapper was invoked from; relative host paths in runner options refer to it.
pub const INVOCATION_DIR_ENV: &str = "CARGO_UNKERNEL_INVOCATION_DIR";

#[derive(Debug, Clone)]
struct CargoMetadataInfo {
    workspace_root: PathBuf,
    target_directory: PathBuf,
    has_c_links_dep: bool,
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(program);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            let cand_exe = dir.join(format!("{program}.exe"));
            if cand_exe.is_file() {
                return Some(cand_exe);
            }
        }
    }
    None
}

fn rustc_sysroot() -> Result<PathBuf> {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .context("failed to run `rustc --print sysroot`")?;
    if !out.status.success() {
        bail!(
            "`rustc --print sysroot` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn rustc_host_triple() -> Result<String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .output()
        .context("failed to run `rustc -vV`")?;
    if !out.status.success() {
        bail!("`rustc -vV` failed");
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(host) = line.strip_prefix("host:") {
            return Ok(host.trim().to_string());
        }
    }
    bail!("could not parse host triple from `rustc -vV`")
}

fn target_stdlib_installed(sysroot: &Path, target: &str) -> bool {
    sysroot
        .join("lib")
        .join("rustlib")
        .join(target)
        .join("lib")
        .is_dir()
}

fn find_sysroot_rust_lld(sysroot: &Path, host_triple: &str) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "rust-lld.exe"
    } else {
        "rust-lld"
    };
    let direct = sysroot
        .join("lib")
        .join("rustlib")
        .join(host_triple)
        .join("bin")
        .join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let gcc_ld = sysroot
        .join("lib")
        .join("rustlib")
        .join(host_triple)
        .join("bin")
        .join("gcc-ld")
        .join(if cfg!(windows) {
            "ld.lld.exe"
        } else {
            "ld.lld"
        });
    if gcc_ld.is_file() {
        return Some(gcc_ld);
    }
    find_in_path("rust-lld")
}

fn extract_cargo_flag_value(cargo_args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut i = 0;
    while i < cargo_args.len() {
        let tok = cargo_args[i].as_str();
        if tok == "--" {
            break;
        }
        if let Some(val) = tok.strip_prefix(&prefix) {
            return Some(val.to_string());
        }
        if tok == flag
            && let Some(val) = cargo_args.get(i + 1)
        {
            return Some(val.clone());
        }
        i += 1;
    }
    None
}

fn has_cargo_option(args: &[String], flag: &str) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == flag)
}

fn read_cargo_metadata(
    cargo_args: &[String],
    offline: bool,
    cwd: &Path,
) -> Option<CargoMetadataInfo> {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--format-version", "1"]);
    if let Some(manifest) = extract_cargo_flag_value(cargo_args, "--manifest-path") {
        cmd.args(["--manifest-path", &manifest]);
    }
    if offline || has_cargo_option(cargo_args, "--offline") {
        cmd.arg("--offline");
    }
    if has_cargo_option(cargo_args, "--frozen") {
        cmd.arg("--frozen");
    } else if has_cargo_option(cargo_args, "--locked") {
        cmd.arg("--locked");
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let workspace_root = PathBuf::from(val.get("workspace_root")?.as_str()?);
    let target_directory = extract_cargo_flag_value(cargo_args, "--target-dir")
        .map(|dir| cwd.join(dir))
        .unwrap_or_else(|| {
            PathBuf::from(
                val.get("target_directory")
                    .and_then(|v| v.as_str())
                    .unwrap_or("target"),
            )
        });
    let has_c_links_dep = val
        .get("packages")
        .and_then(|p| p.as_array())
        .map(|pkgs| {
            pkgs.iter().any(|pkg| {
                pkg.get("links").and_then(|l| l.as_str()).is_some()
                    || pkg
                        .get("dependencies")
                        .and_then(|d| d.as_array())
                        .is_some_and(|deps| {
                            deps.iter().any(|dep| {
                                dep.get("kind").and_then(|k| k.as_str()) == Some("build")
                                    && dep.get("name").and_then(|n| n.as_str()) == Some("cc")
                            })
                        })
            })
        })
        .unwrap_or(false);
    Some(CargoMetadataInfo {
        workspace_root,
        target_directory,
        has_c_links_dep,
    })
}

/// Whether a TOML line opens the `[target.<triple>]` table, with a bare or quoted triple.
fn is_target_table_header(line: &str, target: &str) -> bool {
    line.split('#')
        .next()
        .and_then(|header| header.trim().strip_prefix('['))
        .and_then(|header| header.strip_suffix(']'))
        .and_then(|header| header.trim().split_once('.'))
        .is_some_and(|(table, key)| {
            let key = key.trim();
            let unquoted = ['"', '\'']
                .into_iter()
                .find_map(|q| key.strip_prefix(q)?.strip_suffix(q))
                .unwrap_or(key);
            table.trim() == "target" && unquoted == target
        })
}

fn config_defines_linker(contents: &str, target: &str) -> bool {
    let mut in_section = false;
    for raw in contents.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_section = is_target_table_header(line, target);
        } else if in_section
            && line
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "linker")
        {
            return true;
        }
    }
    false
}

fn user_configured_linker(target: &str, start_dir: &Path, cargo_home: Option<&Path>) -> bool {
    let env_key = cargo_target_env_key(target, "LINKER");
    if std::env::var_os(&env_key).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if let Ok(flags) = std::env::var("RUSTFLAGS")
        && flags.contains("linker=")
    {
        return true;
    }
    start_dir
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(cargo_home.map(Path::to_path_buf))
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")])
        .filter_map(|path| fs::read_to_string(path).ok())
        .any(|contents| config_defines_linker(&contents, target))
}

/// Cargo home directory: `$CARGO_HOME`, or `.cargo` in the user's home directory.
fn cargo_home_dir(cwd: &Path) -> Option<PathBuf> {
    let non_empty = |key| std::env::var_os(key).filter(|value| !value.is_empty());
    if let Some(dir) = non_empty("CARGO_HOME") {
        return Some(cwd.join(dir));
    }
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    non_empty(home).map(|dir| PathBuf::from(dir).join(".cargo"))
}

fn ensure_zig_cc_shim(cache_dir: &Path, zig_target: &str) -> Result<PathBuf> {
    let shim_dir = cache_dir.join("cargo-unkernel").join("shims");
    fs::create_dir_all(&shim_dir)
        .with_context(|| format!("create shim dir {}", shim_dir.display()))?;
    let safe_name = zig_target.replace('.', "_");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = shim_dir.join(format!("{safe_name}-zigcc.sh"));
        let content =
            format!("#!/bin/sh\nexec cargo-zigbuild zig cc -- -target {zig_target} \"$@\"\n");
        if fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
            let tmp = shim_dir.join(format!("{safe_name}-zigcc.sh.tmp.{}", std::process::id()));
            fs::write(&tmp, content)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            fs::rename(&tmp, &path)?;
        }
        Ok(path)
    }
    #[cfg(windows)]
    {
        let path = shim_dir.join(format!("{safe_name}-zigcc.cmd"));
        let content = format!("@echo off\r\ncargo-zigbuild zig cc -- -target {zig_target} %*\r\n");
        if fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
            fs::write(&path, content)?;
        }
        Ok(path)
    }
}

#[derive(Debug)]
struct ResolvedLinker {
    linker_path: Option<PathBuf>,
    cc_path: Option<PathBuf>,
    use_cargo_zigbuild_subcmd: bool,
    zig_target_suffix: Option<String>,
    description: String,
}

#[allow(clippy::too_many_arguments)]
fn resolve_linker(
    choice: LinkerChoice,
    target: &str,
    wrap_kind: CargoWrapKind,
    sysroot: &Path,
    host_triple: &str,
    has_c_links_dep: bool,
    cache_dir: &Path,
    cwd: &Path,
) -> Result<ResolvedLinker> {
    let is_gnu = target.contains("gnu");
    let is_musl = target.contains("musl");

    if choice == LinkerChoice::None {
        return Ok(ResolvedLinker {
            linker_path: None,
            cc_path: None,
            use_cargo_zigbuild_subcmd: false,
            zig_target_suffix: None,
            description: "none (user/default)".into(),
        });
    }

    if choice == LinkerChoice::Auto
        && user_configured_linker(target, cwd, cargo_home_dir(cwd).as_deref())
    {
        return Ok(ResolvedLinker {
            linker_path: None,
            cc_path: None,
            use_cargo_zigbuild_subcmd: false,
            zig_target_suffix: None,
            description: "existing user cargo/env linker config".into(),
        });
    }

    let has_zigbuild = find_in_path("cargo-zigbuild").is_some() && find_in_path("zig").is_some();
    let cross_gcc_name = if is_gnu {
        "aarch64-linux-gnu-gcc"
    } else {
        "aarch64-linux-musl-gcc"
    };
    let cross_gcc = find_in_path(cross_gcc_name);
    let rust_lld = find_sysroot_rust_lld(sysroot, host_triple);

    let make_zig = || -> Result<ResolvedLinker> {
        if !has_zigbuild {
            bail!(
                "requested --linker zig, but `cargo-zigbuild` and/or `zig` were not found on PATH.\n\
                 Install both (e.g. `cargo install cargo-zigbuild` and install `zig`)."
            );
        }
        let zig_target = if is_gnu {
            format!("aarch64-linux-gnu.{ZIG_GNU_GLIBC_VERSION}")
        } else {
            "aarch64-linux-musl".to_string()
        };
        if wrap_kind == CargoWrapKind::Build {
            let suffix = if is_gnu {
                Some(format!("{target}.{ZIG_GNU_GLIBC_VERSION}"))
            } else {
                None
            };
            return Ok(ResolvedLinker {
                linker_path: None,
                cc_path: None,
                use_cargo_zigbuild_subcmd: true,
                zig_target_suffix: suffix,
                description: format!("cargo-zigbuild ({zig_target})"),
            });
        }
        let shim = ensure_zig_cc_shim(cache_dir, &zig_target)?;
        Ok(ResolvedLinker {
            linker_path: Some(shim.clone()),
            cc_path: Some(shim),
            use_cargo_zigbuild_subcmd: false,
            zig_target_suffix: None,
            description: format!("cargo-zigbuild zig cc shim ({zig_target})"),
        })
    };

    match choice {
        LinkerChoice::Zig => make_zig(),
        LinkerChoice::Gcc => {
            let gcc = cross_gcc.ok_or_else(|| {
                anyhow!("requested --linker gcc, but `{cross_gcc_name}` was not found on PATH")
            })?;
            Ok(ResolvedLinker {
                linker_path: Some(gcc.clone()),
                cc_path: Some(gcc),
                use_cargo_zigbuild_subcmd: false,
                zig_target_suffix: None,
                description: format!("cross-gcc ({cross_gcc_name})"),
            })
        }
        LinkerChoice::Lld => {
            if is_gnu {
                bail!(
                    "rust-lld cannot link `{target}` without a glibc sysroot; \
                     use `--linker zig`, `--linker gcc`, or default `aarch64-unknown-linux-musl`"
                );
            }
            let lld = rust_lld.ok_or_else(|| {
                anyhow!("requested --linker lld, but `rust-lld` was not found in rustc sysroot")
            })?;
            Ok(ResolvedLinker {
                linker_path: Some(lld),
                cc_path: None,
                use_cargo_zigbuild_subcmd: false,
                zig_target_suffix: None,
                description: "rustc sysroot rust-lld".into(),
            })
        }
        LinkerChoice::Auto => {
            if is_gnu {
                if host_triple == target {
                    return Ok(ResolvedLinker {
                        linker_path: None,
                        cc_path: None,
                        use_cargo_zigbuild_subcmd: false,
                        zig_target_suffix: None,
                        description: "native host cc".into(),
                    });
                }
                if let Some(gcc) = cross_gcc {
                    return Ok(ResolvedLinker {
                        linker_path: Some(gcc.clone()),
                        cc_path: Some(gcc),
                        use_cargo_zigbuild_subcmd: false,
                        zig_target_suffix: None,
                        description: format!("cross-gcc ({cross_gcc_name})"),
                    });
                }
                if has_zigbuild {
                    return make_zig();
                }
                bail!(
                    "no linker found for `{target}` (`rust-lld` cannot link glibc targets without a glibc sysroot).\n\
                     Install `cargo-zigbuild` + `zig`, install `{cross_gcc_name}`, or use the default musl target (`aarch64-unknown-linux-musl`)."
                );
            }

            // musl target: prefer zigbuild if crate has C `links`/`cc` deps and zigbuild is installed.
            if has_c_links_dep && has_zigbuild {
                return make_zig();
            }
            if has_c_links_dep && let Some(gcc) = cross_gcc {
                return Ok(ResolvedLinker {
                    linker_path: Some(gcc.clone()),
                    cc_path: Some(gcc),
                    use_cargo_zigbuild_subcmd: false,
                    zig_target_suffix: None,
                    description: format!("cross-gcc ({cross_gcc_name})"),
                });
            }
            if is_musl && let Some(lld) = rust_lld {
                return Ok(ResolvedLinker {
                    linker_path: Some(lld),
                    cc_path: None,
                    use_cargo_zigbuild_subcmd: false,
                    zig_target_suffix: None,
                    description: "rustc sysroot rust-lld".into(),
                });
            }
            if let Some(gcc) = cross_gcc {
                return Ok(ResolvedLinker {
                    linker_path: Some(gcc.clone()),
                    cc_path: Some(gcc),
                    use_cargo_zigbuild_subcmd: false,
                    zig_target_suffix: None,
                    description: format!("cross-gcc ({cross_gcc_name})"),
                });
            }
            if has_zigbuild {
                return make_zig();
            }
            bail!(
                "no suitable linker found for `{target}`.\n\
                 Options: ensure `rust-lld` is in your rustc toolchain, install `cargo-zigbuild` + `zig`, or install `{cross_gcc_name}`."
            );
        }
        LinkerChoice::None => unreachable!(),
    }
}

fn cargo_target_env_key(target: &str, suffix: &str) -> String {
    format!(
        "CARGO_TARGET_{}_{suffix}",
        target.to_ascii_uppercase().replace(['-', '.'], "_")
    )
}

#[derive(Debug, PartialEq, Eq)]
enum RunnerInjection {
    /// Set `CARGO_TARGET_<TRIPLE>_RUNNER=<value>` (optionally prepending a directory to `PATH`).
    /// Works seamlessly whether `.cargo/config.toml` defines `runner` as a string, an array, or not at all.
    Env {
        key: String,
        value: String,
        prepend_path: Option<PathBuf>,
    },
    /// Fallback for executables whose filename itself contains whitespace.
    ConfigArg(String),
}

fn plan_runner_injection(target: &str, current_exe: &Path) -> RunnerInjection {
    let key = cargo_target_env_key(target, "RUNNER");
    let exe_str = current_exe.to_string_lossy();
    if !exe_str.chars().any(char::is_whitespace) {
        return RunnerInjection::Env {
            key,
            value: exe_str.into_owned(),
            prepend_path: None,
        };
    }
    if let (Some(parent), Some(file_name)) = (current_exe.parent(), current_exe.file_name()) {
        let name = file_name.to_string_lossy();
        if !name.is_empty() && !name.chars().any(char::is_whitespace) {
            return RunnerInjection::Env {
                key,
                value: name.into_owned(),
                prepend_path: Some(parent.to_path_buf()),
            };
        }
    }
    let quoted_target = toml_escape_string(target);
    RunnerInjection::ConfigArg(format!(
        "target.{quoted_target}.runner=[{}]",
        toml_escape_string(&exe_str)
    ))
}

fn prepend_dir_to_path_env(dir: &Path) -> Option<std::ffi::OsString> {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).ok()
}

fn toml_escape_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn cargo_command(kind: CargoWrapKind, cargo_args: &[String]) -> (Command, &[String], bool) {
    let mut cmd = Command::new("cargo");
    cmd.arg(kind.as_str());
    if kind == CargoWrapKind::Nextest {
        const NEXTEST_SUBCOMMANDS: &[&str] =
            &["run", "list", "archive", "show-config", "self", "debug"];
        if let Some(first) = cargo_args.first()
            && NEXTEST_SUBCOMMANDS.contains(&first.as_str())
        {
            cmd.arg(first);
            return (
                cmd,
                &cargo_args[1..],
                matches!(first.as_str(), "run" | "list" | "archive"),
            );
        }
        cmd.arg("run");
    }
    (cmd, cargo_args, true)
}

fn wrapper_exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

/// Whether this invocation never executes a guest binary and so needs no session VM.
fn is_build_only(kind: CargoWrapKind, cargo_args: &[String]) -> bool {
    match kind {
        CargoWrapKind::Build => true,
        CargoWrapKind::Run => false,
        CargoWrapKind::Test | CargoWrapKind::Bench => has_cargo_option(cargo_args, "--no-run"),
        CargoWrapKind::Nextest => {
            has_cargo_option(cargo_args, "--no-run")
                || cargo_args.first().is_some_and(|sub| {
                    matches!(sub.as_str(), "archive" | "show-config" | "self" | "debug")
                })
        }
    }
}

/// Execute `cargo unkernel test | run | build | bench | nextest`.
pub fn run_cargo_wrapper(
    kind: CargoWrapKind,
    opts: &WrapperOptions,
    forwarded_runner_args: &[String],
    cargo_args: &[String],
) -> Result<i32> {
    let (mut cmd, remaining_cargo_args, inject_build_flags) = cargo_command(kind, cargo_args);
    // Forward Cargo help without checking cross-compilation tools or warming a guest.
    if has_cargo_option(remaining_cargo_args, "--help")
        || has_cargo_option(remaining_cargo_args, "-h")
    {
        return Ok(wrapper_exit_code(
            cmd.args(remaining_cargo_args)
                .status()
                .context("failed to launch Cargo for help")?,
        ));
    }

    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let mut opts = opts.clone();
    opts.run.vm.resolve_host_paths(&cwd);
    let opts = &opts;
    let explicit_target = extract_cargo_flag_value(cargo_args, "--target");
    let target = explicit_target
        .clone()
        .or_else(|| opts.target.clone())
        .or_else(|| {
            if opts.glibc {
                Some(DEFAULT_GNU_TARGET.to_string())
            } else {
                std::env::var("CARGO_BUILD_TARGET")
                    .ok()
                    .filter(|s| !s.is_empty())
            }
        })
        .unwrap_or_else(|| DEFAULT_MUSL_TARGET.to_string());

    let sysroot = rustc_sysroot()?;
    let host_triple = rustc_host_triple()?;
    if !target_stdlib_installed(&sysroot, &target) {
        bail!(
            "Rust standard library for target `{target}` is not installed in {}.\n\
             Install it with: rustup target add {target}",
            sysroot.display()
        );
    }

    let meta = read_cargo_metadata(cargo_args, opts.run.vm.offline, &cwd);
    let cache_dir = opts
        .run
        .vm
        .cache_dir
        .clone()
        .unwrap_or_else(default_cache_dir);

    let linker = resolve_linker(
        opts.linker,
        &target,
        kind,
        &sysroot,
        &host_triple,
        meta.as_ref().is_some_and(|m| m.has_c_links_dep),
        &cache_dir,
        &cwd,
    )?;

    if opts.run.vm.verbose {
        eprintln!(
            "[cargo-unkernel] wrapper={} target={} linker={}",
            kind.as_str(),
            target,
            linker.description
        );
    }

    // Start ephemeral in-process session server for multi-binary test/bench/nextest runs
    // when compatible (no sandbox/net/cow-diff overrides that require per-invocation VM setup).
    let session_eligible = matches!(
        kind,
        CargoWrapKind::Test | CargoWrapKind::Bench | CargoWrapKind::Nextest
    ) && !is_build_only(kind, cargo_args)
        && !opts.no_session
        && !opts.run.vm.sandbox
        && !opts.run.vm.require_sandbox
        && !opts.run.vm.console
        && !opts.run.show_diff
        && !opts.run.commit_cow;

    let session_handle = if session_eligible && let Some(ref m) = meta {
        let session_distro = if opts.run.vm.distro_file.is_some() || opts.run.vm.distro == "none" {
            None
        } else if opts.run.vm.distro == "auto" {
            if target.contains("gnu") {
                Some("debian".to_string())
            } else {
                Some("alpine".to_string())
            }
        } else {
            Some(opts.run.vm.distro.clone())
        };
        let extra_mounts = parse_extra_mounts(&opts.run.mounts, &cwd)?;
        let mirror = cfg!(unix) && !opts.run.no_mirror_paths;
        let ws_canon = canonicalize_best_effort(&m.workspace_root);
        let ws_logical = (m.workspace_root != ws_canon).then_some(m.workspace_root.as_path());
        let tgt_canon = canonicalize_best_effort(&m.target_directory);
        let mount_mode = opts.run.effective_mount_mode();
        let session_mounts = build_session_mounts(
            &ws_canon,
            ws_logical,
            &tgt_canon,
            &target,
            mount_mode,
            &extra_mounts,
            mirror,
        );
        let mem = opts.run.vm.effective_mem(session_distro.as_deref());
        let vm_cfg = VmConfig {
            memory_mib: mem,
            cpus: opts.run.vm.cpus,
            distro: session_distro,
            distro_file: opts.run.vm.distro_file.clone(),
            bundle_file: opts.run.vm.bundle.clone(),
            cache_dir: opts.run.vm.cache_dir.clone(),
            unkernel_version: opts.run.vm.unkernel_version.clone(),
            offline: opts.run.vm.offline,
            rebuild_cache: opts.run.vm.rebuild_cache,
            no_disk_cache: opts.run.vm.no_disk_cache,
            jit: !opts.run.vm.no_jit,
            mounts: session_mounts,
            net: unkernel_rs::NetConfig {
                enabled: opts.run.vm.net || !opts.run.vm.allow_hosts.is_empty(),
                allow_lan: opts.run.vm.allow_lan,
                allow_hosts: opts.run.vm.allow_hosts.clone(),
                ..Default::default()
            },
            ..VmConfig::default()
        };
        if can_use_snapshot(&vm_cfg, !opts.run.vm.no_snapshot).is_ok() {
            let snap_opts = SnapshotOptions {
                enabled: true,
                rebuild: opts.run.vm.rebuild_snapshot,
                verbose: opts.run.vm.verbose,
            };
            match SessionServerHandle::start(vm_cfg, mount_mode, opts.isolation, snap_opts) {
                Ok(h) => {
                    if opts.run.vm.verbose {
                        eprintln!(
                            "[cargo-unkernel] session server ready ({:?}) at {}",
                            opts.isolation, h.addr
                        );
                    }
                    Some(h)
                }
                Err(err) => {
                    if opts.run.vm.verbose {
                        eprintln!(
                            "[cargo-unkernel] session server startup failed ({err:#}); falling back to standalone"
                        );
                    }
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let current_exe =
        std::env::current_exe().context("failed to determine cargo-unkernel executable path")?;

    if linker.use_cargo_zigbuild_subcmd {
        cmd = Command::new("cargo-zigbuild");
        cmd.arg("zigbuild");
    }

    if inject_build_flags && explicit_target.is_none() {
        cmd.arg("--target");
        cmd.arg(linker.zig_target_suffix.as_deref().unwrap_or(&target));
    }

    if inject_build_flags && opts.run.vm.offline && !has_cargo_option(cargo_args, "--offline") {
        cmd.arg("--offline");
    }

    // Quote the target key so targets containing dots (e.g. `aarch64-unknown-linux-gnu.2.36`) parse cleanly.
    let quoted_target = toml_escape_string(&target);

    // Inject runner via `CARGO_TARGET_<TRIPLE>_RUNNER` rather than `--config target.*.runner=[...]`
    // because Cargo fails to merge an array `--config` over a string `runner = "..."` in `.cargo/config.toml`.
    if inject_build_flags && kind != CargoWrapKind::Build {
        match plan_runner_injection(&target, &current_exe) {
            RunnerInjection::Env {
                key,
                value,
                prepend_path,
            } => {
                cmd.env(key, value);
                if let Some(dir) = prepend_path
                    && let Some(joined) = prepend_dir_to_path_env(&dir)
                {
                    cmd.env("PATH", joined);
                }
            }
            RunnerInjection::ConfigArg(runner_cfg) => {
                cmd.args(["--config", &runner_cfg]);
            }
        }
    }

    if inject_build_flags && let Some(ref linker_path) = linker.linker_path {
        let linker_cfg = format!(
            "target.{quoted_target}.linker={}",
            toml_escape_string(&linker_path.to_string_lossy())
        );
        cmd.args(["--config", &linker_cfg]);
    }

    if let Some(ref cc_path) = linker.cc_path {
        let cc_env = format!("CC_{}", target.replace('-', "_"));
        cmd.env(cc_env, cc_path);
    }

    cmd.env(INVOCATION_DIR_ENV, &cwd);

    // Export ground-truth workspace root & target directory from `cargo metadata`.
    if let Some(ref m) = meta {
        cmd.env(WORKSPACE_ROOT_ENV, &m.workspace_root);
        cmd.env(TARGET_DIR_ENV, &m.target_directory);
    }

    // Forward all runner flags cleanly via `CARGO_UNKERNEL_OPTS` (explicitly clear inherited value when empty).
    if !forwarded_runner_args.is_empty() {
        let json = serde_json::to_string(forwarded_runner_args)?;
        cmd.env(CARGO_UNKERNEL_OPTS_ENV, json);
    } else {
        cmd.env_remove(CARGO_UNKERNEL_OPTS_ENV);
    }

    // Explicitly clear inherited `CARGO_UNKERNEL_SESSION_*` when no session is active so child
    // `--no-session` or `--cow` runs cannot accidentally route into a parent session VM.
    if let Some(ref sess) = session_handle {
        cmd.env(SESSION_ADDR_ENV, &sess.addr);
        cmd.env(SESSION_TOKEN_ENV, &sess.token);
        cmd.env(SESSION_VERSION_ENV, &sess.version);
    } else {
        cmd.env_remove(SESSION_ADDR_ENV);
        cmd.env_remove(SESSION_TOKEN_ENV);
        cmd.env_remove(SESSION_VERSION_ENV);
    }

    cmd.args(remaining_cargo_args);

    let status = cmd
        .status()
        .with_context(|| format!("failed to launch `{:?}`", cmd.get_program()))?;

    if let Some(sess) = session_handle {
        sess.shutdown();
    }

    Ok(wrapper_exit_code(status))
}

/// Print or write a `.cargo/config.toml` configuration snippet (`cargo unkernel init`).
pub fn run_init(write: bool, force: bool, glibc: bool) -> Result<i32> {
    let snippet = if glibc {
        format!(
            "[target.{DEFAULT_GNU_TARGET}]\n\
             runner = \"cargo-unkernel\"\n"
        )
    } else {
        format!(
            "[target.{DEFAULT_MUSL_TARGET}]\n\
             linker = \"rust-lld\"\n\
             runner = \"cargo-unkernel\"\n"
        )
    };

    if !write {
        println!("# Add to .cargo/config.toml:\n{snippet}");
        println!("# Or pass `--write` to write .cargo/config.toml automatically.");
        return Ok(0);
    }

    let cfg_dir = PathBuf::from(".cargo");
    let cfg_path = cfg_dir.join("config.toml");
    if cfg_path.exists() && !force {
        let existing = fs::read_to_string(&cfg_path)?;
        let target = if glibc {
            DEFAULT_GNU_TARGET
        } else {
            DEFAULT_MUSL_TARGET
        };
        if existing
            .lines()
            .any(|line| is_target_table_header(line, target))
        {
            bail!(
                "{} already defines [target.{target}]; edit it by hand, or pass --force to replace the entire file",
                cfg_path.display()
            );
        }
        let mut updated = existing;
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push('\n');
        updated.push_str(&snippet);
        fs::write(&cfg_path, updated)?;
        println!("Appended runner config to {}", cfg_path.display());
    } else {
        fs::create_dir_all(&cfg_dir)?;
        fs::write(&cfg_path, &snippet)?;
        println!("Wrote {}", cfg_path.display());
    }
    Ok(0)
}

/// Diagnose host toolchain, cross-linkers, cache health, and `.cwasm` key permissions (`cargo unkernel doctor`).
pub fn run_doctor(cache_dir: Option<&Path>) -> Result<i32> {
    println!("cargo-unkernel v{}", env!("CARGO_PKG_VERSION"));
    println!(
        "host: {} / {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );

    match (rustc_sysroot(), rustc_host_triple()) {
        (Ok(sysroot), Ok(host)) => {
            println!("rustc host:    {host}");
            println!("rustc sysroot: {}", sysroot.display());
            for target in [DEFAULT_MUSL_TARGET, DEFAULT_GNU_TARGET] {
                let installed = target_stdlib_installed(&sysroot, target);
                println!(
                    "target {target}: {}",
                    if installed {
                        "installed"
                    } else {
                        "missing (`rustup target add ...`)"
                    }
                );
            }
            let lld = find_sysroot_rust_lld(&sysroot, &host);
            println!(
                "rust-lld:      {}",
                lld.map(|p| p.display().to_string())
                    .unwrap_or_else(|| "not found".into())
            );
        }
        (Err(e), _) | (_, Err(e)) => {
            println!("rustc:         error ({e:#})");
        }
    }

    for tool in [
        "cargo-zigbuild",
        "zig",
        "aarch64-linux-musl-gcc",
        "aarch64-linux-gnu-gcc",
        "cargo-nextest",
    ] {
        println!(
            "{tool:<14} {}",
            find_in_path(tool)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found".into())
        );
    }

    // Check `$HOME` permissions that affect unkernel-rs's `.cwasm` HMAC key (`mode & 0o022 == 0`).
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(home) = std::env::var_os("HOME") {
            let home_path = PathBuf::from(home);
            if let Ok(meta) = fs::metadata(&home_path) {
                let mode = meta.mode() & 0o777;
                if (mode & 0o022) != 0 {
                    println!(
                        "WARNING: HOME ({}) has group/world write bits ({mode:03o}); \
                         unkernel-rs will skip on-disk .cwasm cache (~2-4s slower per boot). Fix with: chmod go-w ~",
                        home_path.display()
                    );
                } else {
                    println!("HOME perms:    {mode:03o} (ok for .cwasm signing key)");
                }
            }
        }
    }

    let root = cache_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_cache_dir);
    let snaps = list_snapshots(cache_dir)?;
    println!("cache root:    {}", root.display());
    println!(
        "snapshot dir:  {} ({} cached)",
        snapshot_cache_dir(cache_dir).display(),
        snaps.len()
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_options_do_not_consume_harness_flags() {
        let args = [
            "--manifest-path",
            "demo/Cargo.toml",
            "--",
            "--offline",
            "--no-run",
            "--target=host",
        ]
        .map(str::to_string);
        assert_eq!(
            extract_cargo_flag_value(&args, "--manifest-path").as_deref(),
            Some("demo/Cargo.toml")
        );
        assert!(extract_cargo_flag_value(&args, "--target").is_none());
        assert!(!has_cargo_option(&args, "--offline"));
        assert!(!is_build_only(CargoWrapKind::Test, &args));
        assert!(is_build_only(CargoWrapKind::Test, &["--no-run".into()]));
        assert!(is_build_only(CargoWrapKind::Bench, &["--no-run".into()]));
    }

    #[test]
    fn nextest_commands_without_test_execution_are_build_only() {
        let build_only = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            is_build_only(CargoWrapKind::Nextest, &args)
        };
        assert!(build_only(&["archive", "--archive-file", "a.tar.zst"]));
        assert!(build_only(&["show-config", "version"]));
        assert!(build_only(&["run", "--no-run"]));
        // Listing tests executes every test binary with `--list`.
        assert!(!build_only(&["list"]));
        assert!(!build_only(&["run"]));
        assert!(!build_only(&["--lib"]));
        assert!(!build_only(&["run", "--", "--no-run"]));
    }

    #[test]
    fn linker_config_detection_accepts_every_header_spelling() {
        for header in [
            "[target.aarch64-unknown-linux-musl]",
            "[target.\"aarch64-unknown-linux-musl\"] # comment",
            "[ target.'aarch64-unknown-linux-musl' ]",
        ] {
            let config = format!("[build]\njobs = 1\n{header}\nlinker = \"my-ld\"\n");
            assert!(
                config_defines_linker(&config, DEFAULT_MUSL_TARGET),
                "{header}"
            );
            assert!(
                !config_defines_linker(&config, DEFAULT_GNU_TARGET),
                "{header}"
            );
        }
        let commented = format!("# [target.{DEFAULT_MUSL_TARGET}]\n[build]\nlinker = \"my-ld\"\n");
        assert!(!config_defines_linker(&commented, DEFAULT_MUSL_TARGET));
        let runner_only = format!("[target.{DEFAULT_MUSL_TARGET}]\nrunner = \"r\"\n");
        assert!(!config_defines_linker(&runner_only, DEFAULT_MUSL_TARGET));
    }

    #[test]
    fn linker_in_cargo_home_config_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let cargo_home = dir.path().join("cargo-home");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&cargo_home).unwrap();
        // A triple of its own keeps linker settings on the test host out of the result.
        let target = "aarch64-example-linux-musl";
        fs::write(
            cargo_home.join("config.toml"),
            format!("[target.{target}]\nlinker = \"my-ld\"\n"),
        )
        .unwrap();
        assert!(user_configured_linker(target, &project, Some(&cargo_home)));
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_preserves_cargo_signal_exit_status() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(wrapper_exit_code(ExitStatus::from_raw(42 << 8)), 42);
        assert_eq!(wrapper_exit_code(ExitStatus::from_raw(15)), 143);
    }

    #[test]
    fn runner_injection_uses_env_for_standard_path() {
        let plan = plan_runner_injection(
            "aarch64-unknown-linux-musl",
            Path::new("/home/user/.cargo/bin/cargo-unkernel"),
        );
        assert_eq!(
            plan,
            RunnerInjection::Env {
                key: "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER".into(),
                value: "/home/user/.cargo/bin/cargo-unkernel".into(),
                prepend_path: None,
            }
        );
    }

    #[test]
    fn runner_injection_prepends_path_when_parent_has_spaces() {
        let plan = plan_runner_injection(
            "aarch64-unknown-linux-musl",
            Path::new("/Users/John Doe/.cargo/bin/cargo-unkernel"),
        );
        assert_eq!(
            plan,
            RunnerInjection::Env {
                key: "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUNNER".into(),
                value: "cargo-unkernel".into(),
                prepend_path: Some(PathBuf::from("/Users/John Doe/.cargo/bin")),
            }
        );
    }

    #[test]
    fn runner_injection_normalizes_dots_in_target_env_key() {
        assert_eq!(
            cargo_target_env_key("aarch64-unknown-linux-gnu.2.36", "RUNNER"),
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_2_36_RUNNER"
        );
    }
}
