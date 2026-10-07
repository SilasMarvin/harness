use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

/// Per-result text limits. Read keeps the head; Bash keeps the tail and spills full output.
#[derive(Clone, Copy, Debug)]
pub struct OutputLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
}
impl Default for OutputLimits {
    fn default() -> Self {
        Self { max_lines: 2000, max_bytes: 50 * 1024 }
    }
}
/// Inline image processing settings; byte limits measure the base64 payload.
#[derive(Clone, Debug)]
pub struct ImageOptions {
    pub auto_resize: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_encoded_bytes: usize,
    pub jpeg_quality: u8,
}
impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            auto_resize: true,
            max_width: 2000,
            max_height: 2000,
            max_encoded_bytes: 4_718_592,
            jpeg_quality: 80,
        }
    }
}
#[derive(Clone, Debug)]
pub struct BashOptions {
    pub output: OutputLimits,
    /// None inherits the environment when this tool is constructed.
    pub environment: Option<BTreeMap<OsString, OsString>>,
    /// Explicit environment names removed before execution; not a filesystem boundary.
    pub remove_env: Vec<OsString>,
    pub shell: Option<PathBuf>,
    pub default_timeout: Option<Duration>,
    pub max_timeout: Duration,
    pub exit_drain_grace: Duration,
    pub output_directory: PathBuf,
    pub command_prefix: Option<String>,
}
impl Default for BashOptions {
    fn default() -> Self {
        Self {
            output: OutputLimits::default(),
            environment: None,
            remove_env: Vec::new(),
            shell: None,
            default_timeout: None,
            max_timeout: Duration::from_millis(2_147_483_647),
            exit_drain_grace: Duration::from_millis(100),
            output_directory: std::env::temp_dir(),
            command_prefix: None,
        }
    }
}
/// File path expansion settings shared by read, write, and edit.
#[derive(Clone, Debug, Default)]
pub struct FileOptions {
    /// Directory used to expand `~`; defaults to the process home directory.
    pub home: Option<PathBuf>,
}
#[derive(Clone, Debug, Default)]
pub struct ReadFileOptions {
    pub files: FileOptions,
    pub output: OutputLimits,
    pub images: ImageOptions,
}
#[derive(Clone, Debug)]
pub(crate) enum LocalToolOptions {
    Read(ReadFileOptions),
    Write(FileOptions),
    Edit(FileOptions),
    Bash(BashOptions),
}
impl LocalToolOptions {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Read(_) => "read",
            Self::Write(_) => "write",
            Self::Edit(_) => "edit",
            Self::Bash(_) => "bash",
        }
    }
    pub(crate) fn files(&self) -> Option<&FileOptions> {
        match self {
            Self::Read(options) => Some(&options.files),
            Self::Write(options) | Self::Edit(options) => Some(options),
            Self::Bash(_) => None,
        }
    }
    pub(crate) fn output(&self) -> OutputLimits {
        match self {
            Self::Read(options) => options.output,
            Self::Bash(options) => options.output,
            Self::Write(_) | Self::Edit(_) => OutputLimits::default(),
        }
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        let output = self.output();
        if output.max_lines == 0 || output.max_bytes == 0 || output.max_bytes > usize::MAX / 4 {
            return Err("output limits must be positive and representable".into());
        }
        if let Self::Read(options) = self {
            let images = &options.images;
            if images.max_width == 0
                || images.max_height == 0
                || images.max_encoded_bytes == 0
                || !(1..=100).contains(&images.jpeg_quality)
            {
                return Err(
                    "image dimensions/byte limit must be positive and JPEG quality must be 1..=100"
                        .into(),
                );
            }
        }
        if let Self::Bash(options) = self {
            if options.max_timeout.is_zero()
                || options.default_timeout.is_some_and(|t| t.is_zero() || t > options.max_timeout)
            {
                return Err(
                    "default Bash timeout must be positive and no greater than max_timeout".into(),
                );
            }
            if std::time::Instant::now().checked_add(options.exit_drain_grace).is_none() {
                return Err("Bash exit drain grace must be representable as a deadline".into());
            }
        }
        Ok(())
    }
}
