//! Shared filesystem path guards for configurable backup and inlay directories.

use std::ffi::OsString;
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

pub fn has_unsafe_path_chars(raw: &str) -> bool {
    raw.chars().any(|c| c.is_control()) || raw.split(['/', '\\']).any(|seg| seg == "..")
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !path.is_absolute() {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            _ => out.push(comp),
        }
    }
    out
}

pub fn resolve_real_ancestor_path(path: &Path) -> PathBuf {
    let normalized = normalize_lexical(path);
    let mut cur = normalized.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else { break };
        let Some(parent) = cur.parent() else { break };
        tail.push(name.to_os_string());
        cur = parent;
    }
    let mut resolved = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    resolved
}

pub fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        normalize_lexical(a)
            .to_string_lossy()
            .to_ascii_lowercase()
            == normalize_lexical(b)
                .to_string_lossy()
                .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalize_lexical(a) == normalize_lexical(b)
    }
}

pub fn same_real_path(a: &Path, b: &Path) -> bool {
    paths_equal(&resolve_real_ancestor_path(a), &resolve_real_ancestor_path(b))
}

fn path_starts_with_ci(child: &Path, parent: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut c = child.components();
        for p in parent.components() {
            let Some(cc) = c.next() else { return false };
            if cc.as_os_str().to_string_lossy().to_ascii_lowercase()
                != p.as_os_str().to_string_lossy().to_ascii_lowercase()
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

/// True when `a` and `b` refer to the same directory or one is an ancestor of
/// the other (after resolving real ancestors to defeat symlink/.. aliases).
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let ra = resolve_real_ancestor_path(a);
    let rb = resolve_real_ancestor_path(b);
    path_starts_with_ci(&ra, &rb) || path_starts_with_ci(&rb, &ra)
}

pub fn resolve_path_inside_dir(base: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || has_unsafe_path_chars(name)
    {
        return None;
    }
    let joined = normalize_lexical(&base.join(name));
    let base_norm = normalize_lexical(base);
    if path_starts_with_ci(&joined, &base_norm) && !paths_equal(&joined, &base_norm) {
        Some(joined)
    } else {
        None
    }
}

pub fn is_managed_backup_path(cwd: &Path, target: &Path) -> bool {
    let cwd_real = resolve_real_ancestor_path(cwd);
    let target_real = resolve_real_ancestor_path(target);
    if !path_starts_with_ci(&target_real, &cwd_real) {
        return false;
    }
    match target_real.strip_prefix(&cwd_real) {
        Ok(rel) => rel
            .components()
            .next()
            .map(|c| {
                let first = c.as_os_str().to_string_lossy().to_ascii_lowercase();
                MANAGED_ROOT_SEGMENTS.iter().any(|s| *s == first)
            })
            .unwrap_or(true),
        Err(_) => {
            #[cfg(windows)]
            {
                let cwd_comps = cwd_real.components().count();
                target_real
                    .components()
                    .nth(cwd_comps)
                    .map(|c| {
                        let first = c.as_os_str().to_string_lossy().to_ascii_lowercase();
                        MANAGED_ROOT_SEGMENTS.iter().any(|s| *s == first)
                    })
                    .unwrap_or(true)
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

/// Allows exact `default_inlay_dir` (`save/inlays`), while still rejecting the
/// app root, managed app folders, `save/` itself, and any other `save/*` path.
pub fn is_managed_inlay_path(cwd: &Path, target: &Path, default_inlay_dir: &Path) -> bool {
    if same_real_path(target, default_inlay_dir) {
        return false;
    }
    is_managed_backup_path(cwd, target)
}

pub fn is_restricted_system_dir(target: &Path) -> bool {
    let real = resolve_real_ancestor_path(target);
    #[cfg(windows)]
    {
        let s = real.to_string_lossy().replace('/', "\\");
        let lower = s.trim_end_matches('\\').to_ascii_lowercase();
        // Drive roots like "c:" or UNC roots
        if lower.len() <= 2 && lower.ends_with(':') {
            return true;
        }
        let blocked = [
            "\\windows",
            "\\program files",
            "\\program files (x86)",
            "\\programdata",
        ];
        // Strip leading drive prefix (e.g. "c:")
        let after_drive = lower
            .strip_prefix(|c: char| c.is_ascii_alphabetic())
            .and_then(|rest| rest.strip_prefix(':'))
            .unwrap_or(&lower);
        blocked
            .iter()
            .any(|p| after_drive == *p || after_drive.starts_with(&format!("{p}\\")))
    }
    #[cfg(not(windows))]
    {
        let raw = real.to_string_lossy();
        let trimmed = if raw.len() > 1 {
            raw.trim_end_matches('/')
        } else {
            raw.as_ref()
        };
        if trimmed == "/" {
            return true;
        }
        // Allow subdirectories inside standard temp roots (macOS uses /private/var/folders/...).
        for temp_root in ["/var/folders", "/private/var/folders", "/var/tmp", "/private/var/tmp", "/tmp", "/private/tmp"] {
            if trimmed == temp_root {
                return true;
            }
            if trimmed.starts_with(&format!("{temp_root}/")) {
                return false;
            }
        }
        let blocked = [
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/proc",
            "/sys",
            "/dev",
            "/boot",
            "/root",
            "/var",
            "/System",
            "/Library",
            "/Applications",
            "/private/etc",
            "/private/var",
        ];
        blocked
            .iter()
            .any(|p| trimmed == *p || trimmed.starts_with(&format!("{p}/")))
    }
}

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
        let ra = resolve_real_ancestor_path(a);
        let rb = resolve_real_ancestor_path(b);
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
        let _ = nearest_existing_ancestor;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_chars_and_resolve_inside() {
        assert!(has_unsafe_path_chars("/a/../b"));
        assert!(has_unsafe_path_chars("/a/b\0c"));
        assert!(!has_unsafe_path_chars("/a/b-c/d"));
        let base = Path::new("/data/inlays");
        assert!(resolve_path_inside_dir(base, "pic.png").is_some());
        assert!(resolve_path_inside_dir(base, "../escape").is_none());
        assert!(resolve_path_inside_dir(base, "a/b").is_none());
        assert!(resolve_path_inside_dir(base, ".").is_none());
    }

    #[test]
    fn managed_and_overlap_checks() {
        let root = std::env::temp_dir().join(format!("prust-pg-{}", uuid::Uuid::new_v4()));
        let save = root.join("save");
        let default_inlay = save.join("inlays");
        std::fs::create_dir_all(&default_inlay).unwrap();
        assert!(!is_managed_inlay_path(&root, &default_inlay, &default_inlay));
        assert!(is_managed_inlay_path(&root, &save, &default_inlay));
        assert!(is_managed_inlay_path(&root, &save.join("logs"), &default_inlay));
        assert!(is_managed_inlay_path(&root, &root.join("server").join("inlays"), &default_inlay));
        assert!(!is_managed_inlay_path(&root, &root.join("data").join("inlays"), &default_inlay));
        assert!(paths_overlap(&default_inlay, &default_inlay.join("sub")));
        assert!(paths_overlap(&default_inlay.join("sub"), &default_inlay));
        assert!(!paths_overlap(&root.join("inlays-a"), &root.join("inlays-b")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn restricted_system_dirs_allow_temp_subtrees() {
        assert!(is_restricted_system_dir(Path::new("/")));
        assert!(is_restricted_system_dir(Path::new("/etc")));
        assert!(is_restricted_system_dir(Path::new("/etc/sub")));
        assert!(is_restricted_system_dir(Path::new("/var")));
        assert!(is_restricted_system_dir(Path::new("/tmp")));
        assert!(!is_restricted_system_dir(&std::env::temp_dir().join("pocketrisu-test-inlays")));
        assert!(!is_restricted_system_dir(Path::new("/tmp/pocketrisu-test-inlays")));
        assert!(same_filesystem(&std::env::temp_dir(), &std::env::temp_dir().join("child-not-yet-created")));
    }
}
