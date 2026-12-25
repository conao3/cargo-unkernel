use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use unkernel_rs::cache::list_cached_distro_images;
use unkernel_rs::{
    ExecOptions, MountSpec, NetConfig, Vm, VmConfig, WorkspaceDiff, default_cache_dir,
};

use crate::cargo_wrap::{INVOCATION_DIR_ENV, TARGET_DIR_ENV, WORKSPACE_ROOT_ENV};
use crate::cli::{CacheAction, RunOptions, VmArgs};
use crate::elf::{check_distro_compatibility, inspect_binary, resolve_auto_distro};
use crate::env::{EnvPolicy, build_guest_env, collect_host_env_lossless};
use crate::paths::{MountPlan, PathHints, plan_exec_mounts, plan_mounts};
use crate::session::{SessionClientRequest, try_run_via_session};
use crate::snapshot::{
    BootOrigin, SnapshotOptions, boot_or_restore, clean_snapshots, list_snapshots,
    snapshot_cache_dir, warm_cache,
};

/// RAII guard ensuring the VM always exits via `pause(); shutdown()` on every return or error path,
/// avoiding slow `Drop for Vm` guest `poweroff` timeouts when no writable ext4 data disk is attached.
struct FastShutdownGuard {
    vm: Option<Vm>,
}

impl FastShutdownGuard {
    fn new(vm: Vm) -> Self {
        Self { vm: Some(vm) }
    }

    fn as_ref(&self) -> &Vm {
        self.vm.as_ref().expect("VM still active")
    }

    fn shutdown_now(mut self) {
        if let Some(vm) = self.vm.take() {
            vm.pause();
            vm.shutdown();
        }
    }
}

impl Drop for FastShutdownGuard {
    fn drop(&mut self) {
        if let Some(vm) = self.vm.take() {
            vm.pause();
            vm.shutdown();
        }
    }
}

fn build_vm_config(
    vm: &VmArgs,
    resolved_distro: Option<String>,
    mounts: Vec<MountSpec>,
) -> VmConfig {
    let effective_distro = if vm.distro_file.is_some() {
        None
    } else {
        resolved_distro
    };
    let memory_mib = vm.effective_mem(effective_distro.as_deref());
    let net_enabled = vm.net || !vm.allow_hosts.is_empty();
    let net = NetConfig {
        enabled: net_enabled,
        allow_lan: vm.allow_lan,
        allow_hosts: vm.allow_hosts.clone(),
        ..NetConfig::default()
    };
    VmConfig {
        memory_mib,
        cpus: vm.cpus,
        distro: effective_distro,
        distro_file: vm.distro_file.clone(),
        image: None,
        bundle_file: vm.bundle.clone(),
        cache_dir: vm.cache_dir.clone(),
        unkernel_version: vm.unkernel_version.clone(),
        offline: vm.offline,
        rebuild_cache: vm.rebuild_cache,
        no_disk_cache: vm.no_disk_cache,
        jit: !vm.no_jit,
        mounts,
        net,
        vm_timeout: vm.timeout_ms.map(Duration::from_millis),
        sandbox: vm.sandbox,
        require_sandbox: vm.require_sandbox,
        forward_console: vm.console,
        ..VmConfig::default()
    }
}

/// Parse `--mount` specs, resolving relative host directories against `base`.
pub(crate) fn parse_extra_mounts(specs: &[String], base: &Path) -> Result<Vec<MountSpec>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut parsed =
            MountSpec::parse(spec).map_err(|e| anyhow!("invalid --mount spec {spec:?}: {e:#}"))?;
        parsed.host_path = base.join(&parsed.host_path);
        out.push(parsed);
    }
    Ok(out)
}

fn sanitize_terminal_str(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn format_cow_diffs(diffs: &[WorkspaceDiff]) {
    for d in diffs {
        if d.is_empty() {
            continue;
        }
        eprintln!(
            "[cargo-unkernel] cow diff for {}:",
            sanitize_terminal_str(&d.guest_path)
        );
        for p in &d.created {
            eprintln!("  + {}", sanitize_terminal_str(p));
        }
        for p in &d.modified {
            eprintln!("  M {}", sanitize_terminal_str(p));
        }
        for p in &d.deleted {
            eprintln!("  - {}", sanitize_terminal_str(p));
        }
    }
}

fn warn_if_cwasm_missed(origin: &BootOrigin, no_disk_cache: bool) {
    if no_disk_cache {
        return;
    }
    let from_cwasm = match origin {
        BootOrigin::RestoredSnapshot {
            from_cwasm_cache, ..
        }
        | BootOrigin::ColdBootCreatedSnapshot {
            from_cwasm_cache, ..
        }
        | BootOrigin::ColdBootDirect {
            from_cwasm_cache, ..
        } => *from_cwasm_cache,
    };
    if !from_cwasm {
        eprintln!(
            "cargo-unkernel: note: on-disk .cwasm kernel cache was not reused (compiled from Wasm); \
             if this repeats on every run, run `cargo unkernel doctor` to check $HOME permissions"
        );
    }
}

fn log_verbose_summary(
    origin: &BootOrigin,
    mount_plan: &MountPlan,
    exec_ms: u64,
    total_ms: u64,
    exit_code: i32,
    peak_rss_mib: f64,
) {
    match origin {
        BootOrigin::RestoredSnapshot {
            path,
            load_ms,
            module_load_ms,
            from_cwasm_cache,
            restore_ms,
            residual_ms,
        } => {
            eprintln!(
                "[cargo-unkernel] snapshot=hit ({}) cwasm={} snap_load={}ms mod={}ms resume={}ms other={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                path.display(),
                if *from_cwasm_cache { "hit" } else { "miss" },
                load_ms,
                module_load_ms,
                restore_ms,
                residual_ms,
                exec_ms,
                total_ms,
                peak_rss_mib,
                exit_code
            );
        }
        BootOrigin::ColdBootCreatedSnapshot {
            path,
            boot_ms,
            from_cwasm_cache,
            snapshot_ms,
            mount_ms,
            snapshot_bytes,
            saved,
        } => {
            eprintln!(
                "[cargo-unkernel] snapshot={} ({}, {} KiB) cwasm={} boot={}ms snap={}ms mount={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                if *saved { "created" } else { "unsaved" },
                path.display(),
                snapshot_bytes / 1024,
                if *from_cwasm_cache { "hit" } else { "miss" },
                boot_ms,
                snapshot_ms,
                mount_ms,
                exec_ms,
                total_ms,
                peak_rss_mib,
                exit_code
            );
        }
        BootOrigin::ColdBootDirect {
            boot_ms,
            from_cwasm_cache,
            reason,
        } => {
            eprintln!(
                "[cargo-unkernel] snapshot=skipped ({reason}) cwasm={} boot={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                if *from_cwasm_cache { "hit" } else { "miss" },
                boot_ms,
                exec_ms,
                total_ms,
                peak_rss_mib,
                exit_code
            );
        }
    }
    for note in &mount_plan.notes {
        eprintln!("[cargo-unkernel] note: {note}");
    }
    for m in &mount_plan.mounts {
        let mode = if m.copy_on_write {
            "cow"
        } else if m.read_only {
            "ro"
        } else {
            "rw"
        };
        eprintln!(
            "[cargo-unkernel] mount {} -> {} ({mode})",
            m.host_path.display(),
            m.guest_path
        );
    }
}

/// Directory that relative host paths in runner options refer to.
///
/// Cargo starts test binaries in their package directory, so the wrapper exports the directory
/// it was invoked from. Without a wrapper, relative paths refer to the current directory.
fn option_base_dir(invocation_dir: Option<OsString>, host_cwd: &Path) -> PathBuf {
    invocation_dir
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| host_cwd.to_path_buf())
}

/// Execute a compiled Linux binary inside `unkernel` (Cargo runner entry point).
pub fn run_binary(opts: &RunOptions, binary: &Path, args: &[String]) -> Result<i32> {
    let t_total = Instant::now();
    let host_cwd = std::env::current_dir().context("failed to read current working directory")?;
    let option_base = option_base_dir(std::env::var_os(INVOCATION_DIR_ENV), &host_cwd);
    let mut opts = opts.clone();
    opts.vm.resolve_host_paths(&option_base);
    let opts = &opts;

    let resolved_distro: Option<String> = if opts.vm.distro_file.is_some() {
        if !opts.skip_elf_check {
            let _ = inspect_binary(binary)?;
        }
        None
    } else if !opts.skip_elf_check {
        let kind = inspect_binary(binary)?;
        if opts.vm.distro == "auto" {
            Some(resolve_auto_distro(&kind)?.to_string())
        } else if opts.vm.distro == "none" {
            if let Some(warning) = check_distro_compatibility(&kind, "none") {
                eprintln!("cargo-unkernel: warning: {warning}");
            }
            None
        } else {
            if let Some(warning) = check_distro_compatibility(&kind, &opts.vm.distro) {
                eprintln!("cargo-unkernel: warning: {warning}");
            }
            Some(opts.vm.distro.clone())
        }
    } else if opts.vm.distro == "auto" {
        Some("alpine".to_string())
    } else if opts.vm.distro == "none" {
        None
    } else {
        Some(opts.vm.distro.clone())
    };

    let hints = PathHints {
        manifest_dir: std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from),
        workspace_root: std::env::var_os(WORKSPACE_ROOT_ENV).map(PathBuf::from),
        target_dir: std::env::var_os(TARGET_DIR_ENV)
            .or_else(|| std::env::var_os("CARGO_TARGET_DIR"))
            .map(PathBuf::from),
        target_tmpdir: std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from),
        logical_cwd: std::env::var_os("PWD").map(PathBuf::from),
    };
    let extra_mounts = parse_extra_mounts(&opts.mounts, &option_base)?;
    let mirror_host_paths = cfg!(unix) && !opts.no_mirror_paths;

    let mount_plan = plan_mounts(
        binary,
        &host_cwd,
        &hints,
        opts.effective_mount_mode(),
        &extra_mounts,
        mirror_host_paths,
    )?;

    execute_in_vm(opts, resolved_distro, mount_plan, None, args, t_total)
}

/// Execute an arbitrary command inside `unkernel` with the workspace mounted.
pub fn run_exec(opts: &RunOptions, program: &str, args: &[String]) -> Result<i32> {
    let t_total = Instant::now();
    let host_cwd = std::env::current_dir().context("failed to read current working directory")?;
    let logical_cwd = std::env::var_os("PWD").map(PathBuf::from);
    let extra_mounts = parse_extra_mounts(&opts.mounts, &host_cwd)?;
    let mirror_host_paths = cfg!(unix) && !opts.no_mirror_paths;

    let resolved_distro = if opts.vm.distro_file.is_some() || opts.vm.distro == "none" {
        None
    } else if opts.vm.distro == "auto" {
        Some("alpine".to_string())
    } else {
        Some(opts.vm.distro.clone())
    };

    let mount_plan = plan_exec_mounts(
        &host_cwd,
        logical_cwd.as_deref(),
        opts.effective_mount_mode(),
        &extra_mounts,
        mirror_host_paths,
    )?;

    execute_in_vm(
        opts,
        resolved_distro,
        mount_plan,
        Some(program),
        args,
        t_total,
    )
}

/// POSIX `/bin/sh` trampoline used on non-Unix hosts (Windows) where `unkernel-rs`'s 9P server
/// synthesizes `0o644` (non-executable) permissions for host files. Copies the target binary
/// (and any `CARGO_BIN_EXE_*` / `NEXTEST_BIN_EXE_*` binaries) into a per-invocation guest tmpfs
/// directory with `0755`, runs the binary with verbatim arguments, and cleans up tmpfs on exit.
#[cfg(any(not(unix), test))]
const NON_UNIX_STAGE_SCRIPT: &str = r#"_d="$1"; _src="$2"; _dst="$3"; _n="$4"; shift 4
mkdir -p "$_d" || exit 125
cp -- "$_src" "$_dst" && chmod 0755 "$_dst" || { rm -rf "$_d"; exit 125; }
while [ "$_n" -gt 0 ]; do
  _bs="$1"; _bd="$2"; shift 2
  if [ -f "$_bs" ]; then
    cp -- "$_bs" "$_bd" && chmod 0755 "$_bd" || { rm -rf "$_d"; exit 125; }
  fi
  _n=$((_n - 1))
done
"$_dst" "$@"
_rc=$?
rm -rf "$_d"
exit "$_rc""#;

#[cfg(any(not(unix), test))]
fn safe_stage_filename(guest_path: &str, fallback: &str) -> String {
    let raw = guest_path.rsplit('/').next().unwrap_or(fallback);
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

#[cfg(any(not(unix), test))]
fn is_stageable_bin_env(key: &str) -> bool {
    key.starts_with("CARGO_BIN_EXE_") || key.starts_with("NEXTEST_BIN_EXE_")
}

/// Build the guest tmpfs staging command for non-Unix hosts (Windows) and rewrite
/// `CARGO_BIN_EXE_*` / `NEXTEST_BIN_EXE_*` env entries to point at their staged `+x` copies.
#[cfg(any(not(unix), test))]
fn stage_non_unix_exec_with_dir(
    stage_dir: &str,
    guest_binary: &str,
    args: &[String],
    guest_env: &mut std::collections::BTreeMap<String, String>,
) -> (String, Vec<String>) {
    let main_dst = format!("{stage_dir}/{}", safe_stage_filename(guest_binary, "bin"));
    let mut extra_bins: Vec<(String, String)> = Vec::new();

    for (k, v) in guest_env.iter_mut() {
        if is_stageable_bin_env(k) && v.starts_with('/') {
            let idx = extra_bins.len();
            let dst = format!("{stage_dir}/bin_{idx}_{}", safe_stage_filename(v, "exe"));
            extra_bins.push((v.clone(), dst.clone()));
            *v = dst;
        }
    }

    let mut sh_args = Vec::with_capacity(7 + extra_bins.len() * 2 + args.len());
    sh_args.push("-c".to_string());
    sh_args.push(NON_UNIX_STAGE_SCRIPT.to_string());
    sh_args.push("cargo-unkernel-stage".to_string());
    sh_args.push(stage_dir.to_string());
    sh_args.push(guest_binary.to_string());
    sh_args.push(main_dst);
    sh_args.push(extra_bins.len().to_string());
    for (src, dst) in extra_bins {
        sh_args.push(src);
        sh_args.push(dst);
    }
    sh_args.extend(args.iter().cloned());

    ("/bin/sh".to_string(), sh_args)
}

#[cfg(not(unix))]
fn stage_non_unix_exec(
    guest_binary: &str,
    args: &[String],
    guest_env: &mut std::collections::BTreeMap<String, String>,
) -> (String, Vec<String>) {
    let mut rand_bytes = [0u8; 4];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut rand_bytes);
    let stage_dir = format!(
        "/tmp/.cu-exec-{}-{:08x}",
        std::process::id(),
        u32::from_ne_bytes(rand_bytes)
    );
    stage_non_unix_exec_with_dir(&stage_dir, guest_binary, args, guest_env)
}

fn execute_in_vm(
    opts: &RunOptions,
    resolved_distro: Option<String>,
    mount_plan: MountPlan,
    program_override: Option<&str>,
    args: &[String],
    t_total: Instant,
) -> Result<i32> {
    let env_policy = EnvPolicy {
        explicit: opts.env.clone(),
        pass_patterns: opts.env_pass.clone(),
        pass_all: opts.pass_all_env,
    };
    let host_env = collect_host_env_lossless(opts.vm.verbose);
    #[allow(unused_mut)]
    let mut guest_env = build_guest_env(host_env, &mount_plan, &env_policy)?;

    #[cfg(not(unix))]
    let (staged_prog, staged_args);
    let (program, exec_args): (&str, &[String]) = match program_override {
        Some(prog) => (prog, args),
        None => {
            #[cfg(not(unix))]
            {
                let (p, a) = stage_non_unix_exec(&mount_plan.guest_binary, args, &mut guest_env);
                staged_prog = p;
                staged_args = a;
                (&staged_prog, &staged_args)
            }
            #[cfg(unix)]
            {
                (&mount_plan.guest_binary, args)
            }
        }
    };

    let guest_cwd = opts
        .cwd
        .clone()
        .unwrap_or_else(|| mount_plan.guest_cwd.clone());

    // Fast path: reuse parent wrapper's ephemeral warm session server when active & compatible.
    let can_try_session = !opts.vm.sandbox
        && !opts.vm.require_sandbox
        && !opts.vm.net
        && opts.vm.allow_hosts.is_empty()
        && !opts.vm.console
        && !opts.show_diff
        && !opts.commit_cow;
    if can_try_session {
        let effective_distro = if opts.vm.distro_file.is_some() {
            None
        } else {
            resolved_distro.as_deref()
        };
        let distro_label = effective_distro.unwrap_or("none");
        let sess_req = SessionClientRequest {
            distro: distro_label,
            mount_mode: opts.effective_mount_mode(),
            memory_mib: opts.vm.effective_mem(effective_distro),
            cpus: opts.vm.cpus,
            distro_file: opts.vm.distro_file.as_deref(),
            bundle_file: opts.vm.bundle.as_deref(),
            mount_plan: &mount_plan,
            program,
            args: exec_args,
            cwd: &guest_cwd,
            user: opts.user.as_deref(),
            env: &guest_env,
            timeout_ms: opts.vm.timeout_ms,
            verbose: opts.vm.verbose,
        };
        if let Some(code) = try_run_via_session(&sess_req)? {
            return Ok(code);
        }
    }

    let vm_cfg = build_vm_config(&opts.vm, resolved_distro, mount_plan.mounts.clone());
    let snap_opts = SnapshotOptions {
        enabled: !opts.vm.no_snapshot,
        rebuild: opts.vm.rebuild_snapshot,
        verbose: opts.vm.verbose,
    };

    let (vm, origin) = boot_or_restore(vm_cfg, snap_opts)?;
    let guard = FastShutdownGuard::new(vm);

    let mut exec_opts = ExecOptions::new(program, exec_args.iter().map(String::as_str));
    exec_opts.cwd = Some(guest_cwd);
    exec_opts.user = opts.user.clone();
    exec_opts.env = guest_env;
    exec_opts.timeout_ms = None;

    let t_exec = Instant::now();
    let run_res = guard.as_ref().run_stdio_pipes(&exec_opts);
    let exec_ms = t_exec.elapsed().as_millis() as u64;

    let exit_code = match run_res {
        Ok(code) => code,
        Err(err) => {
            let timed_out = guard.as_ref().timed_out();
            guard.shutdown_now();
            if timed_out {
                eprintln!(
                    "cargo-unkernel: VM timed out after {} ms",
                    opts.vm.timeout_ms.unwrap_or(0)
                );
                return Ok(124);
            }
            return Err(anyhow!("guest execution failed: {err:#}"));
        }
    };

    // Freeze the guest VM BEFORE inspecting or committing `:cow` overlays so no unawaited
    // background child process can mutate staged files between `diff` and `commit`.
    guard.as_ref().pause();

    let cow_diffs = guard.as_ref().diff_all_workspaces();
    if opts.show_diff {
        format_cow_diffs(&cow_diffs);
    }
    if opts.commit_cow && exit_code == 0 {
        for diff in &cow_diffs {
            if !diff.is_empty() {
                guard
                    .as_ref()
                    .commit_workspace(&diff.guest_path)
                    .map_err(|e| {
                        anyhow!("failed to commit cow workspace {}: {e:#}", diff.guest_path)
                    })?;
            }
        }
    }

    let peak_rss = guard.as_ref().timings().peak_rss_mib;
    guard.shutdown_now();

    if opts.vm.verbose {
        log_verbose_summary(
            &origin,
            &mount_plan,
            exec_ms,
            t_total.elapsed().as_millis() as u64,
            exit_code,
            peak_rss,
        );
    }
    warn_if_cwasm_missed(&origin, opts.vm.no_disk_cache);

    Ok(exit_code)
}

/// Pre-download artifacts, compile `.cwasm`, and create the warm `.ukram` RAM snapshot.
pub fn run_warm(vm: &VmArgs) -> Result<i32> {
    let targets: Vec<Option<String>> = if vm.distro_file.is_some() {
        vec![None]
    } else if vm.distro == "all" {
        vec![Some("alpine".to_string()), Some("debian".to_string())]
    } else if vm.distro == "auto" {
        vec![Some("alpine".to_string())]
    } else if vm.distro == "none" {
        vec![None]
    } else {
        vec![Some(vm.distro.clone())]
    };

    for distro in targets {
        let cfg = build_vm_config(vm, distro, Vec::new());
        let report = warm_cache(cfg, !vm.no_snapshot, vm.rebuild_snapshot)?;
        if let Some(path) = report.snapshot_path {
            let status = if report.reused_snapshot {
                "reused"
            } else {
                "created"
            };
            println!(
                "Warm snapshot {status} in {} ms: {} ({} KiB)",
                report.elapsed_ms,
                path.display(),
                report.snapshot_bytes.unwrap_or(0) / 1024
            );
        } else {
            println!(
                "Preloaded unkernel kernel/distro cache in {} ms (snapshot disabled)",
                report.elapsed_ms
            );
        }
    }
    Ok(0)
}

/// Inspect or clean cached `.ukram` warm boot snapshots.
pub fn run_cache(action: &CacheAction) -> Result<i32> {
    match action {
        CacheAction::Status { cache_dir } => {
            let root = cache_dir.clone().unwrap_or_else(default_cache_dir);
            let snap_dir = snapshot_cache_dir(cache_dir.as_deref());
            let snaps = list_snapshots(cache_dir.as_deref())?;
            let distros = list_cached_distro_images(&root)
                .map_err(|e| anyhow!("failed to list cached distro images: {e:#}"))?;

            println!("unkernel-rs cache root: {}", root.display());
            println!("snapshot cache dir:     {}", snap_dir.display());
            println!("\nCached distro images ({}):", distros.len());
            for img in &distros {
                println!(
                    "  {}  {:.1} MiB  {}",
                    img.release,
                    img.size_bytes as f64 / (1024.0 * 1024.0),
                    img.path.display()
                );
            }
            println!("\nWarm RAM snapshots ({}):", snaps.len());
            let mut total_bytes = 0u64;
            for snap in &snaps {
                total_bytes += snap.size_bytes;
                println!(
                    "  {:>7.1} KiB  {}",
                    snap.size_bytes as f64 / 1024.0,
                    snap.path.display()
                );
            }
            if !snaps.is_empty() {
                println!("  total: {:.2} MiB", total_bytes as f64 / (1024.0 * 1024.0));
            }
            Ok(0)
        }
        CacheAction::Clean { cache_dir } => {
            let (count, bytes) = clean_snapshots(cache_dir.as_deref())?;
            println!(
                "Removed {count} cached snapshot(s) ({:.2} MiB)",
                bytes as f64 / (1024.0 * 1024.0)
            );
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_mounts_resolve_against_the_invocation_directory() {
        let root = std::env::temp_dir();
        let package = root.join("member");
        let base = option_base_dir(Some(root.clone().into_os_string()), &package);
        assert_eq!(base, root);
        assert_eq!(option_base_dir(None, &package), package);
        assert_eq!(option_base_dir(Some("relative".into()), &package), package);

        let mounts = parse_extra_mounts(&["data:/data:ro".to_string()], &base).unwrap();
        assert_eq!(mounts[0].host_path, root.join("data"));
        assert_eq!(mounts[0].guest_path, "/data");
        assert!(mounts[0].read_only);
    }

    #[test]
    fn non_unix_staging_rewrites_cargo_and_nextest_bin_exe_and_preserves_args() {
        let mut env = std::collections::BTreeMap::from([
            (
                "CARGO_BIN_EXE_linux-e2e".to_string(),
                "/workspace/target/aarch64-unknown-linux-musl/debug/linux-e2e".to_string(),
            ),
            (
                "NEXTEST_BIN_EXE_helper".to_string(),
                "/workspace/target/aarch64-unknown-linux-musl/debug/helper".to_string(),
            ),
            ("CARGO_PKG_NAME".to_string(), "linux-e2e".to_string()),
        ]);
        let user_args = vec!["--nocapture".to_string(), "test name".to_string()];
        let (prog, sh_args) = stage_non_unix_exec_with_dir(
            "/tmp/.cu-exec-42-deadbeef",
            "/workspace/target/aarch64-unknown-linux-musl/debug/deps/integration-abc",
            &user_args,
            &mut env,
        );

        assert_eq!(prog, "/bin/sh");
        assert_eq!(sh_args[0], "-c");
        assert_eq!(sh_args[2], "cargo-unkernel-stage");
        assert_eq!(sh_args[3], "/tmp/.cu-exec-42-deadbeef");
        assert_eq!(
            sh_args[4],
            "/workspace/target/aarch64-unknown-linux-musl/debug/deps/integration-abc"
        );
        assert_eq!(sh_args[5], "/tmp/.cu-exec-42-deadbeef/integration-abc");
        assert_eq!(sh_args[6], "2");
        assert_eq!(
            sh_args[7],
            "/workspace/target/aarch64-unknown-linux-musl/debug/linux-e2e"
        );
        assert_eq!(sh_args[8], "/tmp/.cu-exec-42-deadbeef/bin_0_linux-e2e");
        assert_eq!(
            sh_args[9],
            "/workspace/target/aarch64-unknown-linux-musl/debug/helper"
        );
        assert_eq!(sh_args[10], "/tmp/.cu-exec-42-deadbeef/bin_1_helper");
        assert_eq!(&sh_args[11..], &["--nocapture", "test name"]);

        assert_eq!(
            env.get("CARGO_BIN_EXE_linux-e2e").map(String::as_str),
            Some("/tmp/.cu-exec-42-deadbeef/bin_0_linux-e2e")
        );
        assert_eq!(
            env.get("NEXTEST_BIN_EXE_helper").map(String::as_str),
            Some("/tmp/.cu-exec-42-deadbeef/bin_1_helper")
        );
        assert_eq!(
            env.get("CARGO_PKG_NAME").map(String::as_str),
            Some("linux-e2e")
        );
    }
}
