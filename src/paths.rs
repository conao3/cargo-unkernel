use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use unkernel_rs::MountSpec;

use crate::cli::MountMode;

/// Exact guest directories that must never be shadowed by host directory mounts.
const RESERVED_GUEST_EXACT: &[&str] = &[
    "/", "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/mnt", "/opt", "/proc", "/root",
    "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr", "/var",
];

/// Critical live Linux subtrees whose descendants must not be overlaid with host paths.
///
/// Notably allows `/tmp/<subpath>`, `/root/<subpath>`, `/var/home/<subpath>`,
/// `/var/tmp/<subpath>`, `/var/lib/jenkins/...`, and `/usr/src/<subpath>` so CI runners
/// and ostree systems (Fedora Silverblue) still mirror host paths cleanly.
const FORBIDDEN_GUEST_SUBTREES: &[&str] = &[
    "/bin/",
    "/boot/",
    "/dev/",
    "/etc/",
    "/lib/",
    "/lib64/",
    "/proc/",
    "/run/",
    "/sbin/",
    "/sys/",
    "/usr/bin/",
    "/usr/lib/",
    "/usr/lib64/",
    "/usr/sbin/",
    "/var/run/",
    "/var/log/",
];

/// Ground-truth paths optionally supplied by Cargo or the `cargo unkernel` wrapper.
#[derive(Debug, Clone, Default)]
pub struct PathHints {
    pub manifest_dir: Option<PathBuf>,
    pub workspace_root: Option<PathBuf>,
    pub target_dir: Option<PathBuf>,
    pub target_tmpdir: Option<PathBuf>,
    /// Logical `PWD` from the host environment (preserves symlinks such as macOS `/tmp`).
    pub logical_cwd: Option<PathBuf>,
}

/// Planned 9P2000.L mounts and path translations between host and guest.
#[derive(Debug, Clone)]
pub struct MountPlan {
    pub mounts: Vec<MountSpec>,
    pub guest_binary: String,
    pub guest_cwd: String,
    /// Diagnostic notes collected during planning (e.g. mirror fallback reasons).
    pub notes: Vec<String>,
    /// `(normalized_host_dir, guest_mount_path)` pairs sorted by descending host path depth.
    mappings: Vec<(PathBuf, String)>,
}

impl MountPlan {
    /// Translate a host path (e.g. `CARGO_MANIFEST_DIR`, `CARGO_BIN_EXE_*`, `CARGO_TARGET_TMPDIR`)
    /// into its corresponding guest POSIX path if it falls under any planned mount.
    ///
    /// Handles Windows `\\?\` verbatim prefixes and paths that do not yet exist on disk
    /// by canonicalizing the nearest existing ancestor.
    pub fn translate_host_path(&self, host_path: &Path) -> Option<String> {
        let stripped = strip_verbatim_prefix(host_path);
        let resolved = canonicalize_best_effort(&stripped);

        for (host_prefix, guest_prefix) in &self.mappings {
            if let Ok(rel) = resolved.strip_prefix(host_prefix) {
                return Some(join_guest_path(guest_prefix, rel));
            }
            if let Ok(rel) = stripped.strip_prefix(host_prefix) {
                return Some(join_guest_path(guest_prefix, rel));
            }
        }
        None
    }

    pub fn mappings(&self) -> &[(PathBuf, String)] {
        &self.mappings
    }
}

/// Strip Windows verbatim disk prefixes (`\\?\C:\foo` -> `C:\foo`) so `strip_prefix`
/// matches consistently whether a path came from `fs::canonicalize` or an env var.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path.to_path_buf()
}

/// Canonicalize `path` if it exists; otherwise canonicalize its nearest existing ancestor
/// and append the remaining suffix. Strips Windows `\\?\` prefixes.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return strip_verbatim_prefix(&c);
    }
    let mut missing_tail = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        missing_tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                cur = parent;
                if let Ok(c) = std::fs::canonicalize(cur) {
                    let mut out = strip_verbatim_prefix(&c);
                    for comp in missing_tail.into_iter().rev() {
                        out.push(comp);
                    }
                    return out;
                }
            }
            _ => break,
        }
    }
    strip_verbatim_prefix(path)
}

fn clean_logical_path(path: &Path) -> PathBuf {
    let stripped = strip_verbatim_prefix(path);
    let mut out = PathBuf::new();
    for comp in stripped.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn host_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map(|p| canonicalize_best_effort(&p))
}

pub fn is_dangerous_auto_mount(dir: &Path) -> bool {
    if dir.parent().is_none() {
        return true; // filesystem root `/` or `C:\`
    }
    if let Some(s) = dir.to_str() {
        let trimmed = s.trim_end_matches('/');
        if matches!(trimmed, "/tmp" | "/var/tmp" | "/private/tmp") {
            return true;
        }
    }
    if let Some(home) = host_home_dir()
        && (dir == home || home.starts_with(dir))
    {
        return true; // `$HOME` or an ancestor of `$HOME`
    }
    false
}

/// Discover the Cargo workspace root using Cargo's nearest-workspace rule,
/// stopping before `$HOME` / `/` so stray manifests never mount `$HOME`.
pub fn find_workspace_root(start: &Path) -> PathBuf {
    let start_clean = canonicalize_best_effort(start);
    let home = host_home_dir();
    let mut nearest_crate: Option<PathBuf> = None;

    for ancestor in start_clean.ancestors() {
        if ancestor.parent().is_none() {
            break;
        }
        if let Some(ref h) = home
            && (ancestor == h || h.starts_with(ancestor))
        {
            break;
        }
        let cargo_toml = ancestor.join("Cargo.toml");
        if cargo_toml.is_file() {
            if nearest_crate.is_none() {
                nearest_crate = Some(ancestor.to_path_buf());
            }
            if let Ok(contents) = std::fs::read_to_string(&cargo_toml)
                && has_workspace_section(&contents)
                && !workspace_excludes(&contents, ancestor, &start_clean)
            {
                // Cargo uses the nearest enclosing `[workspace]`.
                return ancestor.to_path_buf();
            }
        }
    }

    nearest_crate.unwrap_or(start_clean)
}

fn has_workspace_section(cargo_toml: &str) -> bool {
    cargo_toml.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "[workspace]"
            || trimmed.starts_with("[workspace.")
            || trimmed.starts_with("[workspace]")
    })
}

/// Lightweight check for whether `start` is listed under `[workspace] exclude = [...]`.
fn workspace_excludes(cargo_toml: &str, ws_dir: &Path, start: &Path) -> bool {
    let Ok(rel) = start.strip_prefix(ws_dir) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let rel_posix = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");

    let mut in_workspace = false;
    let mut in_exclude = false;
    for raw_line in cargo_toml.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_workspace = line == "[workspace]";
            in_exclude = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if line.starts_with("exclude") && line.contains('=') {
            in_exclude = true;
        }
        if in_exclude {
            for part in line.split('"').skip(1).step_by(2) {
                let pat = part.trim().trim_end_matches('/');
                if pat == rel_posix || rel_posix.starts_with(&format!("{pat}/")) {
                    return true;
                }
            }
            if line.contains(']') {
                in_exclude = false;
            }
        }
    }
    false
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
    if normalized.is_empty() || RESERVED_GUEST_EXACT.contains(&normalized) {
        return None;
    }
    if FORBIDDEN_GUEST_SUBTREES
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

    if let Some(target_dir) = target_dir_host {
        let target_canon = canonicalize_best_effort(target_dir);
        if binary_canon.starts_with(&target_canon) {
            return target_canon;
        }
    }

    // Heuristic when `build.target-dir` is configured without `CARGO_TARGET_DIR`:
    // climb out of Cargo's `deps/`, `examples/`, or `build/<crate>/<hash>/out/`
    // up to the `<profile>` directory (e.g. `.../aarch64-unknown-linux-musl/debug`).
    let Some(parent) = binary_canon.parent() else {
        return fallback;
    };
    if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
        if matches!(name, "deps" | "examples")
            && let Some(profile_dir) = parent.parent()
        {
            return profile_dir.to_path_buf();
        }
        if name == "out" {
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

/// If `logical_path` resolves to `canon_dir` (e.g. macOS `/tmp/proj` -> `/private/tmp/proj`
/// or a symlinked workspace), prefer `logical_path` for `guest_path` so compile-time
/// `env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_*")` match inside the guest.
fn logical_alias_for(canon_dir: &Path, logical_candidate: Option<&Path>) -> Option<PathBuf> {
    let cand = logical_candidate?;
    if !cand.is_absolute() {
        return None;
    }
    let cleaned = clean_logical_path(cand);
    if cleaned == canon_dir {
        return None;
    }
    if canonicalize_best_effort(&cleaned) == canon_dir {
        Some(cleaned)
    } else {
        // Walk ancestors of `cleaned` in case `cand` is a subdirectory of `canon_dir`.
        for anc in cleaned.ancestors().skip(1) {
            if canonicalize_best_effort(anc) == canon_dir {
                return Some(anc.to_path_buf());
            }
        }
        None
    }
}

fn validate_extra_mounts(extra_mounts: &[MountSpec]) -> Result<()> {
    for extra in extra_mounts {
        if !extra.host_path.exists() {
            bail!(
                "mount host directory does not exist: {}",
                extra.host_path.display()
            );
        }
        if !extra.host_path.is_dir() {
            bail!(
                "mount host path is not a directory: {}",
                extra.host_path.display()
            );
        }
    }
    Ok(())
}

/// Build the complete 9P mount plan for running `binary_host` from `cwd_host`.
pub fn plan_mounts(
    binary_host: &Path,
    cwd_host: &Path,
    hints: &PathHints,
    workspace_mode: MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Result<MountPlan> {
    validate_extra_mounts(extra_mounts)?;

    let binary_canon = strip_verbatim_prefix(
        &std::fs::canonicalize(binary_host)
            .with_context(|| format!("failed to resolve binary path {}", binary_host.display()))?,
    );
    let cwd_canon =
        strip_verbatim_prefix(&std::fs::canonicalize(cwd_host).with_context(|| {
            format!("failed to resolve working directory {}", cwd_host.display())
        })?);

    let workspace_root = if let Some(ws) = &hints.workspace_root {
        canonicalize_best_effort(ws)
    } else {
        let start = hints
            .manifest_dir
            .as_deref()
            .map(canonicalize_best_effort)
            .unwrap_or_else(|| cwd_canon.clone());
        find_workspace_root(&start)
    };

    if is_dangerous_auto_mount(&workspace_root) {
        bail!(
            "refusing to auto-mount {} as workspace root; run from inside a project directory or pass explicit --mount",
            workspace_root.display()
        );
    }

    let logical_ws = logical_alias_for(
        &workspace_root,
        hints
            .manifest_dir
            .as_deref()
            .or(hints.logical_cwd.as_deref()),
    );

    let mut mounts: Vec<MountSpec> = Vec::new();
    let mut mappings: Vec<(PathBuf, String)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // 1. Workspace / project root mount.
    let preferred_ws_for_guest = logical_ws.as_deref().unwrap_or(&workspace_root);
    let workspace_guest = if mirror_host_paths {
        match safe_mirror_guest_path(preferred_ws_for_guest) {
            Some(mirrored) => mirrored,
            None => {
                notes.push(format!(
                    "workspace path {} cannot be mirrored in guest; using /workspace (compile-time env!(\"CARGO_MANIFEST_DIR\") may not match)",
                    preferred_ws_for_guest.display()
                ));
                "/workspace".to_string()
            }
        }
    } else {
        "/workspace".to_string()
    };
    mounts.push(make_mount(
        workspace_root.clone(),
        workspace_guest.clone(),
        workspace_mode,
    ));
    mappings.push((workspace_root.clone(), workspace_guest.clone()));
    if let Some(ref alias) = logical_ws {
        mappings.push((alias.clone(), workspace_guest.clone()));
    }

    // 2. If host CWD is outside workspace_root, mount CWD separately (read-only if outside
    // workspace to avoid accidentally exposing unrelated directories read-write).
    let guest_cwd = if let Ok(rel) = cwd_canon.strip_prefix(&workspace_root) {
        join_guest_path(&workspace_guest, rel)
    } else if is_dangerous_auto_mount(&cwd_canon) {
        notes.push(format!(
            "host cwd {} is outside workspace and unsafe to auto-mount; using guest workspace root {}",
            cwd_canon.display(),
            workspace_guest
        ));
        workspace_guest.clone()
    } else {
        let cwd_mode = match workspace_mode {
            MountMode::Cow => MountMode::Cow,
            MountMode::Rw | MountMode::Ro => MountMode::Ro,
        };
        let cwd_guest = if mirror_host_paths {
            safe_mirror_guest_path(&cwd_canon)
                .filter(|g| !mounts.iter().any(|m| guest_paths_overlap(&m.guest_path, g)))
                .unwrap_or_else(|| "/run/cargo-unkernel/cwd".to_string())
        } else {
            "/run/cargo-unkernel/cwd".to_string()
        };
        mounts.push(make_mount(cwd_canon.clone(), cwd_guest.clone(), cwd_mode));
        mappings.push((cwd_canon.clone(), cwd_guest.clone()));
        cwd_guest
    };

    // 3. Ensure binary is reachable; reuse existing mount if binary is inside workspace/CWD,
    // otherwise mount the external target/binary root read-only.
    let mut external_bin_root: Option<PathBuf> = None;
    let guest_binary = if let Some(existing) = translate_in(&mappings, &binary_canon) {
        existing
    } else {
        let mut bin_root =
            infer_external_bin_mount_root(&binary_canon, hints.target_dir.as_deref());
        // If the inferred root (e.g. via `deps`/`examples` climb) widened to `$HOME`, `/`, or `/tmp`,
        // fall back to the binary's immediate parent and still refuse if that itself is dangerous.
        if is_dangerous_auto_mount(&bin_root)
            && let Some(parent) = binary_canon.parent()
        {
            bin_root = parent.to_path_buf();
        }
        if is_dangerous_auto_mount(&bin_root) {
            bail!(
                "refusing to auto-mount {} to execute {}; move the binary into a subdirectory or pass explicit --mount",
                bin_root.display(),
                binary_canon.display()
            );
        }
        let rel_bin = binary_canon.strip_prefix(&bin_root).with_context(|| {
            format!(
                "binary {} not under {}",
                binary_canon.display(),
                bin_root.display()
            )
        })?;
        let logical_bin_root = logical_alias_for(&bin_root, hints.target_dir.as_deref());
        let preferred_bin_for_guest = logical_bin_root.as_deref().unwrap_or(&bin_root);
        let bin_guest_dir = if mirror_host_paths {
            safe_mirror_guest_path(preferred_bin_for_guest)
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
        mappings.push((bin_root.clone(), bin_guest_dir.clone()));
        if let Some(ref alias) = logical_bin_root {
            mappings.push((alias.clone(), bin_guest_dir.clone()));
        }
        external_bin_root = Some(bin_root);
        join_guest_path(&bin_guest_dir, rel_bin)
    };

    // 4. Ensure `CARGO_TARGET_TMPDIR` (and `<external_target_dir>/<triple>/tmp` or `<target_dir>/tmp`
    // for compile-time `env!("CARGO_TARGET_TMPDIR")`) is writable if unmounted or under a read-only mount.
    let implicit_target_tmp = hints
        .target_dir
        .as_deref()
        .and_then(|td| {
            let td_canon = canonicalize_best_effort(td);
            if let Ok(rel) = binary_canon.strip_prefix(&td_canon)
                && let Some(Component::Normal(triple)) = rel.components().next()
            {
                let triple_tmp = td_canon.join(triple).join("tmp");
                if triple_tmp.is_dir() {
                    return Some(triple_tmp);
                }
            }
            let direct_tmp = td_canon.join("tmp");
            direct_tmp.is_dir().then_some(direct_tmp)
        })
        .or_else(|| {
            // Fallback when `build.target-dir` was set in `.cargo/config.toml` without `CARGO_TARGET_DIR`:
            // `external_bin_root` is `<target>/<triple>/<profile>`, so sibling `<target>/<triple>/tmp` is `parent/tmp`.
            external_bin_root
                .as_deref()
                .and_then(|r| r.parent())
                .map(|triple_dir| triple_dir.join("tmp"))
                .filter(|p| p.is_dir())
        });
    let tmpdir_candidate = hints
        .target_tmpdir
        .as_ref()
        .or(implicit_target_tmp.as_ref());

    if let Some(tmpdir_raw) = tmpdir_candidate {
        let tmpdir_canon = canonicalize_best_effort(tmpdir_raw);
        let needs_writable_mount = match mounts
            .iter()
            .find(|m| tmpdir_canon.starts_with(&m.host_path))
        {
            None => true,
            Some(existing) => existing.read_only,
        };
        if needs_writable_mount && !is_dangerous_auto_mount(&tmpdir_canon) {
            if workspace_mode == MountMode::Rw && !tmpdir_canon.exists() {
                let _ = std::fs::create_dir_all(&tmpdir_canon);
            }
            if tmpdir_canon.is_dir() {
                let tmp_mode = match workspace_mode {
                    MountMode::Rw => MountMode::Rw,
                    MountMode::Cow | MountMode::Ro => MountMode::Cow,
                };
                let tmp_guest = if mirror_host_paths {
                    safe_mirror_guest_path(&tmpdir_canon)
                        .filter(|g| {
                            !mounts.iter().any(|m| {
                                m.guest_path.trim_end_matches('/') == g.trim_end_matches('/')
                            })
                        })
                        .unwrap_or_else(|| "/run/cargo-unkernel/tmpdir".to_string())
                } else {
                    "/run/cargo-unkernel/tmpdir".to_string()
                };
                mounts.push(make_mount(
                    tmpdir_canon.clone(),
                    tmp_guest.clone(),
                    tmp_mode,
                ));
                mappings.push((tmpdir_canon, tmp_guest.clone()));
                let cleaned_raw = clean_logical_path(tmpdir_raw);
                if cleaned_raw.is_absolute() {
                    mappings.push((cleaned_raw, tmp_guest));
                }
            }
        }
    }

    // 5. Append explicit user `--mount` specs.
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
        let host_canon = canonicalize_best_effort(&extra.host_path);
        mounts.push(MountSpec {
            host_path: host_canon.clone(),
            guest_path: extra.guest_path.clone(),
            read_only: extra.read_only,
            copy_on_write: extra.copy_on_write,
        });
        mappings.push((host_canon, extra.guest_path.clone()));
    }

    sort_mappings(&mut mappings);

    Ok(MountPlan {
        mounts,
        guest_binary,
        guest_cwd,
        notes,
        mappings,
    })
}

/// Build a mount plan for `cargo-unkernel exec` (no target binary, just workspace + extras).
pub fn plan_exec_mounts(
    cwd_host: &Path,
    logical_cwd: Option<&Path>,
    workspace_mode: MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Result<MountPlan> {
    validate_extra_mounts(extra_mounts)?;

    let cwd_canon =
        strip_verbatim_prefix(&std::fs::canonicalize(cwd_host).with_context(|| {
            format!("failed to resolve working directory {}", cwd_host.display())
        })?);
    let workspace_root = find_workspace_root(&cwd_canon);

    if is_dangerous_auto_mount(&workspace_root) {
        bail!(
            "refusing to auto-mount {} in exec; run from inside a project directory or pass explicit --mount",
            workspace_root.display()
        );
    }

    let logical_ws = logical_alias_for(&workspace_root, logical_cwd);
    let mut mounts = Vec::new();
    let mut mappings = Vec::new();
    let mut notes = Vec::new();

    let preferred_ws_for_guest = logical_ws.as_deref().unwrap_or(&workspace_root);
    let workspace_guest = if mirror_host_paths {
        match safe_mirror_guest_path(preferred_ws_for_guest) {
            Some(mirrored) => mirrored,
            None => {
                notes.push(format!(
                    "workspace path {} cannot be mirrored in guest; using /workspace",
                    preferred_ws_for_guest.display()
                ));
                "/workspace".to_string()
            }
        }
    } else {
        "/workspace".to_string()
    };
    mounts.push(make_mount(
        workspace_root.clone(),
        workspace_guest.clone(),
        workspace_mode,
    ));
    mappings.push((workspace_root.clone(), workspace_guest.clone()));
    if let Some(ref alias) = logical_ws {
        mappings.push((alias.clone(), workspace_guest.clone()));
    }

    let guest_cwd = if let Ok(rel) = cwd_canon.strip_prefix(&workspace_root) {
        join_guest_path(&workspace_guest, rel)
    } else {
        workspace_guest
    };

    for extra in extra_mounts {
        let guest_norm = extra.guest_path.trim_end_matches('/');
        if mounts
            .iter()
            .any(|m| m.guest_path.trim_end_matches('/') == guest_norm)
        {
            bail!("duplicate guest mount path {:?}", extra.guest_path);
        }
        let host_canon = canonicalize_best_effort(&extra.host_path);
        mounts.push(MountSpec {
            host_path: host_canon.clone(),
            guest_path: extra.guest_path.clone(),
            read_only: extra.read_only,
            copy_on_write: extra.copy_on_write,
        });
        mappings.push((host_canon, extra.guest_path.clone()));
    }

    sort_mappings(&mut mappings);

    Ok(MountPlan {
        mounts,
        guest_binary: String::new(),
        guest_cwd,
        notes,
        mappings,
    })
}

fn sort_mappings(mappings: &mut [(PathBuf, String)]) {
    mappings.sort_by(|a, b| {
        b.0.components()
            .count()
            .cmp(&a.0.components().count())
            .then_with(|| b.0.as_os_str().len().cmp(&a.0.as_os_str().len()))
    });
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
    fn finds_nearest_enclosing_workspace_and_respects_exclude() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("monorepo");
        let inner = outer.join("nested-ws");
        let member = inner.join("crates/sub");
        let excluded = outer.join("examples/standalone");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::create_dir_all(&excluded).unwrap();

        std::fs::write(
            outer.join("Cargo.toml"),
            "[workspace]\nmembers = []\nexclude = [\"examples/standalone\"]\n",
        )
        .unwrap();
        std::fs::write(
            inner.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/sub\"]\n",
        )
        .unwrap();
        std::fs::write(member.join("Cargo.toml"), "[package]\nname = \"sub\"\n").unwrap();
        std::fs::write(
            excluded.join("Cargo.toml"),
            "[package]\nname = \"standalone\"\n",
        )
        .unwrap();

        assert_eq!(
            find_workspace_root(&member),
            canonicalize_best_effort(&inner)
        );
        assert_eq!(
            find_workspace_root(&excluded),
            canonicalize_best_effort(&excluded)
        );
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

        let hints = PathHints {
            manifest_dir: Some(ws.clone()),
            ..Default::default()
        };
        let plan = plan_mounts(&bin, &ws, &hints, MountMode::Cow, &[], false).unwrap();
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
    fn external_target_dir_and_tmpdir_mounts_both_ro_target_and_writable_tmpdir() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("app");
        let ext_target = dir.path().join("shared-target");
        let test_out = ext_target.join("aarch64-unknown-linux-musl/debug/build/app/hash/out");
        let bin_dir = ext_target.join("aarch64-unknown-linux-musl/debug");
        let tmpdir = ext_target.join("tmp/app-test");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&test_out).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        let test_bin = test_out.join("integration-hash");
        let app_bin = bin_dir.join("app");
        std::fs::write(&test_bin, b"dummy").unwrap();
        std::fs::write(&app_bin, b"dummy").unwrap();

        let hints = PathHints {
            manifest_dir: Some(ws.clone()),
            target_dir: Some(ext_target.clone()),
            target_tmpdir: Some(tmpdir.clone()),
            ..Default::default()
        };
        let plan = plan_mounts(&test_bin, &ws, &hints, MountMode::Rw, &[], false).unwrap();
        assert_eq!(plan.mounts.len(), 3);
        assert!(!plan.mounts[0].read_only);
        assert!(plan.mounts[1].read_only);
        assert!(!plan.mounts[2].read_only);
        assert_eq!(
            plan.translate_host_path(&app_bin).as_deref(),
            Some("/run/cargo-unkernel/bin/aarch64-unknown-linux-musl/debug/app")
        );
        assert_eq!(
            plan.translate_host_path(&tmpdir).as_deref(),
            Some("/run/cargo-unkernel/tmpdir")
        );
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Users\alice\proj")),
            PathBuf::from(r"C:\Users\alice\proj")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new("/home/alice/proj")),
            PathBuf::from("/home/alice/proj")
        );
    }

    #[test]
    fn reserved_guest_roots_and_ci_paths_behave_properly() {
        assert_eq!(safe_mirror_guest_path(Path::new("/")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/etc")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/etc/foo")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/tmp")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/root")), None);
        assert_eq!(safe_mirror_guest_path(Path::new("/var")), None);
        assert_eq!(
            safe_mirror_guest_path(Path::new("/tmp/my-crate")),
            Some("/tmp/my-crate".to_string())
        );
        assert_eq!(
            safe_mirror_guest_path(Path::new("/root/project")),
            Some("/root/project".to_string())
        );
        assert_eq!(
            safe_mirror_guest_path(Path::new("/var/home/alice/proj")),
            Some("/var/home/alice/proj".to_string())
        );
        assert_eq!(
            safe_mirror_guest_path(Path::new("/usr/src/app")),
            Some("/usr/src/app".to_string())
        );
    }

    #[test]
    fn missing_extra_mount_host_dir_fails_before_boot() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("app");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        let bin = ws.join("app");
        std::fs::write(&bin, b"dummy").unwrap();
        let bad_mount = MountSpec::parse("/definitely-does-not-exist-xyz:/extra:ro").unwrap();
        let err = plan_mounts(
            &bin,
            &ws,
            &PathHints::default(),
            MountMode::Rw,
            &[bad_mount],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("does not exist"), "err={err}");
    }
}
