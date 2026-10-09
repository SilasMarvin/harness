use std::path::Path;

use crate::ToolError;

pub(super) struct Snapshot {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    entries: Vec<exacl::AclEntry>,
}

impl Snapshot {
    pub(super) fn read(path: &Path) -> Result<Self, ToolError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return exacl::getfacl(path, None)
            .map(|entries| Self { entries })
            .map_err(|e| super::io_error("read ACL", path, e));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = path;
            Ok(Self {})
        }
    }

    pub(super) fn apply(&self, path: &Path) -> Result<(), ToolError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return exacl::setfacl(&[path], &self.entries, None)
            .map_err(|e| super::io_error("restore ACL", path, e));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = path;
            Ok(())
        }
    }

    pub(super) fn verify(&self, path: &Path) -> Result<(), ToolError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if Self::read(path)?.entries != self.entries {
            return Err(super::recoverable(serde_json::json!({
                "kind": "metadata_not_preserved", "path": path.display().to_string(),
            })));
        }
        let _ = path;
        Ok(())
    }
}

pub(super) fn make_private(path: &Path) -> Result<(), ToolError> {
    #[cfg(target_os = "linux")]
    return Snapshot { entries: exacl::from_mode(0o600) }.apply(path);
    #[cfg(target_os = "macos")]
    return Snapshot { entries: Vec::new() }.apply(path);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Ok(())
    }
}
