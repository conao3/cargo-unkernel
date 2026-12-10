use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use unkernel_rs::MountSpec;

use crate::cli::MountMode;

/// Guest paths that must not be shadowed by host directory mounts.
const RESERVED_GUEST_ROOTS: &[&str] = &[
    "/", "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/mnt", "/opt", "/proc", "/root",
    "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr", "/var",
];

/// Planned 9P2000.L mounts and path translations between host and guest.
#[derive(Debug, Clone)]
pub struct MountPlan {
    pub mounts: Vec<MountSpec>,
    pub guest_binary: String,
    pub guest_cwd: String,
    /// `(canonical_host_dir, guest_mount_path)` pairs sorted by descending host path depth.
    mappings: Vec<(PathBuf, String)>,
}

impl MountPlan {
    /// Translate a host path (e.g. `CARGO_MANIFEST_DIR`, `CARGO_BIN_EXE_*`) into its
    /// corresponding guest POSIX path if it falls under any planned mount.
    pub fn translate_host_path(&self, host_path: &Path) -> Option<String> {
        let resolved = std::fs::canonicalize(host_path).unwrap_or_else(|_| host_path.to_path_buf());
        for (host_prefix, guest_prefix) in &self.mappings {
            if let Ok(rel) = resolved.strip_prefix(host_prefix) {
                return Some(join_guest_path(guest_prefix, rel));
            }
            if let Ok(rel) = host_path.strip_prefix(host_prefix) {
                return Some(join_guest_path(guest_prefix, rel));
            }
        }
        None
    }

    pub fn mappings(&self) -> &[(PathBuf, String)] {
        &self.mappings
    }
}

/// Discover the Cargo workspace root (outermost ancestor with `[workspace]`,
/// else nearest ancestor with `Cargo.toml`, else `fallback`).
pub fn find_workspace_root(start: &Path) -> PathBuf {
    let mut nearest_crate: Option<PathBuf> = None;
    let mut workspace_root: Option<PathBuf> = None;

    for ancestor in start.ancestors() {
        let cargo_toml = ancestor.join("Cargo.toml");
        if cargo_toml.is_file() {
            if nearest_crate.is_none() {
                nearest_crate = Some(ancestor.to_path_buf());
            }
            if let Ok(contents) = std::fs::read_to_string(&cargo_toml)
                && has_workspace_section(&contents)
            {
                workspace_root = Some(ancestor.to_path_buf());
            }
        }
    }

    workspace_root
        .or(nearest_crate)
        .unwrap_or_else(|| start.to_path_buf())
}

fn has_workspace_section(cargo_toml: &str) -> bool {
    cargo_toml.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[workspace]"
            || trimmed.starts_with("[workspace.")
            || trimmed.starts_with("[workspace]")
    })
}

/// Check whether a host path can be safely mounted at the identical POSIX path inside Linux.
///
/// Mirroring Unix paths (e.g. `/home/alice/project` -> `/home/alice/project`) allows
/// compile-time macros like `env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_...")`
/// to work inside the guest without modification.
pub fn safe_mirror_guest_path(host_dir: &Path) -> Option<String> {
    let s = host_dir.to_str()?;
    if !s.starts_with('/') || s == "/" || s.contains('\0') {
        return None;
    }
    let normalized = s.trim_end_matches('/');
    if normalized.is_empty() {
        return None;
    }
    // Never mount directly over a reserved root itself.
    if RESERVED_GUEST_ROOTS.contains(&normalized) {
        return None;
    }
    // Allow subdirectories under `/tmp/<subdir>` (e.g. temp test crates),
    // but forbid mounting inside critical system directories.
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "/bin/", "/boot/", "/dev/", "/etc/", "/lib/", "/lib64/", "/proc/", "/root/", "/run/",
        "/sbin/", "/sys/", "/usr/", "/var/",
    ];
    if FORBIDDEN_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return None;
    }
    Some(normalized.to_string())
}

fn join_guest_path(guest_base: &str, rel: &Path) -> String {
    let base = guest_base.trim_end_matches('/');
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    if parts.is_empty() {
        if base.is_empty() {
            "/".to_string()
        } else {
            base.to_string()
        }
    } else {
        format!("{base}/{}", parts.join("/"))
    }
}

fn make_mount(host_path: PathBuf, guest_path: String, mode: MountMode) -> MountSpec {
    MountSpec {
        host_path,
        guest_path,
        read_only: mode == MountMode::Ro,
        copy_on_write: mode == MountMode::Cow,
    }
}

fn guest_paths_overlap(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('/');
    let b = b.trim_end_matches('/');
    a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

fn infer_external_bin_mount_root(binary_canon: &Path, target_dir_host: Option<&Path>) -> PathBuf {
    let fallback = binary_canon.parent().unwrap_or(binary_canon).to_path_buf();

    // If `CARGO_TARGET_DIR` is set and contains the binary, mount the profile dir
    // (or `CARGO_TARGET_DIR` itself) so sibling `CARGO_BIN_EXE_*` binaries and
    // Cargo `deps/` / `build/.../out/` artifacts are all visible in one :ro mount.
    if let Some(target_dir) = target_dir_host
        && let Ok(target_canon) = std::fs::canonicalize(target_dir)
        && binary_canon.starts_with(&target_canon)
    {
        return target_canon;
    }

    // Heuristic when `build.target-dir` is configured without `CARGO_TARGET_DIR`:
    // climb out of Cargo's `deps/`, `examples/`, or `build/<crate>/<hash>/out/`
    // up to the `<profile>` directory (e.g. `.../aarch64-unknown-linux-musl/debug`).
    let parent = match binary_canon.parent() {
        Some(p) => p,
        None => return fallback,
    };
    if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
        if matches!(name, "deps" | "examples")
            && let Some(profile_dir) = parent.parent()
        {
            return profile_dir.to_path_buf();
        }
        if name == "out" {
            // `.../<profile>/build/<pkg>/<hash>/out/<bin>` -> climb 4 levels to `<profile>`.
            let mut cur = parent;
            for _ in 0..3 {
                match cur.parent() {
                    Some(p) => cur = p,
                    None => return fallback,
                }
            }
            if cur.file_name().and_then(|n| n.to_str()) == Some("build")
                && let Some(profile_dir) = cur.parent()
            {
                return profile_dir.to_path_buf();
            }
        }
    }

    fallback
}

/// Build the complete 9P mount plan for running `binary_host` from `cwd_host`.
pub fn plan_mounts(
    binary_host: &Path,
    cwd_host: &Path,
    manifest_dir_host: Option<&Path>,
    target_dir_host: Option<&Path>,
    workspace_mode: MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Result<MountPlan> {
    let binary_canon = std::fs::canonicalize(binary_host)
        .with_context(|| format!("failed to resolve binary path {}", binary_host.display()))?;
    let cwd_canon = std::fs::canonicalize(cwd_host)
        .with_context(|| format!("failed to resolve working directory {}", cwd_host.display()))?;
    let manifest_canon = manifest_dir_host.and_then(|p| std::fs::canonicalize(p).ok());

    let start_dir = manifest_canon.as_deref().unwrap_or(cwd_canon.as_path());
    let workspace_root = find_workspace_root(start_dir);

    let mut mounts: Vec<MountSpec> = Vec::new();
    let mut mappings: Vec<(PathBuf, String)> = Vec::new();

    // 1. Workspace / project root mount.
    let workspace_guest = if mirror_host_paths {
        safe_mirror_guest_path(&workspace_root).unwrap_or_else(|| "/workspace".to_string())
    } else {
        "/workspace".to_string()
    };
    mounts.push(make_mount(
        workspace_root.clone(),
        workspace_guest.clone(),
        workspace_mode,
    ));
    mappings.push((workspace_root.clone(), workspace_guest));

    // 2. If host CWD is outside workspace_root, mount CWD separately.
    let guest_cwd = if let Ok(rel) = cwd_canon.strip_prefix(&workspace_root) {
        join_guest_path(&mappings[0].1, rel)
    } else {
        let cwd_guest = if mirror_host_paths {
            safe_mirror_guest_path(&cwd_canon)
                .filter(|g| !mounts.iter().any(|m| guest_paths_overlap(&m.guest_path, g)))
                .unwrap_or_else(|| "/run/cargo-unkernel/cwd".to_string())
        } else {
            "/run/cargo-unkernel/cwd".to_string()
        };
        mounts.push(make_mount(
            cwd_canon.clone(),
            cwd_guest.clone(),
            workspace_mode,
        ));
        mappings.push((cwd_canon.clone(), cwd_guest.clone()));
        cwd_guest
    };

    // 3. Ensure binary is reachable; reuse existing mount if binary is inside workspace/CWD,
    // otherwise mount the target/binary root read-only.
    let guest_binary = if let Some(existing) = translate_in(&mappings, &binary_canon) {
        existing
    } else {
        let bin_root = infer_external_bin_mount_root(&binary_canon, target_dir_host);
        let rel_bin = binary_canon.strip_prefix(&bin_root).with_context(|| {
            format!(
                "binary {} not under {}",
                binary_canon.display(),
                bin_root.display()
            )
        })?;
        let bin_guest_dir = if mirror_host_paths {
            safe_mirror_guest_path(&bin_root)
                .filter(|g| !mounts.iter().any(|m| guest_paths_overlap(&m.guest_path, g)))
                .unwrap_or_else(|| "/run/cargo-unkernel/bin".to_string())
        } else {
            "/run/cargo-unkernel/bin".to_string()
        };
        mounts.push(make_mount(
            bin_root.clone(),
            bin_guest_dir.clone(),
            MountMode::Ro,
        ));
        mappings.push((bin_root, bin_guest_dir.clone()));
        join_guest_path(&bin_guest_dir, rel_bin)
    };

    // 4. Append explicit user `--mount` specs.
    for extra in extra_mounts {
        let guest_norm = extra.guest_path.trim_end_matches('/');
        if mounts
            .iter()
            .any(|m| m.guest_path.trim_end_matches('/') == guest_norm)
        {
            bail!(
                "duplicate guest mount path {:?} (conflicts with automatic mount)",
                extra.guest_path
            );
        }
        let host_canon =
            std::fs::canonicalize(&extra.host_path).unwrap_or_else(|_| extra.host_path.clone());
        mounts.push(extra.clone());
        mappings.push((host_canon, extra.guest_path.clone()));
    }

    // Longest host path first so nested mounts resolve to the most specific mapping.
    mappings.sort_by(|a, b| {
        b.0.components()
            .count()
            .cmp(&a.0.components().count())
            .then_with(|| b.0.as_os_str().len().cmp(&a.0.as_os_str().len()))
    });

    Ok(MountPlan {
        mounts,
        guest_binary,
        guest_cwd,
        mappings,
    })
}

/// Build a mount plan for `cargo-unkernel exec` (no target binary, just workspace + cwd + extras).
pub fn plan_exec_mounts(
    cwd_host: &Path,
    workspace_mode: MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Result<MountPlan> {
    let cwd_canon = std::fs::canonicalize(cwd_host)
        .with_context(|| format!("failed to resolve working directory {}", cwd_host.display()))?;
    let workspace_root = find_workspace_root(&cwd_canon);

    let mut mounts = Vec::new();
    let mut mappings = Vec::new();

    let workspace_guest = if mirror_host_paths {
        safe_mirror_guest_path(&workspace_root).unwrap_or_else(|| "/workspace".to_string())
    } else {
        "/workspace".to_string()
    };
    mounts.push(make_mount(
        workspace_root.clone(),
        workspace_guest.clone(),
        workspace_mode,
    ));
    mappings.push((workspace_root.clone(), workspace_guest));

    let guest_cwd = if let Ok(rel) = cwd_canon.strip_prefix(&workspace_root) {
        join_guest_path(&mappings[0].1, rel)
    } else {
        mappings[0].1.clone()
    };

    for extra in extra_mounts {
        let guest_norm = extra.guest_path.trim_end_matches('/');
        if mounts
            .iter()
            .any(|m| m.guest_path.trim_end_matches('/') == guest_norm)
        {
            bail!("duplicate guest mount path {:?}", extra.guest_path);
        }
        let host_canon =
            std::fs::canonicalize(&extra.host_path).unwrap_or_else(|_| extra.host_path.clone());
        mounts.push(extra.clone());
        mappings.push((host_canon, extra.guest_path.clone()));
    }

    mappings.sort_by(|a, b| {
        b.0.components()
            .count()
            .cmp(&a.0.components().count())
            .then_with(|| b.0.as_os_str().len().cmp(&a.0.as_os_str().len()))
    });

    Ok(MountPlan {
        mounts,
        guest_binary: String::new(),
        guest_cwd,
        mappings,
    })
}

fn translate_in(mappings: &[(PathBuf, String)], host_path: &Path) -> Option<String> {
    for (host_prefix, guest_prefix) in mappings {
        if let Ok(rel) = host_path.strip_prefix(host_prefix) {
            return Some(join_guest_path(guest_prefix, rel));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_outer_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("my-ws");
        let member = ws.join("crates").join("sub");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/sub\"]\n",
        )
        .unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"sub\"\n").unwrap();

        assert_eq!(find_workspace_root(&member), ws);
    }

    #[test]
    fn binary_inside_workspace_uses_single_mount() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("app");
        let bin_dir = ws.join("target/aarch64-unknown-linux-musl/debug");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        let bin = bin_dir.join("app");
        std::fs::write(&bin, b"dummy").unwrap();

        let plan = plan_mounts(&bin, &ws, Some(&ws), None, MountMode::Cow, &[], false).unwrap();
        assert_eq!(plan.mounts.len(), 1);
        assert!(plan.mounts[0].copy_on_write);
        assert_eq!(plan.mounts[0].guest_path, "/workspace");
        assert_eq!(plan.guest_cwd, "/workspace");
        assert_eq!(
            plan.guest_binary,
            "/workspace/target/aarch64-unknown-linux-musl/debug/app"
        );
    }

    #[test]
    fn binary_outside_workspace_gets_readonly_mount() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("app");
        let ext_target = dir.path().join("shared-target");
        let test_out = ext_target.join("aarch64-unknown-linux-musl/debug/build/app/hash/out");
        let bin_dir = ext_target.join("aarch64-unknown-linux-musl/debug");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&test_out).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        let test_bin = test_out.join("integration-hash");
        let app_bin = bin_dir.join("app");
        std::fs::write(&test_bin, b"dummy").unwrap();
        std::fs::write(&app_bin, b"dummy").unwrap();

        let plan = plan_mounts(
            &test_bin,
            &ws,
            Some(&ws),
            Some(&ext_target),
            MountMode::Rw,
            &[],
            false,
        )
        .unwrap();
        assert_eq!(plan.mounts.len(), 2);
        assert!(!plan.mounts[0].read_only);
        assert!(plan.mounts[1].read_only);
        assert_eq!(
            plan.guest_binary,
            "/run/cargo-unkernel/bin/aarch64-unknown-linux-musl/debug/build/app/hash/out/integration-hash"
        );
        assert_eq!(
            plan.translate_host_path(&app_bin).as_deref(),
            Some("/run/cargo-unkernel/bin/aarch64-unknown-linux-musl/debug/app")
        );
    }

    #[test]
    fn reserved_guest_roots_are_not_mirrored() {
        assert_eq!(safe_mirror_guest_path(Path::new("/")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/etc")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/etc/foo")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/tmp")), None);
        assert_eq!(
            safe_mirror_guest_path(Path::new("/tmp/my-crate")),
            Some("/tmp/my-crate".to_string())
        );
        assert_eq!(
            safe_mirror_guest_path(Path::new("/home/alice/proj")),
            Some("/home/alice/proj".to_string())
        );
    }
}
