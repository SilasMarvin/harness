use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use super::truncate::Truncation;
use super::truncate::size;
use super::truncate::truncate;

struct Group(Option<u32>);
impl Group {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            #[cfg(unix)]
            // SAFETY: negative pid targets the dedicated child process group.
            unsafe {
                if libc::kill(-(pid as i32), libc::SIGKILL) != 0 {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
            #[cfg(windows)]
            {
                let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
                let _ =
                    std::process::Command::new(PathBuf::from(root).join("System32/taskkill.exe"))
                        .args(["/F", "/T", "/PID", &pid.to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
            }
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
struct Capture {
    limits: super::OutputLimits,
    directory: PathBuf,
    raw: Vec<u8>,
    pending: Vec<u8>,
    tail: String,
    total_bytes: usize,
    newlines: usize,
    last_bytes: usize,
    ended_newline: bool,
    file: Option<(PathBuf, std::fs::File)>,
}
impl Capture {
    fn append(&mut self, data: &[u8]) -> Result<(), String> {
        if let Some((_, file)) = &mut self.file {
            file.write_all(data).map_err(|e| e.to_string())?;
        } else {
            self.raw.extend_from_slice(data);
        }
        self.pending.extend_from_slice(data);
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    let s = s.to_string();
                    self.pending.clear();
                    self.decoded(&s);
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    let s = String::from_utf8_lossy(&self.pending[..valid]).to_string();
                    self.decoded(&s);
                    self.pending.drain(..valid);
                    if let Some(n) = e.error_len() {
                        self.pending.drain(..n);
                        self.decoded("�");
                    } else {
                        break;
                    }
                }
            }
        }
        if self.file.is_none()
            && (self.total_bytes > self.limits.max_bytes || self.lines() > self.limits.max_lines)
        {
            self.spill()?;
        }
        Ok(())
    }
    fn decoded(&mut self, text: &str) {
        self.total_bytes += text.len();
        self.newlines += text.bytes().filter(|b| *b == b'\n').count();
        if let Some(index) = text.rfind('\n') {
            self.last_bytes = text.len() - index - 1;
        } else {
            self.last_bytes += text.len();
        }
        if !text.is_empty() {
            self.ended_newline = text.ends_with('\n');
        }
        self.tail.push_str(text);
        if self.tail.len() > self.limits.max_bytes * 4 {
            let mut start = self.tail.len() - self.limits.max_bytes * 2;
            while !self.tail.is_char_boundary(start) {
                start += 1;
            }
            self.tail.drain(..start);
        }
    }
    fn lines(&self) -> usize {
        self.newlines + usize::from(self.total_bytes > 0 && !self.ended_newline)
    }
    fn spill(&mut self) -> Result<(), String> {
        let path = self
            .directory
            .join(format!("pi-bash-{}.log", &uuid::Uuid::new_v4().simple().to_string()[..16]));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.write_all(&self.raw).map_err(|e| e.to_string())?;
        self.raw.clear();
        self.file = Some((path, file));
        Ok(())
    }
    fn finish(mut self) -> Result<(String, Option<Value>), String> {
        if !self.pending.is_empty() {
            let text = String::from_utf8_lossy(&self.pending).to_string();
            self.decoded(&text);
            self.pending.clear();
        }
        let mut t: Truncation = truncate(&self.tail, true, self.limits);
        t.total_bytes = self.total_bytes;
        t.total_lines = self.lines();
        t.truncated =
            self.total_bytes > self.limits.max_bytes || self.lines() > self.limits.max_lines;
        if t.truncated {
            if t.truncated_by.is_none() {
                t.truncated_by = Some(
                    if self.total_bytes > self.limits.max_bytes { "bytes" } else { "lines" }.into(),
                );
            }
            if self.file.is_none() {
                self.spill()?;
            }
        }
        let mut text = t.content.clone();
        let details = if t.truncated {
            let path = &self.file.as_ref().expect("spill exists").0;
            let end = t.total_lines;
            let start = end - t.output_lines + 1;
            let notice = if t.last_line_partial {
                format!(
                    "[Showing last {} of line {end} (line is {}). Full output: {}]",
                    size(t.output_bytes),
                    size(self.last_bytes),
                    path.display()
                )
            } else if t.truncated_by.as_deref() == Some("lines") {
                format!("[Showing lines {start}-{end} of {end}. Full output: {}]", path.display())
            } else {
                format!(
                    "[Showing lines {start}-{end} of {end} ({} limit). Full output: {}]",
                    size(self.limits.max_bytes),
                    path.display()
                )
            };
            text.push_str("\n\n");
            text.push_str(&notice);
            Some(json!({"truncation":t,"fullOutputPath":path}))
        } else {
            None
        };
        Ok((text, details))
    }
}

pub async fn run(
    command: &str,
    cwd: &Path,
    env: &BTreeMap<OsString, OsString>,
    timeout: Option<f64>,
    cancel: CancellationToken,
    options: &super::BashOptions,
    limits: super::OutputLimits,
) -> Result<(String, Option<Value>), String> {
    let timeout = timeout.or(options.default_timeout.map(|t| t.as_secs_f64()));
    if let Some(t) = timeout {
        if !t.is_finite() || t <= 0.0 {
            return Err("Invalid timeout: must be a finite number of seconds".into());
        }
        if t > options.max_timeout.as_secs_f64() {
            return Err(format!(
                "Invalid timeout: maximum is {} seconds",
                options.max_timeout.as_secs_f64()
            ));
        }
    }
    if cancel.is_cancelled() {
        return Err("Command aborted".into());
    }
    if !cwd.exists() {
        return Err(format!(
            "Working directory does not exist: {}\nCannot execute bash commands.",
            cwd.display()
        ));
    }
    let shell = options.shell.clone().unwrap_or_else(|| {
        PathBuf::from(if Path::new("/bin/bash").exists() { "/bin/bash" } else { "bash" })
    });
    let command = options
        .command_prefix
        .as_ref()
        .map(|prefix| format!("{prefix}\n{command}"))
        .unwrap_or_else(|| command.to_owned());
    let mut process = tokio::process::Command::new(shell);
    process
        .args(["-c", &command])
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process.spawn().map_err(|e| e.to_string())?;
    let mut group = Group(child.id());
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut out = [0u8; 8192];
    let mut err = [0u8; 8192];
    let (mut out_open, mut err_open) = (true, true);
    let mut capture =
        Capture { limits, directory: options.output_directory.clone(), ..Default::default() };
    let mut exited = None;
    let mut idle = tokio::time::Instant::now();
    let deadline = timeout
        .map(|t| {
            let duration = Duration::try_from_secs_f64(t)
                .map_err(|_| "Invalid timeout: duration is not representable".to_string())?;
            tokio::time::Instant::now()
                .checked_add(duration)
                .ok_or_else(|| "Invalid timeout: deadline is not representable".to_string())
        })
        .transpose()?;
    let timer = async {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timer);
    let mut failure = None;
    loop {
        if exited.is_some() && !out_open && !err_open {
            break;
        }
        tokio::select! {
            biased;
            _=cancel.cancelled()=>{failure=Some("Command aborted".to_string());break;}
            _=&mut timer=>{failure=Some(format!("Command timed out after {} seconds",timeout.expect("timeout exists")));break;}
            read=stdout.read(&mut out),if out_open=>{let n=read.map_err(|e|e.to_string())?;if n==0{out_open=false;}else{capture.append(&out[..n])?;idle=tokio::time::Instant::now();}}
            read=stderr.read(&mut err),if err_open=>{let n=read.map_err(|e|e.to_string())?;if n==0{err_open=false;}else{capture.append(&err[..n])?;idle=tokio::time::Instant::now();}}
            status=child.wait(),if exited.is_none()=>{exited=Some(status.map_err(|e|e.to_string())?.code());idle=tokio::time::Instant::now();}
            _=tokio::time::sleep_until(idle+options.exit_drain_grace),if exited.is_some()=>{break;}
        }
    }
    if failure.is_some() {
        group.kill();
        let _ = child.wait().await;
        let drain = async {
            while out_open || err_open {
                tokio::select! {
                    read = stdout.read(&mut out), if out_open => {
                        let n = read.map_err(|e|e.to_string())?;
                        if n == 0 { out_open = false; } else { capture.append(&out[..n])?; }
                    }
                    read = stderr.read(&mut err), if err_open => {
                        let n = read.map_err(|e|e.to_string())?;
                        if n == 0 { err_open = false; } else { capture.append(&err[..n])?; }
                    }
                }
            }
            Ok::<(), String>(())
        };
        if let Ok(result) = tokio::time::timeout(options.exit_drain_grace, drain).await {
            result?;
        }
    } else {
        group.0 = None;
    }
    let (mut text, details) = capture.finish()?;
    if let Some(error) = failure {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&error);
        return Err(text);
    }
    if text.is_empty() {
        text = "(no output)".into();
    }
    if let Some(Some(code)) = exited
        && code != 0
    {
        return Err(format!("{text}\n\nCommand exited with code {code}"));
    }
    Ok((text, details))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_utf8_and_large_tail_keep_complete_log() {
        let directory = tempfile::tempdir().unwrap();
        let text = "α😀\n".repeat(30_000);
        let mut capture = Capture {
            limits: Default::default(),
            directory: directory.path().to_path_buf(),
            ..Default::default()
        };
        for chunk in text.as_bytes().chunks(7) {
            capture.append(chunk).unwrap();
        }
        let (_, details) = capture.finish().unwrap();
        let details = details.unwrap();
        let expected = truncate(&text, true, Default::default());
        assert_eq!(details["truncation"], serde_json::to_value(expected).unwrap());
        assert_eq!(
            std::fs::read_to_string(details["fullOutputPath"].as_str().unwrap()).unwrap(),
            text
        );
    }
    #[test]
    fn single_long_line_keeps_utf8_suffix_and_reports_full_size() {
        let directory = tempfile::tempdir().unwrap();
        let text = "😀".repeat(80_000);
        let mut capture = Capture {
            limits: Default::default(),
            directory: directory.path().to_path_buf(),
            ..Default::default()
        };
        for chunk in text.as_bytes().chunks(8191) {
            capture.append(chunk).unwrap();
        }
        let (output, details) = capture.finish().unwrap();
        assert!(output.contains("Showing last 50.0KB of line 1 (line is 312.5KB)."));
        assert_eq!(
            details.unwrap()["truncation"],
            serde_json::to_value(truncate(&text, true, Default::default())).unwrap()
        );
    }
}
