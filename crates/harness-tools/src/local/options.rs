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
            shell: None,
            default_timeout: None,
            max_timeout: Duration::from_millis(2_147_483_647),
            exit_drain_grace: Duration::from_millis(100),
            output_directory: std::env::temp_dir(),
            command_prefix: None,
        }
    }
}
/// Caller-selected execution settings. No tools are registered automatically.
#[derive(Clone, Debug, Default)]
pub struct LocalToolOptions {
    pub read_output: OutputLimits,
    pub bash_output: OutputLimits,
    pub images: ImageOptions,
    pub bash: BashOptions,
    /// None inherits the environment when the tool set is constructed.
    pub environment: Option<BTreeMap<OsString, OsString>>,
    /// Explicit names removed from the selected environment; this does not restrict file access.
    pub remove_env: Vec<OsString>,
    /// Directory used to expand `~`; defaults to the process home directory.
    pub home: Option<PathBuf>,
}
impl LocalToolOptions {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for limit in [self.read_output, self.bash_output] {
            if limit.max_lines == 0 || limit.max_bytes == 0 || limit.max_bytes > usize::MAX / 4 {
                return Err("output limits must be positive and representable".into());
            }
        }
        if self.images.max_width == 0
            || self.images.max_height == 0
            || self.images.max_encoded_bytes == 0
            || !(1..=100).contains(&self.images.jpeg_quality)
        {
            return Err(
                "image dimensions/byte limit must be positive and JPEG quality must be 1..=100"
                    .into(),
            );
        }
        if self.bash.max_timeout.is_zero()
            || self.bash.default_timeout.is_some_and(|t| t.is_zero() || t > self.bash.max_timeout)
        {
            return Err(
                "default Bash timeout must be positive and no greater than max_timeout".into()
            );
        }
        Ok(())
    }
}
