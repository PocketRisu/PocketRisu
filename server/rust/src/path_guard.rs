//! Path confinement, identifier validation, filesystem helpers, and
//! symlink/traversal guards shared across backup, inlay, migration, and model-job routes.

use serde_json::Value;
use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Component, Path, PathBuf};

pub const MANAGED_ROOT_SEGMENTS: &[&str] = &[
    "server",
    "dist",
    "scripts",
    "bin",
    "node_modules",
    ".update-tmp",
    "save",
];

#[cfg(not(windows))]
const POSIX_TEMP_ROOTS: &[&str] = &[
    "/var/folders",
    "/private/var/folders",
    "/var/tmp",
    "/private/var/tmp",
    "/tmp",
    "/private/tmp",
];

#[cfg(not(windows))]
const POSIX_RESTRICTED_SYSTEM_DIRS: &[&str] = &[
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/bin",
    "/sbin",
    "/usr",
    "/lib",
    "/lib64",
    "/boot",
    "/root",
    "/var",
    "/System",
    "/Library",
    "/Applications",
    "/private/etc",
    "/private/var",
];

/// Validate an identifier (e.g. model job id) matches `[A-Za-z0-9_-]+` with
/// bounded length and no path separators or traversal characters.
pub fn is_safe_identifier(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// True when `raw` contains ASCII/Unicode control characters (including NUL, CR, LF)
/// or any `..` path segment.
pub fn has_unsafe_path_chars(raw: &str) -> bool {
    raw.chars().any(|c| c.is_control()) || raw.split(['/', '\\']).any(|seg| seg == "..")
}

/// Strip Windows verbatim prefixes (`\\?\` or `\\?\UNC\`) produced by
/// `std::fs::canonicalize` so path boundary checks match normal paths.
pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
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
    }
    path
}

fn contains_nul(path: &Path) -> bool {
    path.as_os_str().to_string_lossy().contains('\0')
}

fn is_empty_path(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

/// Lexically collapse `.` and `..` components without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let stripped = strip_windows_verbatim(path.to_path_buf());
    let mut out = PathBuf::new();
    for comp in stripped.components() {
        match comp {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !stripped.is_absolute() {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            _ => out.push(comp),
        }
    }
    out
}

/// Lexically normalize `target` against `base` (collapsing `.` and `..` without
/// touching the filesystem or popping past a root/drive prefix).
pub fn lexical_resolve(base: &Path, target: &Path) -> PathBuf {
    let base_stripped = strip_windows_verbatim(base.to_path_buf());
    let target_stripped = strip_windows_verbatim(target.to_path_buf());

    let mut stack: Vec<Component<'_>> = Vec::new();
    let has_root_or_prefix = target_stripped
        .components()
        .next()
        .is_some_and(|c| matches!(c, Component::Prefix(_) | Component::RootDir));

    if !target_stripped.is_absolute() && !has_root_or_prefix {
        for comp in base_stripped.components() {
            push_lexical_component(&mut stack, comp);
        }
    } else if matches!(target_stripped.components().next(), Some(Component::RootDir)) {
        // Root-relative path on Windows (`\foo`): preserve drive prefix from base if present.
        if let Some(first @ Component::Prefix(_)) = base_stripped.components().next() {
            stack.push(first);
        }
    }

    for comp in target_stripped.components() {
        push_lexical_component(&mut stack, comp);
    }

    if stack.is_empty() {
        return PathBuf::from(".");
    }
    let mut out = PathBuf::new();
    for comp in stack {
        out.push(comp.as_os_str());
    }
    out
}

fn push_lexical_component<'a>(stack: &mut Vec<Component<'a>>, comp: Component<'a>) {
    match comp {
        Component::Prefix(_) => {
            stack.clear();
            stack.push(comp);
        }
        Component::RootDir => {
            if !matches!(stack.last(), Some(Component::Prefix(_))) {
                stack.clear();
            }
            stack.push(comp);
        }
        Component::CurDir => {}
        Component::ParentDir => match stack.last() {
            Some(Component::Normal(_)) => {
                stack.pop();
            }
            Some(Component::Prefix(_) | Component::RootDir) => {}
            Some(Component::ParentDir) | None => {
                stack.push(Component::ParentDir);
            }
            Some(Component::CurDir) => {}
        },
        Component::Normal(_) => {
            stack.push(comp);
        }
    }
}

/// Resolve the deepest existing ancestor via `canonicalize` (resolving symlinks
/// and Windows junctions), then re-append any non-existent trailing segments.
pub fn resolve_real_ancestor_path(target: &Path) -> std::io::Result<PathBuf> {
    if is_empty_path(target) || contains_nul(target) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid path",
        ));
    }
    let cwd = std::env::current_dir()?;
    let mut cur = lexical_resolve(&cwd, target);
    let mut tail: Vec<OsString> = Vec::new();
    let mut symlink_hops = 0usize;

    loop {
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if let Ok(canon) = std::fs::canonicalize(&cur) {
                        cur = strip_windows_verbatim(canon);
                        break;
                    }
                    // Broken symlink: resolve the link target rather than treating it as missing.
                    if symlink_hops >= 64 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "too many symlink hops",
                        ));
                    }
                    symlink_hops += 1;
                    let link_target = std::fs::read_link(&cur)?;
                    let parent = cur.parent().unwrap_or_else(|| Path::new(""));
                    // Canonicalize parent first so a relative broken symlink (e.g. `../missing`)
                    // inside a symlinked ancestor resolves relative to the real parent directory
                    // rather than collapsing lexically back inside an allowed root.
                    let resolved_parent = if parent.as_os_str().is_empty() {
                        parent.to_path_buf()
                    } else {
                        std::fs::canonicalize(parent)
                            .map(strip_windows_verbatim)
                            .unwrap_or_else(|_| parent.to_path_buf())
                    };
                    cur = lexical_resolve(&resolved_parent, &link_target);
                    continue;
                }
                let canon = std::fs::canonicalize(&cur)?;
                cur = strip_windows_verbatim(canon);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
                    break;
                };
                let Some(parent) = cur.parent() else {
                    break;
                };
                if parent == cur {
                    break;
                }
                tail.push(name);
                cur = parent.to_path_buf();
            }
            Err(err) => return Err(err),
        }
    }

    for seg in tail.into_iter().rev() {
        cur.push(seg);
    }
    Ok(cur)
}

fn resolve_real_ancestor_best_effort(path: &Path) -> PathBuf {
    resolve_real_ancestor_path(path).unwrap_or_else(|_| normalize_lexical(path))
}

fn normalized_components(path: &Path) -> Option<Vec<OsString>> {
    if is_empty_path(path) || contains_nul(path) {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let resolved = lexical_resolve(&cwd, path);
    let mut out = Vec::new();
    for comp in resolved.components() {
        let s = comp.as_os_str();
        #[cfg(windows)]
        {
            out.push(OsString::from(s.to_string_lossy().to_lowercase()));
        }
        #[cfg(not(windows))]
        {
            out.push(s.to_os_string());
        }
    }
    Some(out)
}

pub fn paths_equal(a: &Path, b: &Path) -> bool {
    match (normalized_components(a), normalized_components(b)) {
        (Some(ca), Some(cb)) => ca == cb,
        _ => false,
    }
}

pub fn same_real_path(a: &Path, b: &Path) -> bool {
    paths_equal(
        &resolve_real_ancestor_best_effort(a),
        &resolve_real_ancestor_best_effort(b),
    )
}

/// Component-level path containment check mirroring Node `hasPathBoundary`.
pub fn has_path_boundary(root: &Path, target: &Path, allow_equal: bool) -> bool {
    let Some(root_comps) = normalized_components(root) else {
        return false;
    };
    let Some(target_comps) = normalized_components(target) else {
        return false;
    };
    if target_comps.len() < root_comps.len() {
        return false;
    }
    if target_comps[..root_comps.len()] != root_comps[..] {
        return false;
    }
    if target_comps.len() == root_comps.len() {
        return allow_equal;
    }
    true
}

/// True when `a` and `b` refer to the same directory or one is an ancestor of
/// the other (after resolving real ancestors to defeat symlink/.. aliases).
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ra = resolve_real_ancestor_best_effort(a);
    let rb = resolve_real_ancestor_best_effort(b);
    has_path_boundary(&ra, &rb, true) || has_path_boundary(&rb, &ra, true)
}

/// Check that `target_path` is strictly inside (or equal to when `allow_equal`)
/// `root_dir`, both lexically and after realpath/junction resolution.
pub fn is_path_inside_dir(
    root_dir: &Path,
    target_path: &Path,
    allow_equal: bool,
    check_realpath: bool,
) -> bool {
    if is_empty_path(root_dir)
        || contains_nul(root_dir)
        || is_empty_path(target_path)
        || contains_nul(target_path)
    {
        return false;
    }
    if !has_path_boundary(root_dir, target_path, allow_equal) {
        return false;
    }
    if check_realpath {
        let Ok(real_root) = resolve_real_ancestor_path(root_dir) else {
            return false;
        };
        let Ok(real_target) = resolve_real_ancestor_path(target_path) else {
            return false;
        };
        if !has_path_boundary(&real_root, &real_target, allow_equal) {
            return false;
        }
    }
    true
}

/// Join a single filename/segment onto `root_dir` and verify it stays strictly
/// inside `root_dir` (lexically and after symlink/junction resolution).
pub fn resolve_path_inside_dir(root_dir: &Path, segment: &str) -> Result<PathBuf, &'static str> {
    if is_empty_path(root_dir) || contains_nul(root_dir) {
        return Err("Invalid root directory");
    }
    if segment.is_empty()
        || segment.contains('\0')
        || segment.contains('/')
        || segment.contains('\\')
        || segment == "."
        || segment == ".."
        || segment.contains("..")
        || has_unsafe_path_chars(segment)
    {
        return Err("Invalid path segment");
    }
    let cwd = std::env::current_dir().map_err(|_| "Invalid working directory")?;
    let resolved_root = lexical_resolve(&cwd, root_dir);
    let candidate = lexical_resolve(&resolved_root, Path::new(segment));
    if !is_path_inside_dir(&resolved_root, &candidate, false, true) {
        return Err("Path escapes allowed directory");
    }
    Ok(candidate)
}

/// Reject filesystem roots (`/`, `C:\`) and OS system directories, while
/// permitting subdirectories inside standard OS temp roots (e.g. macOS
/// `/var/folders/...`, `/private/var/folders/...`, `/tmp/...`, `/var/tmp/...`).
pub fn is_restricted_system_dir(abs_path: &Path) -> bool {
    if is_empty_path(abs_path) || contains_nul(abs_path) {
        return true;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return true;
    };
    let lexical = lexical_resolve(&cwd, abs_path);
    let mut candidates = vec![lexical];
    if let Ok(real) = resolve_real_ancestor_path(abs_path) {
        candidates.push(real);
    }

    for candidate in candidates {
        if candidate.parent().is_none() {
            return true;
        }
        #[cfg(windows)]
        {
            let win_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
            let pf86 = std::env::var("ProgramFiles(x86)")
                .unwrap_or_else(|_| r"C:\Program Files (x86)".into());
            let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
            for blocked_str in [win_root, pf, pf86, pd] {
                let blocked = Path::new(&blocked_str);
                if has_path_boundary(blocked, &candidate, true) {
                    return true;
                }
                if let Ok(real_blocked) = resolve_real_ancestor_path(blocked) {
                    if has_path_boundary(&real_blocked, &candidate, true) {
                        return true;
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            // Temp roots themselves are blocked, but subdirectories inside them
            // (such as macOS /private/var/folders/... or /tmp/...) are allowed.
            let mut in_temp_subdir = false;
            for temp_root in POSIX_TEMP_ROOTS {
                let tr = Path::new(temp_root);
                if paths_equal(tr, &candidate) {
                    return true;
                }
                if has_path_boundary(tr, &candidate, false) {
                    in_temp_subdir = true;
                    break;
                }
            }
            if in_temp_subdir {
                continue;
            }
            for blocked_str in POSIX_RESTRICTED_SYSTEM_DIRS {
                let blocked = Path::new(blocked_str);
                if has_path_boundary(blocked, &candidate, true) {
                    return true;
                }
                if let Ok(real_blocked) = resolve_real_ancestor_path(blocked) {
                    if has_path_boundary(&real_blocked, &candidate, true) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn check_managed_pair(root: &Path, target: &Path) -> bool {
    if paths_equal(root, target) {
        return true;
    }
    if !has_path_boundary(root, target, false) {
        return false;
    }
    let Some(root_comps) = normalized_components(root) else {
        return false;
    };
    let Some(target_comps) = normalized_components(target) else {
        return false;
    };
    let Some(first) = target_comps.get(root_comps.len()) else {
        return true;
    };
    let lower = first.to_string_lossy().to_lowercase();
    MANAGED_ROOT_SEGMENTS.contains(&lower.as_str())
}

pub fn is_managed_backup_path(
    abs_path: &Path,
    server_root: &Path,
    save_dir: Option<&Path>,
) -> bool {
    let Ok(cwd) = std::env::current_dir() else {
        return true;
    };
    let lex_root = lexical_resolve(&cwd, server_root);
    let lex_target = lexical_resolve(&cwd, abs_path);
    if check_managed_pair(&lex_root, &lex_target) {
        return true;
    }
    if let (Ok(real_root), Ok(real_target)) = (
        resolve_real_ancestor_path(&lex_root),
        resolve_real_ancestor_path(&lex_target),
    ) {
        if check_managed_pair(&real_root, &real_target) {
            return true;
        }
    }
    if let Some(sd) = save_dir {
        if has_path_boundary(sd, &lex_target, true) || is_path_inside_dir(sd, &lex_target, true, true)
        {
            return true;
        }
    }
    false
}

/// Allows exact `default_inlay_dir` (`save/inlays`), while still rejecting the
/// app root, managed app folders, `save/` itself, and any other `save/*` path.
pub fn is_managed_inlay_path(
    server_root: &Path,
    target: &Path,
    default_inlay_dir: &Path,
    save_dir: Option<&Path>,
) -> bool {
    if paths_equal(target, default_inlay_dir) || same_real_path(target, default_inlay_dir) {
        return false;
    }
    is_managed_backup_path(target, server_root, save_dir)
}

/// On macOS, `/tmp` -> `/private/tmp` and `/var` -> `/private/var` are OS-level
/// symlinks. Expand a trusted root (such as `server_root`, `save_dir`, or an
/// allowlisted env root) with its canonical real path and `/private` <-> non-`/private`
/// alias ONLY when the alias resolves to the same real directory.
fn trusted_root_aliases(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let push_unique = |list: &mut Vec<PathBuf>, p: PathBuf| {
        if !list.iter().any(|existing| paths_equal(existing, &p)) {
            list.push(p);
        }
    };
    if let Ok(real) = resolve_real_ancestor_path(root) {
        push_unique(&mut out, real.clone());
        #[cfg(target_os = "macos")]
        {
            let real_str = real.to_string_lossy();
            for (priv_prefix, pub_prefix) in [("/private/tmp", "/tmp"), ("/private/var", "/var")] {
                if let Some(rest) = real_str.strip_prefix(priv_prefix) {
                    if rest.is_empty() || rest.starts_with('/') {
                        let alias = PathBuf::from(format!("{pub_prefix}{rest}"));
                        if resolve_real_ancestor_path(&alias)
                            .is_ok_and(|r| paths_equal(&r, &real))
                        {
                            push_unique(&mut out, alias);
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn get_allowed_backup_roots(
    server_root: &Path,
    extra_roots_env: Option<&str>,
) -> Vec<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let resolved_server_root = lexical_resolve(&cwd, server_root);
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push_root = |p: PathBuf| {
        for alias in trusted_root_aliases(&p) {
            if !roots.iter().any(|r| paths_equal(r, &alias)) {
                roots.push(alias);
            }
        }
    };
    push_root(resolved_server_root);
    if let Some(raw) = extra_roots_env {
        let trimmed_all = raw.trim();
        if !trimmed_all.is_empty() {
            let delimiter = if cfg!(windows) { ';' } else { ':' };
            for entry in trimmed_all.split(delimiter) {
                let trimmed = entry.trim();
                if trimmed.is_empty()
                    || trimmed.chars().any(|c| c.is_control())
                {
                    continue;
                }
                let p = Path::new(trimmed);
                if !p.is_absolute() {
                    continue;
                }
                let resolved = lexical_resolve(&cwd, p);
                if is_restricted_system_dir(&resolved) {
                    continue;
                }
                push_root(resolved);
            }
        }
    }
    roots
}

pub fn get_allowed_inlay_roots(
    server_root: &Path,
    extra_roots_env: Option<&str>,
) -> Vec<PathBuf> {
    get_allowed_backup_roots(server_root, extra_roots_env)
}

/// Validate `PUT /api/inlays/path` — allow only `default_inlay_dir` (equal),
/// strict-inside `server_root`, or inside an explicit `POCKETRISU_ALLOWED_INLAY_ROOTS` entry.
pub fn validate_inlay_dir_path(
    raw_path: &str,
    server_root: &Path,
    default_inlay_dir: &Path,
    extra_roots_env: Option<&str>,
    save_dir: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    if raw_path.chars().any(|c| c.is_control()) {
        return Err("Invalid inlay path".into());
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Path required".into());
    }
    let raw_as_path = Path::new(trimmed);
    if !raw_as_path.is_absolute() {
        return Err("Path must be absolute".into());
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return Err("Inlay path cannot contain parent traversal segments".into());
    }

    let cwd = std::env::current_dir().map_err(|_| "Invalid working directory".to_string())?;
    let resolved_server_root = lexical_resolve(&cwd, server_root);
    let resolved_default = lexical_resolve(&cwd, default_inlay_dir);
    let candidate = lexical_resolve(&cwd, raw_as_path);

    // Case 1: equal to default_inlay_dir (save/inlays)
    if paths_equal(&candidate, &resolved_default) || same_real_path(&candidate, &resolved_default) {
        return Ok((candidate, resolved_default));
    }

    // Reject managed app folders (unless equal to default_inlay_dir — already checked above).
    if is_managed_backup_path(&candidate, &resolved_server_root, Some(save_dir)) {
        return Err(
            "Inlay path cannot be inside PocketRisu app files. Choose a separate folder such as data/inlays."
                .into(),
        );
    }
    if is_restricted_system_dir(&candidate) {
        return Err("Inlay path cannot point to a system or root directory.".into());
    }

    for root in get_allowed_inlay_roots(&resolved_server_root, extra_roots_env) {
        let allow_equal = !same_real_path(&root, &resolved_server_root);
        if !has_path_boundary(&root, &candidate, allow_equal) {
            continue;
        }
        let Ok(real_target) = resolve_real_ancestor_path(&candidate) else {
            continue;
        };
        if is_managed_backup_path(&real_target, &resolved_server_root, Some(save_dir))
            || is_restricted_system_dir(&real_target)
        {
            continue;
        }
        if !is_path_inside_dir(&root, &candidate, allow_equal, true) {
            continue;
        }
        return Ok((candidate, root));
    }

    Err(
        "Inlay path must be inside the PocketRisu directory (or a directory listed in POCKETRISU_ALLOWED_INLAY_ROOTS)."
            .into(),
    )
}

/// Validate `PUT /api/backup/server/path` mirroring Node PR #61 `validateBackupDirPath`.
pub fn validate_backup_dir_path(
    raw_path: &str,
    server_root: &Path,
    extra_roots_env: Option<&str>,
    save_dir: Option<&Path>,
) -> Result<(PathBuf, PathBuf), String> {
    if raw_path.chars().any(|c| c.is_control()) {
        return Err("Invalid backup path".into());
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Path required".into());
    }
    let raw_as_path = Path::new(trimmed);
    if !raw_as_path.is_absolute() {
        return Err("Path must be absolute".into());
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return Err("Backup path cannot contain parent traversal segments".into());
    }

    let cwd = std::env::current_dir().map_err(|_| "Invalid working directory".to_string())?;
    let resolved_server_root = lexical_resolve(&cwd, server_root);
    let candidate = lexical_resolve(&cwd, raw_as_path);

    for root in get_allowed_backup_roots(&resolved_server_root, extra_roots_env) {
        let allow_equal = !same_real_path(&root, &resolved_server_root);
        if !has_path_boundary(&root, &candidate, allow_equal) {
            continue;
        }
        let Ok(real_target) = resolve_real_ancestor_path(&candidate) else {
            continue;
        };
        if is_managed_backup_path(&candidate, &resolved_server_root, save_dir)
            || is_managed_backup_path(&real_target, &resolved_server_root, save_dir)
        {
            return Err(
                "Backup path cannot be inside PocketRisu app files. Choose a separate folder such as data/backups."
                    .into(),
            );
        }
        if is_restricted_system_dir(&candidate) || is_restricted_system_dir(&real_target) {
            return Err("Backup path cannot point to a system or root directory.".into());
        }
        if !is_path_inside_dir(&root, &candidate, allow_equal, true) {
            continue;
        }
        return Ok((candidate, root));
    }

    Err(
        "Backup path must be inside the PocketRisu directory (or a directory listed in POCKETRISU_ALLOWED_BACKUP_ROOTS)."
            .into(),
    )
}

/// Resolve an existing non-symlink regular file strictly inside `dir`.
/// Returns `Ok(None)` when the path does not exist, `Ok(Some((canonical_path, meta)))`
/// for a safe regular file inside canonical `dir`, or `Err` if `filename` is invalid
/// or points to a symlink / non-regular file / out-of-directory target.
pub fn resolve_existing_regular_file_in_dir(
    dir: &Path,
    filename: &str,
) -> Result<Option<(PathBuf, Metadata)>, &'static str> {
    if is_empty_path(dir) || contains_nul(dir) {
        return Err("Invalid directory");
    }
    if filename.is_empty()
        || filename.contains('\0')
        || filename.contains('/')
        || filename.contains('\\')
        || filename == "."
        || filename == ".."
        || has_unsafe_path_chars(filename)
    {
        return Err("Invalid filename");
    }
    let candidate = dir.join(filename);
    let meta = match std::fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Invalid file"),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err("Symlink or non-regular file rejected");
    }
    let canon_dir = std::fs::canonicalize(dir)
        .map(strip_windows_verbatim)
        .map_err(|_| "Invalid directory")?;
    let canon_file = std::fs::canonicalize(&candidate)
        .map(strip_windows_verbatim)
        .map_err(|_| "Invalid file")?;
    if !has_path_boundary(&canon_dir, &canon_file, false) {
        return Err("Path escapes allowed directory");
    }
    Ok(Some((canon_file, meta)))
}

/// Confine save-folder migration directories to `server_root` (or `save_dir`)
/// matching Node PR #61 `resolveAllowedMigrationDir`.
pub fn resolve_allowed_migration_dir(
    raw_path: Option<&Value>,
    server_root: &Path,
    save_dir: &Path,
) -> Result<PathBuf, &'static str> {
    let trimmed = match raw_path {
        None | Some(Value::Null) => return Ok(save_dir.to_path_buf()),
        Some(Value::String(s)) => {
            if s.chars().any(|c| c.is_control()) {
                return Err("Directory path is outside allowed server root");
            }
            let t = s.trim();
            if t.is_empty() {
                return Ok(save_dir.to_path_buf());
            }
            t
        }
        Some(_) => return Err("Directory path is outside allowed server root"),
    };
    let cwd = std::env::current_dir().map_err(|_| "Directory path is outside allowed server root")?;
    let resolved_root = lexical_resolve(&cwd, server_root);
    let resolved_save = lexical_resolve(&cwd, save_dir);
    let candidate = lexical_resolve(&resolved_root, Path::new(trimmed));
    let allowed = trusted_root_aliases(&resolved_root)
        .into_iter()
        .chain(trusted_root_aliases(&resolved_save))
        .any(|root_alias| is_path_inside_dir(&root_alias, &candidate, true, true));
    if allowed {
        Ok(candidate)
    } else {
        Err("Directory path is outside allowed server root")
    }
}

#[cfg(unix)]
fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = normalize_lexical(path);
    loop {
        if cur.exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    if paths_equal(a, b) || same_real_path(a, b) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Some(ea), Some(eb)) = (nearest_existing_ancestor(a), nearest_existing_ancestor(b)) else {
            return false;
        };
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(ea), std::fs::metadata(eb)) {
            return ma.dev() == mb.dev();
        }
        false
    }
    #[cfg(windows)]
    {
        let ra = resolve_real_ancestor_best_effort(a);
        let rb = resolve_real_ancestor_best_effort(b);
        let pa = ra.components().next();
        let pb = rb.components().next();
        match (pa, pb) {
            (Some(Component::Prefix(a)), Some(Component::Prefix(b))) => {
                a.as_os_str().to_string_lossy().to_ascii_lowercase()
                    == b.as_os_str().to_string_lossy().to_ascii_lowercase()
            }
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "prust-pg-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Create a directory link (POSIX symlink; on Windows try symlink_dir first
    /// and fall back to an NTFS junction via `mklink /J`, which works unprivileged).
    fn create_dir_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_dir(target, link).is_ok() {
                return true;
            }
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }
    }

    #[test]
    fn identifier_and_unsafe_chars_validation() {
        assert!(is_safe_identifier("job_123-abc", 128));
        assert!(is_safe_identifier(&uuid::Uuid::new_v4().to_string(), 128));
        assert!(!is_safe_identifier("", 128));
        assert!(!is_safe_identifier("../escape", 128));
        assert!(!is_safe_identifier("a/b", 128));
        assert!(!is_safe_identifier("a\\b", 128));
        assert!(!is_safe_identifier("bad.id", 128));
        assert!(!is_safe_identifier("a\0b", 128));
        assert!(!is_safe_identifier(&"a".repeat(129), 128));
        assert!(is_safe_identifier(&"a".repeat(128), 128));

        assert!(has_unsafe_path_chars("/a/../b"));
        assert!(has_unsafe_path_chars("/a/b\0c"));
        assert!(!has_unsafe_path_chars("/a/b-c/d"));
    }

    #[test]
    fn path_boundary_sibling_and_symlink_guards() {
        let root = TempDir::new("root");
        let sibling = TempDir::new("root-evil");
        let outside = TempDir::new("outside");

        let child = resolve_path_inside_dir(&root.0, "child.txt").unwrap();
        assert_eq!(
            child,
            lexical_resolve(&std::env::current_dir().unwrap(), &root.0.join("child.txt"))
        );
        assert!(!has_path_boundary(&root.0, &sibling.0, true));
        assert!(!is_path_inside_dir(&root.0, &sibling.0, true, true));
        assert!(!is_path_inside_dir(&root.0, &root.0, false, true));
        assert!(is_path_inside_dir(&root.0, &root.0, true, true));
        assert!(resolve_path_inside_dir(&root.0, "..").is_err());
        assert!(resolve_path_inside_dir(&root.0, "a/b").is_err());
        assert!(resolve_path_inside_dir(&root.0, "a\\b").is_err());
        assert!(resolve_path_inside_dir(&root.0, "bad\0file").is_err());

        let link = root.0.join("escape-link");
        if create_dir_link(&outside.0, &link) {
            assert!(!is_path_inside_dir(
                &root.0,
                &link.join("secret.txt"),
                false,
                true
            ));
            assert!(resolve_path_inside_dir(&root.0, "escape-link").is_err());
        } else {
            #[cfg(unix)]
            panic!("POSIX symlink creation unexpectedly failed");
        }

        // Dangling symlinks pointing to non-existent paths outside root must fail closed (#78 parity).
        #[cfg(unix)]
        {
            let dangling_abs = root.0.join("dangling-escape");
            std::os::unix::fs::symlink(outside.0.join("does-not-exist"), &dangling_abs).unwrap();
            assert!(!is_path_inside_dir(&root.0, &dangling_abs, false, true));
            assert!(!is_path_inside_dir(&root.0, &dangling_abs.join("secret.txt"), false, true));
            assert!(resolve_path_inside_dir(&root.0, "dangling-escape").is_err());

            let dangling_rel = root.0.join("dangling-rel-escape");
            std::os::unix::fs::symlink("../does-not-exist-outside", &dangling_rel).unwrap();
            assert!(!is_path_inside_dir(&root.0, &dangling_rel, false, true));
            assert!(resolve_path_inside_dir(&root.0, "dangling-rel-escape").is_err());

            // Relative broken symlink inside a symlinked ancestor must resolve against
            // the canonical parent rather than lexically popping back into `root`.
            let outside_nested = outside.0.join("nested");
            std::fs::create_dir_all(&outside_nested).unwrap();
            let sub_escape = root.0.join("sub-escape");
            std::os::unix::fs::symlink(&outside_nested, &sub_escape).unwrap();
            let nested_dangling = outside_nested.join("broken-parent");
            std::os::unix::fs::symlink("../outside-missing", &nested_dangling).unwrap();
            assert!(!is_path_inside_dir(
                &root.0,
                &sub_escape.join("broken-parent"),
                false,
                true
            ));
        }
    }

    #[test]
    fn restricted_system_dirs_and_temp_subtrees() {
        #[cfg(windows)]
        {
            assert!(is_restricted_system_dir(Path::new(r"C:\")));
            let win_root =
                std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            assert!(is_restricted_system_dir(Path::new(&win_root)));
        }
        #[cfg(not(windows))]
        {
            assert!(is_restricted_system_dir(Path::new("/")));
            assert!(is_restricted_system_dir(Path::new("/etc")));
            assert!(is_restricted_system_dir(Path::new("/etc/sub")));
            assert!(is_restricted_system_dir(Path::new("/var")));
            assert!(is_restricted_system_dir(Path::new("/tmp")));
            assert!(!is_restricted_system_dir(Path::new("/tmp/pocketrisu-test-inlays")));
        }
        let tmp = TempDir::new("safe-sys");
        assert!(!is_restricted_system_dir(&tmp.0.join("data").join("backups")));
        assert!(same_filesystem(&tmp.0, &tmp.0.join("child-not-yet-created")));
    }

    #[test]
    fn managed_and_overlap_checks() {
        let root = TempDir::new("overlap");
        let save = root.0.join("save");
        let default_inlay = save.join("inlays");
        std::fs::create_dir_all(&default_inlay).unwrap();
        assert!(!is_managed_inlay_path(&root.0, &default_inlay, &default_inlay, Some(&save)));
        assert!(is_managed_inlay_path(&root.0, &save, &default_inlay, Some(&save)));
        assert!(is_managed_inlay_path(&root.0, &save.join("logs"), &default_inlay, Some(&save)));
        assert!(is_managed_inlay_path(&root.0, &root.0.join("server").join("inlays"), &default_inlay, Some(&save)));
        assert!(!is_managed_inlay_path(&root.0, &root.0.join("data").join("inlays"), &default_inlay, Some(&save)));
        assert!(paths_overlap(&default_inlay, &default_inlay.join("sub")));
        assert!(paths_overlap(&default_inlay.join("sub"), &default_inlay));
        assert!(!paths_overlap(&root.0.join("inlays-a"), &root.0.join("inlays-b")));
    }

    #[test]
    fn backup_dir_validation_enforces_roots_managed_and_symlinks() {
        let server_root = TempDir::new("srv-root");
        let save_dir = server_root.0.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let allowed_root = TempDir::new("allowed-root");
        let outside = TempDir::new("outside-root");

        assert!(validate_backup_dir_path("relative/backups", &server_root.0, None, Some(&save_dir)).is_err());
        assert!(validate_backup_dir_path(
            &server_root.0.join("..").join("escaped").to_string_lossy(),
            &server_root.0,
            None,
            Some(&save_dir),
        )
        .is_err());
        assert!(validate_backup_dir_path(
            &format!("{}/bad\0dir", server_root.0.display()),
            &server_root.0,
            None,
            Some(&save_dir),
        )
        .is_err());
        for managed in MANAGED_ROOT_SEGMENTS {
            let p = server_root.0.join(managed).join("backups");
            let err = validate_backup_dir_path(
                &p.to_string_lossy(),
                &server_root.0,
                None,
                Some(&save_dir),
            )
            .unwrap_err();
            assert!(err.contains("PocketRisu app files"), "for {managed}: {err}");
        }
        assert!(validate_backup_dir_path(
            &server_root.0.to_string_lossy(),
            &server_root.0,
            None,
            Some(&save_dir),
        )
        .is_err());
        assert!(validate_backup_dir_path(
            &outside.0.join("arb").to_string_lossy(),
            &server_root.0,
            None,
            Some(&save_dir),
        )
        .is_err());

        let safe = server_root.0.join("data").join("backups");
        let (ok_path, ok_root) = validate_backup_dir_path(
            &safe.to_string_lossy(),
            &server_root.0,
            None,
            Some(&save_dir),
        )
        .unwrap();
        assert!(paths_equal(&ok_path, &safe));
        assert!(paths_equal(&ok_root, &server_root.0));

        let env_val = allowed_root.0.to_string_lossy().into_owned();
        assert!(validate_backup_dir_path(
            &allowed_root.0.join("custom").to_string_lossy(),
            &server_root.0,
            Some(&env_val),
            Some(&save_dir),
        )
        .is_ok());
        assert!(validate_backup_dir_path(
            &outside.0.join("nope").to_string_lossy(),
            &server_root.0,
            Some(&env_val),
            Some(&save_dir),
        )
        .is_err());

        let link = server_root.0.join("escape-dir");
        if create_dir_link(&outside.0, &link) {
            assert!(validate_backup_dir_path(
                &link.join("backups").to_string_lossy(),
                &server_root.0,
                None,
                Some(&save_dir),
            )
            .is_err());
        } else {
            #[cfg(unix)]
            panic!("POSIX symlink creation unexpectedly failed");
        }

        #[cfg(unix)]
        {
            let broken_link = server_root.0.join("broken-escape");
            std::os::unix::fs::symlink(outside.0.join("nonexistent-target"), &broken_link).unwrap();
            assert!(validate_backup_dir_path(
                &broken_link.join("backups").to_string_lossy(),
                &server_root.0,
                None,
                Some(&save_dir),
            )
            .is_err());
        }
    }

    #[test]
    fn inlay_dir_validation_enforces_roots_managed_and_symlinks() {
        let server_root = TempDir::new("inlay-srv");
        let save_dir = server_root.0.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let default_inlay_dir = save_dir.join("inlays");
        let allowed_root = TempDir::new("inlay-allowed");
        let outside = TempDir::new("inlay-outside");

        assert!(validate_inlay_dir_path("relative/inlays", &server_root.0, &default_inlay_dir, None, &save_dir).is_err());
        assert!(validate_inlay_dir_path(
            &server_root.0.join("..").join("escaped").to_string_lossy(),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).is_err());
        assert!(validate_inlay_dir_path(
            &format!("{}/bad\0dir", server_root.0.display()),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).is_err());
        for managed in MANAGED_ROOT_SEGMENTS {
            let p = server_root.0.join(managed).join("inlays");
            if paths_equal(&p, &default_inlay_dir) {
                assert!(validate_inlay_dir_path(
                    &p.to_string_lossy(),
                    &server_root.0, &default_inlay_dir, None, &save_dir,
                ).is_ok(), "default inlay dir should be ok");
                continue;
            }
            let err = validate_inlay_dir_path(
                &p.to_string_lossy(),
                &server_root.0, &default_inlay_dir, None, &save_dir,
            ).unwrap_err();
            assert!(err.contains("PocketRisu app files"), "for {managed}: {err}");
        }
        assert!(validate_inlay_dir_path(
            &server_root.0.to_string_lossy(),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).is_err());
        assert!(validate_inlay_dir_path(
            &outside.0.join("arb").to_string_lossy(),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).is_err());

        let safe = server_root.0.join("data").join("inlays");
        let (ok_path, _) = validate_inlay_dir_path(
            &safe.to_string_lossy(),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).unwrap();
        assert!(paths_equal(&ok_path, &safe));

        let (dflt, _) = validate_inlay_dir_path(
            &default_inlay_dir.to_string_lossy(),
            &server_root.0, &default_inlay_dir, None, &save_dir,
        ).unwrap();
        assert!(paths_equal(&dflt, &default_inlay_dir));

        let env_val = allowed_root.0.to_string_lossy().into_owned();
        assert!(validate_inlay_dir_path(
            &allowed_root.0.join("custom").to_string_lossy(),
            &server_root.0, &default_inlay_dir, Some(&env_val), &save_dir,
        ).is_ok());
        assert!(validate_inlay_dir_path(
            &outside.0.join("nope").to_string_lossy(),
            &server_root.0, &default_inlay_dir, Some(&env_val), &save_dir,
        ).is_err());

        let link = server_root.0.join("escape-inlay");
        if create_dir_link(&outside.0, &link) {
            assert!(validate_inlay_dir_path(
                &link.join("inlays").to_string_lossy(),
                &server_root.0, &default_inlay_dir, None, &save_dir,
            ).is_err());
        } else {
            #[cfg(unix)]
            panic!("POSIX symlink creation unexpectedly failed");
        }
    }

    #[test]
    fn regular_file_and_migration_dir_guards() {
        let server_root = TempDir::new("mig-root");
        let save_dir = server_root.0.join("save");
        let outside = TempDir::new("mig-out");
        std::fs::create_dir_all(&save_dir).unwrap();
        let valid_file = save_dir.join("risu-backup-123.bin");
        std::fs::write(&valid_file, b"ok").unwrap();
        let outside_file = outside.0.join("secret.bin");
        std::fs::write(&outside_file, b"secret").unwrap();

        assert!(resolve_existing_regular_file_in_dir(&save_dir, "risu-backup-123.bin")
            .unwrap()
            .is_some());
        assert!(resolve_existing_regular_file_in_dir(&save_dir, "risu-backup-999.bin")
            .unwrap()
            .is_none());
        assert!(resolve_existing_regular_file_in_dir(&save_dir, "../secret.bin").is_err());

        #[cfg(unix)]
        {
            let link_file = save_dir.join("risu-backup-456.bin");
            std::os::unix::fs::symlink(&outside_file, &link_file).unwrap();
            assert!(resolve_existing_regular_file_in_dir(&save_dir, "risu-backup-456.bin").is_err());
        }

        assert!(paths_equal(
            &resolve_allowed_migration_dir(None, &server_root.0, &save_dir).unwrap(),
            &save_dir
        ));
        let in_root = server_root.0.join("legacy");
        std::fs::create_dir_all(&in_root).unwrap();
        assert!(paths_equal(
            &resolve_allowed_migration_dir(
                Some(&json!(in_root.to_string_lossy())),
                &server_root.0,
                &save_dir,
            )
            .unwrap(),
            &in_root
        ));
        assert!(resolve_allowed_migration_dir(Some(&json!([in_root.to_string_lossy()])), &server_root.0, &save_dir).is_err());
        assert!(resolve_allowed_migration_dir(
            Some(&json!(outside.0.to_string_lossy())),
            &server_root.0,
            &save_dir,
        )
        .is_err());
    }
}
