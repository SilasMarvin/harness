use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;

use crate::Error;
use crate::Result;

pub(crate) const MARKER: &str = "harness-data-generation";

/// Local generation and preinstalled extension paths. The root must already exist.
#[derive(Clone, Debug)]
pub struct Config {
    pub(crate) root: PathBuf,
    pub(crate) generation: String,
    pub(crate) extensions: PathBuf,
    pub threads: NonZeroUsize,
    pub memory_limit_bytes: NonZeroU64,
}

impl Config {
    pub fn new(
        root: impl AsRef<Path>,
        generation: impl Into<String>,
        extensions: impl AsRef<Path>,
    ) -> Result<Self> {
        let generation = generation.into();
        if generation.is_empty()
            || generation.len() > 128
            || !generation.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Configuration(
                "generation must be 1–128 ASCII letters, digits, '-' or '_'".into(),
            ));
        }
        Ok(Self {
            root: existing_directory(root.as_ref())?,
            generation,
            extensions: existing_directory(extensions.as_ref())?,
            threads: NonZeroUsize::new(2).unwrap(),
            memory_limit_bytes: NonZeroU64::new(256 * 1024 * 1024).unwrap(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }

    pub fn extension_directory(&self) -> &Path {
        &self.extensions
    }

    pub(crate) fn validate(&self) -> Result<()> {
        existing_directory(&self.root)?;
        existing_directory(&self.extensions)?;
        Ok(())
    }
}

fn existing_directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(Error::Configuration(format!(
            "existing absolute directory required: {}",
            path.display()
        )));
    }
    Ok(path.canonicalize()?)
}

pub(crate) fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(crate) fn path_literal(path: &Path) -> Result<String> {
    let value = path.to_str().ok_or_else(|| Error::Configuration("UTF-8 paths required".into()))?;
    Ok(literal(value))
}
