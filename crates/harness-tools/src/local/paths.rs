use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use unicode_normalization::UnicodeNormalization;

pub fn resolve(input: &str, cwd: &Path, home: &Path) -> Result<PathBuf, String> {
    let value: String = input
        .chars()
        .map(|c| match c {
            '\u{a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect();
    let value = value.strip_prefix('@').unwrap_or(&value);
    let path = if value == "~" {
        home.to_path_buf()
    } else if let Some(suffix) = value.strip_prefix("~/") {
        home.join(suffix)
    } else if value.starts_with("file://") {
        url::Url::parse(value)
            .map_err(|e| e.to_string())?
            .to_file_path()
            .map_err(|_| "Invalid file URL".to_string())?
    } else {
        PathBuf::from(value)
    };
    let absolute = if path.is_absolute() { path } else { cwd.join(path) };
    let mut clean = PathBuf::new();
    for c in absolute.components() {
        match c {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            _ => clean.push(c),
        }
    }
    Ok(clean)
}

pub fn read_variant(path: PathBuf) -> PathBuf {
    if path.exists() {
        return path;
    }
    let raw = path.to_string_lossy();
    let ampm = raw
        .replace(" AM.", "\u{202f}AM.")
        .replace(" PM.", "\u{202f}PM.")
        .replace(" am.", "\u{202f}am.")
        .replace(" pm.", "\u{202f}pm.");
    let nfd: String = raw.nfd().collect();
    for candidate in [ampm, nfd.clone(), raw.replace('\'', "’"), nfd.replace('\'', "’")] {
        let candidate = PathBuf::from(candidate);
        if candidate.exists() {
            return candidate;
        }
    }
    path
}

pub fn io_error(error: &std::io::Error, operation: &str, path: &Path) -> String {
    let (code, message) = match error.raw_os_error() {
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::ENOSPC) => ("ENOSPC", "no space left on device"),
        _ => return format!("{error}, {operation} '{}'", path.display()),
    };
    format!("{code}: {message}, {operation} '{}'", path.display())
}
