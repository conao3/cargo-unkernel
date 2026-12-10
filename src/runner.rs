use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use unkernel_rs::cache::list_cached_distro_images;
use unkernel_rs::{ExecOptions, MountSpec, NetConfig, VmConfig, WorkspaceDiff, default_cache_dir};

use crate::cli::{CacheAction, RunOptions, VmArgs};
use crate::elf::{check_distro_compatibility, inspect_binary};
use crate::env::{EnvPolicy, build_guest_env};
use crate::paths::{MountPlan, plan_exec_mounts, plan_mounts};
use crate::snapshot::{
    BootOrigin, SnapshotOptions, boot_or_restore, clean_snapshots, list_snapshots,
    snapshot_cache_dir, warm_cache,
};

fn build_vm_config(vm: &VmArgs, mounts: Vec<MountSpec>) -> VmConfig {
    let distro = if vm.distro == "none" {
        None
    } else {
        Some(vm.distro.clone())
    };
    let net_enabled = vm.net || !vm.allow_hosts.is_empty();
    let net = NetConfig {
        enabled: net_enabled,
        allow_lan: vm.allow_lan,
        allow_hosts: vm.allow_hosts.clone(),
        ..NetConfig::default()
    };
    VmConfig {
        memory_mib: vm.mem,
        cpus: vm.cpus,
        distro,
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

fn parse_extra_mounts(specs: &[String]) -> Result<Vec<MountSpec>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let parsed =
            MountSpec::parse(spec).map_err(|e| anyhow!("invalid --mount spec {spec:?}: {e:#}"))?;
        out.push(parsed);
    }
    Ok(out)
}

fn format_cow_diffs(diffs: &[WorkspaceDiff]) {
    for d in diffs {
        if d.is_empty() {
            continue;
        }
        eprintln!("[cargo-unkernel] cow diff for {}:", d.guest_path);
        for p in &d.created {
            eprintln!("  + {p}");
        }
        for p in &d.modified {
            eprintln!("  M {p}");
        }
        for p in &d.deleted {
            eprintln!("  - {p}");
        }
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
            restore_ms,
            mount_ms,
        } => {
            eprintln!(
                "[cargo-unkernel] snapshot=hit ({}) snap_load={}ms mod={}ms resume={}ms mount={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                path.display(),
                load_ms,
                module_load_ms,
                restore_ms,
                mount_ms,
                exec_ms,
                total_ms,
                peak_rss_mib,
                exit_code
            );
        }
        BootOrigin::ColdBootCreatedSnapshot {
            path,
            boot_ms,
            snapshot_ms,
            mount_ms,
            snapshot_bytes,
        } => {
            eprintln!(
                "[cargo-unkernel] snapshot=created ({}, {} KiB) boot={}ms snap={}ms mount={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                path.display(),
                snapshot_bytes / 1024,
                boot_ms,
                snapshot_ms,
                mount_ms,
                exec_ms,
                total_ms,
                peak_rss_mib,
                exit_code
            );
        }
        BootOrigin::ColdBootDirect { boot_ms, reason } => {
            eprintln!(
                "[cargo-unkernel] snapshot=skipped ({reason}) boot={}ms exec={}ms total={}ms rss={:.1}MiB exit={}",
                boot_ms, exec_ms, total_ms, peak_rss_mib, exit_code
            );
        }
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

/// Execute a compiled Linux binary inside `unkernel` (Cargo runner entry point).
pub fn run_binary(opts: &RunOptions, binary: &Path, args: &[String]) -> Result<i32> {
    let t_total = Instant::now();

    if !opts.skip_elf_check {
        let kind = inspect_binary(binary)?;
        if let Some(warning) = check_distro_compatibility(&kind, &opts.vm.distro) {
            eprintln!("cargo-unkernel: warning: {warning}");
        }
    }

    let host_cwd = std::env::current_dir().context("failed to read current working directory")?;
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let extra_mounts = parse_extra_mounts(&opts.mounts)?;
    let mirror_host_paths = cfg!(unix) && !opts.no_mirror_paths;

    let mount_plan = plan_mounts(
        binary,
        &host_cwd,
        manifest_dir.as_deref(),
        target_dir.as_deref(),
        opts.effective_mount_mode(),
        &extra_mounts,
        mirror_host_paths,
    )?;

    execute_in_vm(opts, mount_plan, None, args, t_total)
}

/// Execute an arbitrary command inside `unkernel` with the workspace mounted.
pub fn run_exec(opts: &RunOptions, program: &str, args: &[String]) -> Result<i32> {
    let t_total = Instant::now();
    let host_cwd = std::env::current_dir().context("failed to read current working directory")?;
    let extra_mounts = parse_extra_mounts(&opts.mounts)?;
    let mirror_host_paths = cfg!(unix) && !opts.no_mirror_paths;

    let mount_plan = plan_exec_mounts(
        &host_cwd,
        opts.effective_mount_mode(),
        &extra_mounts,
        mirror_host_paths,
    )?;

    execute_in_vm(opts, mount_plan, Some(program), args, t_total)
}

fn execute_in_vm(
    opts: &RunOptions,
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
    let guest_env = build_guest_env(std::env::vars(), &mount_plan, &env_policy)?;

    let vm_cfg = build_vm_config(&opts.vm, mount_plan.mounts.clone());
    let snap_opts = SnapshotOptions {
        enabled: !opts.vm.no_snapshot,
        rebuild: opts.vm.rebuild_snapshot,
        verbose: opts.vm.verbose,
    };

    let (vm, origin) = boot_or_restore(vm_cfg, snap_opts)?;

    let program = program_override.unwrap_or(&mount_plan.guest_binary);
    let mut exec_opts = ExecOptions::new(program, args.iter().map(String::as_str));
    exec_opts.cwd = Some(
        opts.cwd
            .clone()
            .unwrap_or_else(|| mount_plan.guest_cwd.clone()),
    );
    exec_opts.user = opts.user.clone();
    exec_opts.env = guest_env;
    exec_opts.timeout_ms = None;

    let t_exec = Instant::now();
    let run_res = vm.run_stdio_pipes(&exec_opts);
    let exec_ms = t_exec.elapsed().as_millis() as u64;

    let exit_code = match run_res {
        Ok(code) => code,
        Err(err) => {
            let timed_out = vm.timed_out();
            vm.shutdown();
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

    let cow_diffs = vm.diff_all_workspaces();
    if opts.show_diff {
        format_cow_diffs(&cow_diffs);
    }
    if opts.commit_cow && exit_code == 0 {
        for diff in &cow_diffs {
            if !diff.is_empty() {
                vm.commit_workspace(&diff.guest_path).map_err(|e| {
                    anyhow!("failed to commit cow workspace {}: {e:#}", diff.guest_path)
                })?;
            }
        }
    }

    let peak_rss = vm.timings().peak_rss_mib;
    // All 9P host writes completed before the guest binary exited and there is no
    // writable ext4 data disk attached; fast-exit skips the unnecessary guest `poweroff`
    // round-trip (~240ms on Alpine, ~800ms on minimal initrd) while still stopping workers cleanly.
    vm.pause();
    vm.shutdown();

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

    Ok(exit_code)
}

/// Pre-download artifacts, compile `.cwasm`, and create the warm `.ukram` RAM snapshot.
pub fn run_warm(vm: &VmArgs) -> Result<i32> {
    let cfg = build_vm_config(vm, Vec::new());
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
