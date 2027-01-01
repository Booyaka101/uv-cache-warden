//! Thin subprocess wrapper around the `uv` executable.

use std::env;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use regex::Regex;

pub const DEFAULT_TIMEOUT: f64 = 900.0;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static INTERRUPTED_SIGNAL: AtomicI32 = AtomicI32::new(0);
static ACTIVE_CHILDREN: AtomicUsize = AtomicUsize::new(0);

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::Acquire)
}

pub fn interrupt_exit_code() -> i32 {
    let sig = INTERRUPTED_SIGNAL.load(Ordering::Acquire);
    if sig > 0 && sig < 128 {
        128 + sig
    } else {
        130
    }
}

#[cfg(unix)]
pub fn install_interrupt_handler() {
    extern "C" fn handle_signal(sig: libc::c_int) {
        if INTERRUPTED.swap(true, Ordering::AcqRel) {
            // SAFETY: second signal restores default disposition and re-raises.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::raise(sig);
            }
            return;
        }
        INTERRUPTED_SIGNAL.store(sig, Ordering::Release);
    }

    // SAFETY: handle_signal only touches lock-free atomics (and signal/raise on repeat).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

#[cfg(windows)]
pub fn install_interrupt_handler() {
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT,
    };

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
        if !matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
        ) {
            return 0;
        }
        if INTERRUPTED.swap(true, Ordering::AcqRel) {
            return 0;
        }
        INTERRUPTED_SIGNAL.store(2, Ordering::Release);
        if ACTIVE_CHILDREN.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while ACTIVE_CHILDREN.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        1
    }

    // SAFETY: console_ctrl_handler is a static extern "system" callback matching PHANDLER_ROUTINE.
    unsafe {
        SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
    }
}

#[cfg(not(any(unix, windows)))]
pub fn install_interrupt_handler() {}

struct ChildGuard {
    child: Option<Child>,
    out_handle: Option<JoinHandle<String>>,
    err_handle: Option<JoinHandle<String>>,
    active: bool,
}

impl ChildGuard {
    fn new(child: Child, out_handle: JoinHandle<String>, err_handle: JoinHandle<String>) -> Self {
        ACTIVE_CHILDREN.fetch_add(1, Ordering::AcqRel);
        Self {
            child: Some(child),
            out_handle: Some(out_handle),
            err_handle: Some(err_handle),
            active: true,
        }
    }

    fn clear_active(&mut self) {
        if self.active {
            ACTIVE_CHILDREN.fetch_sub(1, Ordering::AcqRel);
            self.active = false;
        }
    }

    fn join_readers(&mut self) -> (String, String) {
        let out = self
            .out_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let err = self
            .err_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (out, err)
    }

    fn reap_and_join(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.clear_active();
        let _ = self.join_readers();
    }

    fn finish(mut self, status: ExitStatus) -> (ExitStatus, String, String) {
        self.child = None;
        self.clear_active();
        let (out, err) = self.join_readers();
        (status, out, err)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.is_some() || self.out_handle.is_some() || self.err_handle.is_some() {
            self.reap_and_join();
        } else {
            self.clear_active();
        }
    }
}

pub fn is_cachedir_tag_error(detail: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)cachedir\.tag|invalid cache(?: directory)? tag|cache tag").unwrap()
    })
    .is_match(detail)
}

fn is_unrecognized_error(detail: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)unrecognized subcommand|unexpected argument|invalid value").unwrap()
    })
    .is_match(detail)
}

#[derive(Debug, Clone)]
pub enum UvError {
    NotFound(String),
    Timeout {
        args: Vec<String>,
        timeout: f64,
    },
    Failed {
        args: Vec<String>,
        code: i32,
        stderr: String,
    },
    Interrupted {
        args: Vec<String>,
    },
    InvalidTimeout(String),
}

impl std::fmt::Display for UvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UvError::NotFound(msg) | UvError::InvalidTimeout(msg) => write!(f, "{msg}"),
            UvError::Timeout { args, timeout } => write!(
                f,
                "`{}` did not finish within {timeout}s. Another uv process may be holding the cache lock; raise the limit with --timeout or UVCW_TIMEOUT.",
                args.join(" ")
            ),
            UvError::Interrupted { args } => {
                write!(f, "Interrupted while running `{}`.", args.join(" "))
            }
            UvError::Failed { args, code, stderr } => {
                let tail = stderr
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("no error output");
                write!(f, "`{}` exited {code}: {tail}", args.join(" "))
            }
        }
    }
}

impl std::error::Error for UvError {}

pub fn validate_timeout(timeout: f64) -> Result<f64, UvError> {
    if !timeout.is_finite() || timeout <= 0.0 || timeout > 9_223_372_036.0 {
        return Err(UvError::InvalidTimeout(
            "Timeout must be finite, positive and at most 9.22337e+09 seconds.".to_string(),
        ));
    }
    Ok(timeout)
}

#[derive(Debug, Clone)]
pub struct UvResult {
    pub args: Vec<String>,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl UvResult {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    pub fn unsupported(&self) -> bool {
        self.code != 0 && is_unrecognized_error(&self.stderr)
    }
}

#[derive(Debug, Clone)]
pub struct Uv {
    pub executable: PathBuf,
    pub cache_dir: Option<PathBuf>,
    pub timeout: f64,
    pub echo: bool,
}

impl Uv {
    pub fn discover(
        executable: Option<&str>,
        cache_dir: Option<PathBuf>,
        timeout: f64,
        echo: bool,
    ) -> Result<Self, UvError> {
        let timeout = validate_timeout(timeout)?;
        let env_uv = env::var("UVCW_UV").ok().filter(|s| !s.is_empty());
        let candidate = executable
            .filter(|s| !s.is_empty())
            .or(env_uv.as_deref())
            .unwrap_or("uv");

        let found = which::which(candidate).ok().or_else(|| {
            let p = Path::new(candidate);
            let has_sep = candidate.contains('/') || candidate.contains('\\');
            if has_sep && p.is_file() {
                Some(p.to_path_buf())
            } else {
                None
            }
        });

        let Some(path) = found else {
            return Err(UvError::NotFound(format!(
                "`{candidate}` was not found on PATH. Install uv (https://docs.astral.sh/uv/getting-started/installation/) or point UVCW_UV at the executable."
            )));
        };

        Ok(Self {
            executable: path,
            cache_dir,
            timeout,
            echo,
        })
    }

    fn argv(&self, args: &[&str]) -> Vec<String> {
        let mut argv = Vec::with_capacity(args.len() + 6);
        argv.push(self.executable.to_string_lossy().into_owned());
        for a in args {
            argv.push((*a).to_string());
        }
        argv.push("--color".to_string());
        argv.push("never".to_string());
        argv.push("--no-progress".to_string());
        if let Some(dir) = &self.cache_dir {
            argv.push("--cache-dir".to_string());
            argv.push(dir.to_string_lossy().into_owned());
        }
        argv
    }

    pub fn run(&self, args: &[&str], check: bool) -> Result<UvResult, UvError> {
        self.run_with_interrupt(args, check, &INTERRUPTED)
    }

    pub fn run_with_interrupt(
        &self,
        args: &[&str],
        check: bool,
        interrupt_flag: &AtomicBool,
    ) -> Result<UvResult, UvError> {
        let argv = self.argv(args);
        if interrupt_flag.load(Ordering::Acquire) {
            return Err(UvError::Interrupted { args: argv });
        }
        let mut cmd = Command::new(&self.executable);
        cmd.args(&argv[1..])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            UvError::NotFound(format!(
                "Could not execute `{}`: {e}",
                self.executable.display()
            ))
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let echo = self.echo;

        let out_handle = thread::spawn(move || pump(stdout, false));
        let err_handle = thread::spawn(move || pump(stderr, echo));
        let mut guard = ChildGuard::new(child, out_handle, err_handle);

        let deadline = Instant::now().checked_add(Duration::from_secs_f64(self.timeout));
        let status = loop {
            if interrupt_flag.load(Ordering::Acquire) {
                guard.reap_and_join();
                return Err(UvError::Interrupted { args: argv });
            }
            let wait_res = guard.child.as_mut().expect("child active").try_wait();
            match wait_res {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        guard.reap_and_join();
                        return Err(UvError::Timeout {
                            args: argv,
                            timeout: self.timeout,
                        });
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    guard.reap_and_join();
                    return Err(UvError::NotFound(format!(
                        "Could not wait on `{}`: {e}",
                        self.executable.display()
                    )));
                }
            }
        };

        let (status, out_text, err_text) = guard.finish(status);
        let code = status.code().unwrap_or(-1);
        let result = UvResult {
            args: argv.clone(),
            code,
            stdout: out_text,
            stderr: err_text,
        };
        if check && !result.ok() {
            return Err(UvError::Failed {
                args: argv,
                code: result.code,
                stderr: result.stderr,
            });
        }
        Ok(result)
    }

    pub fn version(&self) -> Result<String, UvError> {
        Ok(self.run(&["--version"], true)?.stdout.trim().to_string())
    }

    pub fn resolve_cache_dir(&self) -> Result<PathBuf, UvError> {
        let res = self.run(&["cache", "dir"], true)?;
        let last = res.stdout.lines().map(str::trim).rfind(|l| !l.is_empty());
        let Some(dir) = last else {
            return Err(UvError::Failed {
                args: self.argv(&["cache", "dir"]),
                code: 0,
                stderr: "uv cache dir returned empty output".to_string(),
            });
        };
        Ok(PathBuf::from(dir))
    }

    pub fn cache_size(&self) -> Result<Option<u64>, UvError> {
        let result = self.run(&["cache", "size", "--output-format", "machine"], false)?;
        if !result.ok() {
            if result.unsupported() {
                return Ok(None);
            }
            return Err(UvError::Failed {
                args: result.args,
                code: result.code,
                stderr: result.stderr,
            });
        }
        for line in result.stdout.lines().rev() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(trimmed.parse::<u64>().ok());
            }
        }
        Ok(None)
    }

    pub fn cache_clean(&self, package: &str) -> Result<UvResult, UvError> {
        self.run(&["cache", "clean", package], false)
    }

    pub fn cache_prune(&self, ci: bool) -> Result<UvResult, UvError> {
        if ci {
            self.run(&["cache", "prune", "--ci"], false)
        } else {
            self.run(&["cache", "prune"], false)
        }
    }
}

fn pump<R: std::io::Read>(stream: Option<R>, echo_stderr: bool) -> String {
    let Some(reader) = stream else {
        return String::new();
    };
    let mut buf = BufReader::new(reader);
    let mut sink = String::new();
    let mut bytes = Vec::new();
    loop {
        match buf.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&bytes);
                sink.push_str(&line);
                if echo_stderr && !is_noise(&line) {
                    let _ = std::io::stderr().write_all(&bytes);
                    let _ = std::io::stderr().flush();
                }
                bytes.clear();
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    sink
}

fn is_noise(line: &str) -> bool {
    line.contains("is experimental and may change without warning")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_validation_bounds() {
        assert!(validate_timeout(0.0).is_err());
        assert!(validate_timeout(-5.0).is_err());
        assert!(validate_timeout(f64::NAN).is_err());
        assert!(validate_timeout(f64::INFINITY).is_err());
        assert!(validate_timeout(9_223_372_037.0).is_err());
        assert_eq!(validate_timeout(900.0).unwrap(), 900.0);
        assert!(is_cachedir_tag_error(
            "error: Cache directory missing CACHEDIR.TAG"
        ));
        assert!(!is_cachedir_tag_error("error: permission denied"));
    }

    #[test]
    fn pump_preserves_lines_after_invalid_utf8() {
        let raw: &[u8] = b"warning: bad \xff\xfe bytes\n123456\n";
        let out = pump(Some(raw), false);
        assert!(out.contains("warning: bad "));
        assert!(out.contains('\u{fffd}'));
        assert!(out.ends_with("123456\n"));
    }
}
