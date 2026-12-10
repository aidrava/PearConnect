//! Subprocess helpers mirroring `shutil.which`, `subprocess.run(..., timeout=)` and
//! `Popen.terminate(); wait(timeout)`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// `shutil.which(name)`.
pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = Path::new(name);
        return is_exec(p).then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| is_exec(p))
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[derive(Debug, Clone, Default)]
pub struct RunOutput {
    /// Exit code; 1 when the command could not run or timed out (like network_bluetooth._run).
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when spawning failed or the timeout expired.
    pub failed: bool,
    pub error: String,
}

impl RunOutput {
    pub fn ok(&self) -> bool {
        !self.failed && self.code == 0
    }
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// `subprocess.run(cmd, capture_output=True, timeout=timeout)`; never panics.
pub fn run(cmd: &[&str], timeout: Duration) -> RunOutput {
    run_with_stdin(cmd, None, timeout)
}

/// Same as [`run`], writing `input` to stdin first (`communicate(input)`).
pub fn run_with_stdin(cmd: &[&str], input: Option<&[u8]>, timeout: Duration) -> RunOutput {
    let Some((prog, args)) = cmd.split_first() else {
        return RunOutput { code: 1, failed: true, error: "empty command".into(), ..Default::default() };
    };
    let mut child = match Command::new(prog)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return RunOutput { code: 1, failed: true, error: e.to_string(), ..Default::default() },
    };
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&data);
        });
    }
    let out_h = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let err_h = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let status = wait_timeout(&mut child, timeout);
    let timed_out = status.is_none();
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
    }
    let stdout = out_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    match status {
        Some(st) => RunOutput { code: st.code().unwrap_or(-1), stdout, stderr, failed: false, error: String::new() },
        None => RunOutput {
            code: 1,
            stdout,
            stderr,
            failed: true,
            error: format!("Command '{}' timed out after {} seconds", cmd.join(" "), timeout.as_secs_f64()),
        },
    }
}

/// Poll `child` until it exits or `timeout` passes.
pub fn wait_timeout(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) => {}
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `Popen.poll() is None`.
pub fn is_running(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

/// Close stdin, SIGTERM, wait up to `timeout`, then SIGKILL (Python `_close_gst` / `_close_pacat`).
pub fn terminate(mut child: Child, timeout: Duration) {
    drop(child.stdin.take());
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: plain kill(2) on our own child pid.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    if wait_timeout(&mut child, timeout).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Close stdin (EOS) and wait up to `timeout`, then SIGKILL (CameraRecorder.stop).
pub fn close_and_wait(mut child: Child, timeout: Duration) {
    drop(child.stdin.take());
    if wait_timeout(&mut child, timeout).is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}
