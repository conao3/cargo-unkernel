use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use unkernel_rs::{RamSnapshot, Vm, VmConfig, default_cache_dir};

const SNAPSHOT_SCHEMA_VERSION: &str = "v1";

/// Options controlling `.ukram` live-RAM warm boot snapshot caching.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotOptions {
    pub enabled: bool,
    pub rebuild: bool,
    pub verbose: bool,
}

/// Telemetry about how the guest VM was obtained.
#[derive(Debug, Clone)]
pub enum BootOrigin {
    RestoredSnapshot {
        path: PathBuf,
        load_ms: u64,
        module_load_ms: u64,
        restore_ms: u64,
        mount_ms: u64,
    },
    ColdBootCreatedSnapshot {
        path: PathBuf,
        boot_ms: u64,
        snapshot_ms: u64,
        mount_ms: u64,
        snapshot_bytes: u64,
    },
    ColdBootDirect {
        boot_ms: u64,
        reason: &'static str,
    },
}

/// Information about a single cached `.ukram` snapshot on disk.
#[derive(Debug, Clone)]
pub struct CachedSnapshotInfo {
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// Directory storing `cargo-unkernel`'s cached `.ukram` warm boot snapshots.
pub fn snapshot_cache_dir(cache_dir: Option<&Path>) -> PathBuf {
    cache_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_cache_dir)
        .join("cargo-unkernel")
        .join("snapshots")
}

/// Determine whether a `VmConfig` is eligible for clean base `.ukram` snapshot caching.
pub fn can_use_snapshot(cfg: &VmConfig, enabled: bool) -> Result<(), &'static str> {
    if !enabled {
        return Err("disabled by --no-snapshot");
    }
    if cfg.no_disk_cache {
        return Err("disabled by --no-disk-cache");
    }
    if cfg.net.enabled
        || cfg.net.deny_all_egress
        || cfg.net.sinkhole
        || !cfg.net.allow_hosts.is_empty()
        || !cfg.net.port_forwards.is_empty()
    {
        return Err("networking enabled (cold boot configures eth0/DHCP)");
    }
    if cfg.image.is_some() {
        return Err("OCI image configured");
    }
    if cfg.data_disk.is_some() {
        return Err("persistent data disk configured");
    }
    if cfg.distro.as_deref() == Some("freebsd") {
        return Err("FreeBSD guest does not use kwtty RAM snapshots");
    }
    Ok(())
}

fn sanitize_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn short_file_sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to open {} for cache key hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().take(6).map(|b| format!("{b:02x}")).collect())
}

/// Build the deterministic cache path for a clean base VM `.ukram` snapshot.
pub fn snapshot_path_for(cfg: &VmConfig) -> Result<PathBuf> {
    let distro = cfg.distro.as_deref().unwrap_or("none");
    let mut name = format!(
        "{SNAPSHOT_SCHEMA_VERSION}-{}-{}-mem{}-cpu{}",
        sanitize_token(&cfg.unkernel_version),
        sanitize_token(distro),
        cfg.memory_mib,
        cfg.cpus,
    );
    if let Some(bundle) = &cfg.bundle_file {
        let h = short_file_sha256(bundle)?;
        name.push_str(&format!("-bundle_{h}"));
    }
    if let Some(distro_file) = &cfg.distro_file {
        let h = short_file_sha256(distro_file)?;
        name.push_str(&format!("-distro_{h}"));
    }
    name.push_str(".ukram");
    Ok(snapshot_cache_dir(cfg.cache_dir.as_deref()).join(name))
}

fn save_snapshot_atomic(snap: &RamSnapshot, target: &Path) -> Result<u64> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create snapshot cache directory {}",
                parent.display()
            )
        })?;
    }
    let tmp = target.with_extension(format!(
        "ukram.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let save_res = snap
        .save(&tmp)
        .map_err(|e| anyhow!("failed to write RAM snapshot {}: {e:#}", tmp.display()));
    if let Err(err) = save_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    let size = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if let Err(err) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| {
            format!(
                "failed to move RAM snapshot {} -> {}",
                tmp.display(),
                target.display()
            )
        });
    }
    Ok(size)
}

fn make_clean_base_config(cfg: &VmConfig) -> VmConfig {
    VmConfig {
        memory_mib: cfg.memory_mib,
        cpus: cfg.cpus,
        distro: cfg.distro.clone(),
        distro_file: cfg.distro_file.clone(),
        image: None,
        bundle_file: cfg.bundle_file.clone(),
        cache_dir: cfg.cache_dir.clone(),
        unkernel_version: cfg.unkernel_version.clone(),
        offline: cfg.offline,
        rebuild_cache: cfg.rebuild_cache,
        no_disk_cache: cfg.no_disk_cache,
        jit: cfg.jit,
        mounts: Vec::new(),
        data_disk: None,
        data_disk_ro: false,
        data_disk_snapshot: false,
        data_disk_snapshot_state: None,
        workspace_snapshots: Vec::new(),
        net: Default::default(),
        switch: None,
        monitor: Default::default(),
        vm_timeout: None,
        time_warp: false,
        sandbox: false,
        require_sandbox: false,
        forward_console: cfg.forward_console,
        tcp_console: None,
    }
}

fn attach_mounts_dynamically(vm: &Vm, cfg: &VmConfig) -> Result<()> {
    for m in &cfg.mounts {
        if m.copy_on_write {
            vm.mount_cow(&m.host_path, &m.guest_path).map_err(|e| {
                anyhow!(
                    "failed to mount {}:{} (cow): {e:#}",
                    m.host_path.display(),
                    m.guest_path
                )
            })?;
        } else {
            vm.mount(&m.host_path, &m.guest_path, m.read_only)
                .map_err(|e| {
                    anyhow!(
                        "failed to mount {}:{}: {e:#}",
                        m.host_path.display(),
                        m.guest_path
                    )
                })?;
        }
    }
    Ok(())
}

/// Boot a VM from a cached `.ukram` live-RAM snapshot when available, or cold-boot
/// and populate the snapshot cache automatically for fast subsequent invocations.
pub fn boot_or_restore(cfg: VmConfig, opts: SnapshotOptions) -> Result<(Vm, BootOrigin)> {
    if let Err(reason) = can_use_snapshot(&cfg, opts.enabled) {
        let t0 = Instant::now();
        let vm = Vm::boot(cfg).map_err(|e| anyhow!("failed to boot unkernel VM: {e:#}"))?;
        return Ok((
            vm,
            BootOrigin::ColdBootDirect {
                boot_ms: t0.elapsed().as_millis() as u64,
                reason,
            },
        ));
    }

    let snap_path = snapshot_path_for(&cfg)?;

    // Fast path: restore from cached .ukram snapshot.
    if !opts.rebuild && snap_path.is_file() {
        let t_load = Instant::now();
        match RamSnapshot::load_with_config(&snap_path, &cfg) {
            Ok(snap) => {
                let load_ms = t_load.elapsed().as_millis() as u64;
                let t_restore = Instant::now();
                match snap.restore(None, None) {
                    Ok(vm) => {
                        let total_restore_ms = t_restore.elapsed().as_millis() as u64;
                        let timings = vm.timings();
                        let mount_ms = total_restore_ms
                            .saturating_sub(timings.module_load_ms)
                            .saturating_sub(timings.ready_ms);
                        return Ok((
                            vm,
                            BootOrigin::RestoredSnapshot {
                                path: snap_path,
                                load_ms,
                                module_load_ms: timings.module_load_ms,
                                restore_ms: timings.ready_ms,
                                mount_ms,
                            },
                        ));
                    }
                    Err(e) => {
                        if opts.verbose {
                            eprintln!(
                                "[cargo-unkernel] cached snapshot restore failed ({e:#}); regenerating {}",
                                snap_path.display()
                            );
                        }
                        let _ = fs::remove_file(&snap_path);
                    }
                }
            }
            Err(e) => {
                if opts.verbose {
                    eprintln!(
                        "[cargo-unkernel] cached snapshot invalid ({e:#}); regenerating {}",
                        snap_path.display()
                    );
                }
                let _ = fs::remove_file(&snap_path);
            }
        }
    }

    // Cache miss: boot clean base VM (no mounts) so the saved RAM snapshot stays project-agnostic.
    let clean_cfg = make_clean_base_config(&cfg);
    let t_boot = Instant::now();
    let base_vm =
        Vm::boot(clean_cfg).map_err(|e| anyhow!("failed to boot base unkernel VM: {e:#}"))?;
    let boot_ms = t_boot.elapsed().as_millis() as u64;

    let t_snap = Instant::now();
    let snap = base_vm
        .ram_snapshot()
        .map_err(|e| anyhow!("failed to capture base RAM snapshot: {e:#}"))?;
    let snapshot_bytes = save_snapshot_atomic(&snap, &snap_path)?;
    let snapshot_ms = t_snap.elapsed().as_millis() as u64;

    // If Landlock sandboxing or hard VM timeout was requested, restore from the just-captured
    // snapshot with full `cfg` so Landlock/epoch ticker apply cleanly before executing user code.
    if cfg.sandbox || cfg.require_sandbox || cfg.vm_timeout.is_some() {
        base_vm.pause();
        base_vm.shutdown();
        let t_restore = Instant::now();
        let loaded = RamSnapshot::load_with_config(&snap_path, &cfg)
            .map_err(|e| anyhow!("failed to reload freshly saved RAM snapshot: {e:#}"))?;
        let vm = loaded
            .restore(None, None)
            .map_err(|e| anyhow!("failed to restore freshly saved RAM snapshot: {e:#}"))?;
        let mount_ms = t_restore.elapsed().as_millis() as u64;
        return Ok((
            vm,
            BootOrigin::ColdBootCreatedSnapshot {
                path: snap_path,
                boot_ms,
                snapshot_ms,
                mount_ms,
                snapshot_bytes,
            },
        ));
    }

    // Common case: reuse the already-booted VM directly and attach mounts dynamically (zero double boot).
    let t_mount = Instant::now();
    if let Err(err) = attach_mounts_dynamically(&base_vm, &cfg) {
        base_vm.pause();
        base_vm.shutdown();
        return Err(err);
    }
    let mount_ms = t_mount.elapsed().as_millis() as u64;

    Ok((
        base_vm,
        BootOrigin::ColdBootCreatedSnapshot {
            path: snap_path,
            boot_ms,
            snapshot_ms,
            mount_ms,
            snapshot_bytes,
        },
    ))
}

/// Pre-fetch artifacts, compile `.cwasm`, and optionally build the `.ukram` warm snapshot.
pub fn warm_cache(
    cfg: VmConfig,
    create_snapshot: bool,
    rebuild_snapshot: bool,
) -> Result<WarmReport> {
    let t_total = Instant::now();
    let clean_cfg = make_clean_base_config(&cfg);
    let snap_path = snapshot_path_for(&clean_cfg)?;

    if !create_snapshot {
        Vm::preload(&clean_cfg)
            .map_err(|e| anyhow!("failed to preload unkernel artifacts: {e:#}"))?;
        return Ok(WarmReport {
            snapshot_path: None,
            snapshot_bytes: None,
            reused_snapshot: false,
            elapsed_ms: t_total.elapsed().as_millis() as u64,
        });
    }

    if !rebuild_snapshot && snap_path.is_file() {
        // Validate the existing snapshot is readable for this config.
        if RamSnapshot::load_with_config(&snap_path, &clean_cfg).is_ok() {
            let size = fs::metadata(&snap_path).map(|m| m.len()).unwrap_or(0);
            return Ok(WarmReport {
                snapshot_path: Some(snap_path),
                snapshot_bytes: Some(size),
                reused_snapshot: true,
                elapsed_ms: t_total.elapsed().as_millis() as u64,
            });
        }
        let _ = fs::remove_file(&snap_path);
    }

    let vm = Vm::boot(clean_cfg).map_err(|e| anyhow!("failed to boot VM for warming: {e:#}"))?;
    let snap_res = vm
        .ram_snapshot()
        .map_err(|e| anyhow!("failed to capture RAM snapshot: {e:#}"));
    vm.pause();
    vm.shutdown();
    let snap = snap_res?;
    let size = save_snapshot_atomic(&snap, &snap_path)?;

    Ok(WarmReport {
        snapshot_path: Some(snap_path),
        snapshot_bytes: Some(size),
        reused_snapshot: false,
        elapsed_ms: t_total.elapsed().as_millis() as u64,
    })
}

#[derive(Debug, Clone)]
pub struct WarmReport {
    pub snapshot_path: Option<PathBuf>,
    pub snapshot_bytes: Option<u64>,
    pub reused_snapshot: bool,
    pub elapsed_ms: u64,
}

/// List all cached `.ukram` snapshots managed by `cargo-unkernel`.
pub fn list_snapshots(cache_dir: Option<&Path>) -> Result<Vec<CachedSnapshotInfo>> {
    let dir = snapshot_cache_dir(cache_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read snapshot cache dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("ukram")
            && let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            out.push(CachedSnapshotInfo {
                path,
                size_bytes: meta.len(),
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Delete all cached `.ukram` snapshots managed by `cargo-unkernel`.
pub fn clean_snapshots(cache_dir: Option<&Path>) -> Result<(usize, u64)> {
    let entries = list_snapshots(cache_dir)?;
    let mut removed_count = 0usize;
    let mut removed_bytes = 0u64;
    for item in entries {
        fs::remove_file(&item.path)
            .with_context(|| format!("failed to remove snapshot {}", item.path.display()))?;
        removed_count += 1;
        removed_bytes += item.size_bytes;
    }
    Ok((removed_count, removed_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_path_reflects_version_distro_memory_and_cpus() {
        let mut cfg = VmConfig::default();
        cfg.memory_mib = 256;
        cfg.cpus = 2;
        cfg.distro = Some("alpine".into());
        let p = snapshot_path_for(&cfg).unwrap();
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(name.contains("alpine"), "name={name}");
        assert!(name.contains("mem256"), "name={name}");
        assert!(name.contains("cpu2"), "name={name}");
        assert!(name.ends_with(".ukram"), "name={name}");
    }

    #[test]
    fn snapshot_disabled_when_net_enabled() {
        let mut cfg = VmConfig::default();
        assert!(can_use_snapshot(&cfg, true).is_ok());
        cfg.net.enabled = true;
        assert!(can_use_snapshot(&cfg, true).is_err());
    }
}
