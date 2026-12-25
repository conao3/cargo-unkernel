use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use unkernel_rs::{RamSnapshot, RestoreOptions, Vm, VmConfig, default_cache_dir};

/// Bump whenever snapshot filename/layout semantics or the `unkernel-rs` snapshot ABI changes.
const SNAPSHOT_SCHEMA_VERSION: &str = "v2-uk0.12.0";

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
        from_cwasm_cache: bool,
        restore_ms: u64,
        residual_ms: u64,
    },
    ColdBootCreatedSnapshot {
        path: PathBuf,
        boot_ms: u64,
        from_cwasm_cache: bool,
        snapshot_ms: u64,
        mount_ms: u64,
        snapshot_bytes: u64,
        saved: bool,
    },
    ColdBootDirect {
        boot_ms: u64,
        from_cwasm_cache: bool,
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
        || cfg.net_device.is_some()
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

/// Fast O(1) metadata fingerprint `(canonical_path, len, mtime_ns)` for local custom
/// `--bundle` / `--distro-file` paths, avoiding full-file SHA-256 on every invocation.
fn fast_file_fingerprint(path: &Path) -> Result<String> {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = fs::metadata(&canon)
        .with_context(|| format!("failed to stat {} for cache key", path.display()))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(canon.to_string_lossy().as_bytes());
    hasher.update(b":");
    hasher.update(meta.len().to_le_bytes());
    hasher.update(mtime_ns.to_le_bytes());
    let digest = hasher.finalize();
    Ok(digest.iter().take(6).map(|b| format!("{b:02x}")).collect())
}

fn short_str_hash(val: &str) -> String {
    let digest = Sha256::digest(val.as_bytes());
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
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
        let h = fast_file_fingerprint(bundle)?;
        name.push_str(&format!("-bundle_{h}"));
    } else if let Ok(pin) = std::env::var("UNKERNEL_RS_BUNDLE_SHA256")
        && !pin.trim().is_empty()
    {
        name.push_str(&format!("-bpin_{}", short_str_hash(pin.trim())));
    }
    if let Some(distro_file) = &cfg.distro_file {
        let h = fast_file_fingerprint(distro_file)?;
        name.push_str(&format!("-distro_{h}"));
    } else if let Ok(pin) = std::env::var("UNKERNEL_RS_DISTRO_SHA256")
        && !pin.trim().is_empty()
    {
        name.push_str(&format!("-dpin_{}", short_str_hash(pin.trim())));
    }
    name.push_str(".ukram");
    Ok(snapshot_cache_dir(cfg.cache_dir.as_deref()).join(name))
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| {
        format!(
            "failed to create snapshot cache directory {}",
            dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(dir).with_context(|| {
            format!("failed to stat snapshot cache directory {}", dir.display())
        })?;
        if !meta.file_type().is_dir() {
            anyhow::bail!(
                "snapshot cache directory {} is not a real directory",
                dir.display()
            );
        }
        let my_uid = current_unix_uid();
        if meta.uid() != my_uid {
            anyhow::bail!(
                "snapshot cache directory {} is owned by uid {} (expected {})",
                dir.display(),
                meta.uid(),
                my_uid
            );
        }
        if (meta.mode() & 0o077) != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!(
                    "failed to restrict permissions on snapshot cache directory {}",
                    dir.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Verify that an existing `.ukram` snapshot on Unix is a regular file (not a symlink)
/// inside a trusted directory owned by the current user and not group/world writable.
fn verify_snapshot_ownership(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let my_uid = current_unix_uid();
        if let Some(parent) = path.parent() {
            let pmeta = fs::symlink_metadata(parent).with_context(|| {
                format!("failed to stat snapshot parent dir {}", parent.display())
            })?;
            if !pmeta.file_type().is_dir() || pmeta.uid() != my_uid || (pmeta.mode() & 0o022) != 0 {
                anyhow::bail!(
                    "refusing to load RAM snapshot from untrusted directory {}",
                    parent.display()
                );
            }
        }
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("failed to stat snapshot {}", path.display()))?;
        if !meta.file_type().is_file() {
            anyhow::bail!(
                "refusing to load non-regular RAM snapshot {}",
                path.display()
            );
        }
        if meta.uid() != my_uid {
            anyhow::bail!(
                "refusing to load RAM snapshot {} owned by uid {} (expected {})",
                path.display(),
                meta.uid(),
                my_uid
            );
        }
        if (meta.mode() & 0o022) != 0 {
            anyhow::bail!(
                "refusing to load group/world-writable RAM snapshot {} (mode {:o})",
                path.display(),
                meta.mode() & 0o777
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(unix)]
fn current_unix_uid() -> u32 {
    // Direct FFI avoids a dependency on `libc` for a single call.
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

fn save_snapshot_atomic(snap: &RamSnapshot, target: &Path) -> Result<u64> {
    if let Some(parent) = target.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = target.with_extension(format!(
        "ukram.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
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

fn acquire_snapshot_lock(snap_path: &Path) -> Option<File> {
    let parent = snap_path.parent()?;
    if ensure_private_dir(parent).is_err() {
        return None;
    }
    let lock_path = snap_path.with_extension("ukram.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
    }
    if file.lock().is_ok() {
        Some(file)
    } else {
        None
    }
}

pub fn make_clean_base_config(cfg: &VmConfig) -> VmConfig {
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
        net_device: None,
        monitor: Default::default(),
        vm_timeout: None,
        time_warp: false,
        sandbox: false,
        require_sandbox: false,
        forward_console: cfg.forward_console,
        tcp_console: None,
    }
}

pub fn attach_mounts_dynamically(vm: &Vm, cfg: &VmConfig) -> Result<()> {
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

/// Load a cached `.ukram` snapshot into memory (creating it once under an advisory lock
/// if absent). Used by both standalone runners and the in-process session server.
pub fn load_or_create_base_snapshot(
    cfg: &VmConfig,
    opts: SnapshotOptions,
) -> Result<(RamSnapshot, PathBuf, bool)> {
    let clean_cfg = make_clean_base_config(cfg);
    let snap_path = snapshot_path_for(&clean_cfg)?;

    if !opts.rebuild
        && snap_path.is_file()
        && verify_snapshot_ownership(&snap_path).is_ok()
        && let Ok(snap) = RamSnapshot::load_with_config(&snap_path, cfg)
    {
        return Ok((snap, snap_path, true));
    }

    let _lock = acquire_snapshot_lock(&snap_path);

    // Double-check after acquiring lock in case a sibling runner created the snapshot.
    if !opts.rebuild
        && snap_path.is_file()
        && verify_snapshot_ownership(&snap_path).is_ok()
        && let Ok(snap) = RamSnapshot::load_with_config(&snap_path, cfg)
    {
        return Ok((snap, snap_path, true));
    }

    let vm = Vm::boot(clean_cfg).map_err(|e| anyhow!("failed to boot base unkernel VM: {e:#}"))?;
    let snap_res = vm
        .ram_snapshot()
        .map_err(|e| anyhow!("failed to capture base RAM snapshot: {e:#}"));
    vm.pause();
    vm.shutdown();
    let snap = snap_res?;

    save_snapshot_atomic(&snap, &snap_path)?;
    verify_snapshot_ownership(&snap_path)?;

    // Rebind caller's full VmConfig (mounts, memory, cpus, etc.) via load_with_config.
    let loaded = RamSnapshot::load_with_config(&snap_path, cfg).map_err(|e| {
        anyhow!("failed to reload freshly saved RAM snapshot with session config: {e:#}")
    })?;
    Ok((loaded, snap_path, false))
}

fn try_restore_existing(
    snap_path: &Path,
    cfg: &VmConfig,
    opts: SnapshotOptions,
) -> Result<Option<(Vm, BootOrigin)>> {
    if opts.rebuild || !snap_path.is_file() {
        return Ok(None);
    }
    if let Err(err) = verify_snapshot_ownership(snap_path) {
        if opts.verbose {
            eprintln!("[cargo-unkernel] skipping snapshot: {err:#}");
        }
        return Ok(None);
    }

    let t_load = Instant::now();
    let snap = match RamSnapshot::load_with_config(snap_path, cfg) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("{e:#}");
            let is_format_or_version_err = msg.contains("magic")
                || msg.contains("header")
                || msg.contains("truncated")
                || msg.contains("kernel version")
                || msg.contains("unexpected data")
                || msg.contains("invalid CPU count");
            if opts.verbose {
                eprintln!(
                    "[cargo-unkernel] cached snapshot load failed ({msg}); {}",
                    if is_format_or_version_err {
                        "regenerating"
                    } else {
                        "skipping"
                    }
                );
            }
            if is_format_or_version_err {
                let _ = fs::remove_file(snap_path);
            }
            return Ok(None);
        }
    };
    let load_ms = t_load.elapsed().as_millis() as u64;

    let t_restore = Instant::now();
    // Never delete the shared snapshot if `restore` fails (e.g. due to `--timeout-ms`
    // or a bad mount path): propagate the error directly.
    let vm = snap
        .restore_with_options(RestoreOptions::default())
        .map_err(|e| {
            anyhow!(
                "failed to restore VM from cached snapshot {}: {e:#}",
                snap_path.display()
            )
        })?;
    let total_restore_ms = t_restore.elapsed().as_millis() as u64;
    let timings = vm.timings();
    let residual_ms = total_restore_ms
        .saturating_sub(timings.module_load_ms)
        .saturating_sub(timings.ready_ms);

    Ok(Some((
        vm,
        BootOrigin::RestoredSnapshot {
            path: snap_path.to_path_buf(),
            load_ms,
            module_load_ms: timings.module_load_ms,
            from_cwasm_cache: timings.from_cwasm_cache,
            restore_ms: timings.ready_ms,
            residual_ms,
        },
    )))
}

/// Boot a VM from a cached `.ukram` live-RAM snapshot when available, or cold-boot
/// and populate the snapshot cache automatically (single-flight under advisory lock).
pub fn boot_or_restore(cfg: VmConfig, opts: SnapshotOptions) -> Result<(Vm, BootOrigin)> {
    if let Err(reason) = can_use_snapshot(&cfg, opts.enabled) {
        let t0 = Instant::now();
        let vm = Vm::boot(cfg).map_err(|e| anyhow!("failed to boot unkernel VM: {e:#}"))?;
        let from_cwasm_cache = vm.timings().from_cwasm_cache;
        return Ok((
            vm,
            BootOrigin::ColdBootDirect {
                boot_ms: t0.elapsed().as_millis() as u64,
                from_cwasm_cache,
                reason,
            },
        ));
    }

    let snap_path = snapshot_path_for(&cfg)?;

    // Fast path (lock-free read of existing snapshot).
    if let Some(hit) = try_restore_existing(&snap_path, &cfg, opts)? {
        return Ok(hit);
    }

    // Single-flight lock so parallel `cargo nextest` / `cargo test` invocations don't
    // stampede-boot N cold VMs simultaneously on first run.
    let _lock = acquire_snapshot_lock(&snap_path);

    // Re-check after acquiring lock: a sibling may have finished creating the snapshot.
    if let Some(hit) = try_restore_existing(&snap_path, &cfg, opts)? {
        return Ok(hit);
    }

    // First-time cold boot: print a concise progress note if artifacts aren't warmed yet.
    if !opts.verbose {
        eprintln!(
            "[cargo-unkernel] preparing base Linux VM snapshot (first run for {} / {} MiB)...",
            cfg.distro.as_deref().unwrap_or("none"),
            cfg.memory_mib
        );
    }

    let clean_cfg = make_clean_base_config(&cfg);
    let t_boot = Instant::now();
    let base_vm =
        Vm::boot(clean_cfg).map_err(|e| anyhow!("failed to boot base unkernel VM: {e:#}"))?;
    let boot_ms = t_boot.elapsed().as_millis() as u64;
    let from_cwasm_cache = base_vm.timings().from_cwasm_cache;

    let t_snap = Instant::now();
    let (saved, snapshot_bytes) = match base_vm.ram_snapshot() {
        Ok(snap) => match save_snapshot_atomic(&snap, &snap_path) {
            Ok(bytes) => (true, bytes),
            Err(err) => {
                if opts.verbose {
                    eprintln!(
                        "[cargo-unkernel] warning: snapshot cache save failed ({err:#}); continuing"
                    );
                }
                (false, 0)
            }
        },
        Err(err) => {
            if opts.verbose {
                eprintln!(
                    "[cargo-unkernel] warning: RAM snapshot capture failed ({err:#}); continuing"
                );
            }
            (false, 0)
        }
    };
    let snapshot_ms = t_snap.elapsed().as_millis() as u64;
    drop(_lock);

    // If Landlock sandboxing or hard VM timeout was requested, restore from the just-saved
    // snapshot with full `cfg` so Landlock / epoch ticker apply cleanly.
    if saved && (cfg.sandbox || cfg.require_sandbox || cfg.vm_timeout.is_some()) {
        base_vm.pause();
        base_vm.shutdown();
        let t_restore = Instant::now();
        let loaded = RamSnapshot::load_with_config(&snap_path, &cfg)
            .map_err(|e| anyhow!("failed to reload freshly saved RAM snapshot: {e:#}"))?;
        let vm = loaded
            .restore_with_options(RestoreOptions::default())
            .map_err(|e| anyhow!("failed to restore freshly saved RAM snapshot: {e:#}"))?;
        let mount_ms = t_restore.elapsed().as_millis() as u64;
        return Ok((
            vm,
            BootOrigin::ColdBootCreatedSnapshot {
                path: snap_path,
                boot_ms,
                from_cwasm_cache,
                snapshot_ms,
                mount_ms,
                snapshot_bytes,
                saved,
            },
        ));
    }

    if cfg.sandbox || cfg.require_sandbox || cfg.vm_timeout.is_some() {
        // Fallback when snapshot couldn't be saved but sandbox/timeout was requested.
        base_vm.pause();
        base_vm.shutdown();
        let t0 = Instant::now();
        let vm = Vm::boot(cfg).map_err(|e| anyhow!("failed to boot unkernel VM: {e:#}"))?;
        return Ok((
            vm,
            BootOrigin::ColdBootDirect {
                boot_ms: t0.elapsed().as_millis() as u64,
                from_cwasm_cache,
                reason: "snapshot save unavailable with sandbox/timeout",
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
            from_cwasm_cache,
            snapshot_ms,
            mount_ms,
            snapshot_bytes,
            saved,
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

    let _lock = acquire_snapshot_lock(&snap_path);

    if !rebuild_snapshot && snap_path.is_file() {
        if verify_snapshot_ownership(&snap_path).is_ok()
            && RamSnapshot::load_with_config(&snap_path, &clean_cfg).is_ok()
        {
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

/// Delete all cached `.ukram` snapshots and leftover `.ukram.tmp.*` files
/// (leaves `.ukram.lock` files intact so concurrent single-flight locks are not broken).
pub fn clean_snapshots(cache_dir: Option<&Path>) -> Result<(usize, u64)> {
    let dir = snapshot_cache_dir(cache_dir);
    if !dir.exists() {
        return Ok((0, 0));
    }
    let mut removed_count = 0usize;
    let mut removed_bytes = 0u64;
    for entry in fs::read_dir(&dir)
        .with_context(|| format!("failed to read snapshot cache dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_managed = name.ends_with(".ukram") || name.contains(".ukram.tmp.");
        if is_managed
            && let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            match fs::remove_file(&path) {
                Ok(()) => {}
                // A concurrent runner renamed or removed the file after it was listed.
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to remove snapshot {}", path.display()));
                }
            }
            if name.ends_with(".ukram") {
                removed_count += 1;
            }
            removed_bytes += meta.len();
        }
    }
    Ok((removed_count, removed_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_path_reflects_version_distro_memory_and_cpus() {
        let cfg = VmConfig {
            memory_mib: 256,
            cpus: 2,
            distro: Some("alpine".into()),
            ..VmConfig::default()
        };
        let p = snapshot_path_for(&cfg).unwrap();
        let name = p.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(SNAPSHOT_SCHEMA_VERSION), "name={name}");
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

    #[test]
    fn snapshot_disabled_with_custom_network_device() {
        let cfg = VmConfig {
            net_device: Some(unkernel_rs::NetDeviceFactory::new(|_| {
                unreachable!("snapshot eligibility must not start a network device")
            })),
            ..VmConfig::default()
        };
        assert!(can_use_snapshot(&cfg, true).is_err());
    }

    #[test]
    fn clean_snapshots_removes_ukram_and_tmp_but_preserves_lock_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = snapshot_cache_dir(Some(dir.path()));
        fs::create_dir_all(&snap_dir).unwrap();
        fs::write(snap_dir.join("test.ukram"), b"1234").unwrap();
        fs::write(snap_dir.join("test.ukram.tmp.123.456"), b"56789").unwrap();
        fs::write(snap_dir.join("test.ukram.lock"), b"").unwrap();
        fs::write(snap_dir.join("keep.txt"), b"keep").unwrap();

        let (count, bytes) = clean_snapshots(Some(dir.path())).unwrap();
        assert_eq!(count, 1);
        assert_eq!(bytes, 9);
        assert!(snap_dir.join("keep.txt").is_file());
        assert!(snap_dir.join("test.ukram.lock").is_file());
        assert!(!snap_dir.join("test.ukram.tmp.123.456").exists());
    }
}
