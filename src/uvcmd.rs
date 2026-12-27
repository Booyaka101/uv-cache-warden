//! Thin subprocess wrapper around the `uv` executable.

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;

pub const DEFAULT_TIMEOUT: f64 = 900.0;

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
        let argv = self.argv(args);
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

        let deadline = Instant::now().checked_add(Duration::from_secs_f64(self.timeout));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(UvError::Timeout {
                            args: argv,
                            timeout: self.timeout,
                        });
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(UvError::NotFound(format!(
                        "Could not wait on `{}`: {e}",
                        self.executable.display()
                    )));
                }
            }
        };

        let out_text = out_handle.join().unwrap_or_default();
        let err_text = err_handle.join().unwrap_or_default();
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
    let mut line = String::new();
    while let Ok(n) = buf.read_line(&mut line) {
        if n == 0 {
            break;
        }
        sink.push_str(&line);
        if echo_stderr && !is_noise(&line) {
            let _ = std::io::stderr().write_all(line.as_bytes());
            let _ = std::io::stderr().flush();
        }
        line.clear();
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
}
