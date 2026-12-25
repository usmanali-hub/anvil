use std::path::{Component, Path, PathBuf};

/// Confines file access to a workspace directory. Any path that would escape
/// the workspace (via `..`, absolute paths outside it, or symlinks pointing
/// out) is rejected.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    pub fn new(root: &Path) -> std::io::Result<Sandbox> {
        std::fs::create_dir_all(root)?;
        Sandbox::existing(root)
    }

    /// Open a workspace that must already exist, creating
    /// nothing. The dry-run validator uses this so checking a
    /// plan never creates the workspace it checks against;
    /// `resolve` itself only reads the filesystem.
    pub fn existing(root: &Path) -> std::io::Result<Sandbox> {
        let root = root.canonicalize()?;
        Ok(Sandbox { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve `rel` inside the workspace. Returns Err on traversal attempts.
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, String> {
        if rel.is_empty() {
            return Err("empty path".to_string());
        }
        let candidate = Path::new(rel);
        // Reject parent components outright; a clean relative path never
        // needs them.
        for comp in candidate.components() {
            if comp == Component::ParentDir {
                return Err(format!("path traversal rejected: {rel}"));
            }
        }
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };
        // Normalize without touching the filesystem (the file may not exist
        // yet for writes): fold `.` components, keep the rest.
        let mut normalized = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::CurDir => {}
                c => normalized.push(c.as_os_str()),
            }
        }
        if !normalized.starts_with(&self.root) {
            return Err(format!("path escapes workspace: {rel}"));
        }
        // If the target exists, canonicalize to catch symlink escapes.
        if normalized.exists() {
            let real = normalized
                .canonicalize()
                .map_err(|e| format!("cannot resolve path: {e}"))?;
            if !real.starts_with(&self.root) {
                return Err(format!("path escapes workspace via symlink: {rel}"));
            }
            return Ok(real);
        }
        // For new files, canonicalize the parent when it exists.
        if let Some(parent) = normalized.parent() {
            if parent.exists() {
                let real_parent = parent
                    .canonicalize()
                    .map_err(|e| format!("cannot resolve path: {e}"))?;
                if !real_parent.starts_with(&self.root) {
                    return Err(format!("path escapes workspace via symlink: {rel}"));
                }
            }
        }
        Ok(normalized)
    }
}
