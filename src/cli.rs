//! CLI argument parsing, subcommand dispatch, and exit codes.
//!
//! Exit codes: `0` success, `1` error/bad arguments/failed doctor check,
//! `2` still over budget when `--fail-over` was passed.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::Value;

use crate::discovery::{discover_cache_dir, load_layout, CacheLayout};
use crate::doctor;
use crate::gc::{self, RunOptions};
use crate::report::{self, SortOrder, DEFAULT_TOP};
use crate::sizing::{parse_duration, parse_size};
use crate::style::{Progress, Style};
use crate::uvcmd::{interrupt_exit_code, is_interrupted, validate_timeout, Uv, DEFAULT_TIMEOUT};
use crate::VERSION;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_OVER_BUDGET: i32 = 2;

const PROG: &str = "uvcw";

#[derive(Parser, Debug)]
#[command(
    name = "uvcw",
    version = VERSION,
    about = "Enforce a size budget on Astral uv's package cache.",
    after_help = "quickstart:\n  uvcw doctor\n  uvcw report\n  uvcw gc --max-size 10GB --dry-run\n\nEvery deletion is performed by uv itself (`uv cache clean`, `uv cache prune`);\nuvcw never unlinks a cache file. Defaults can also be set through UVCW_CACHE_DIR,\nUVCW_UV, UVCW_TIMEOUT, UVCW_MAX_SIZE, UVCW_MIN_FREE, UVCW_MIN_AGE and UVCW_KEEP."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Args, Debug, Clone)]
struct CommonArgs {
    /// Never colourise output. NO_COLOR does the same.
    #[arg(long)]
    no_color: bool,
    /// Cache directory to inspect. Defaults to `uv cache dir`.
    #[arg(long, value_name = "PATH")]
    cache_dir: Option<PathBuf>,
    /// Path to the uv executable.
    #[arg(long, value_name = "PATH")]
    uv: Option<String>,
    /// Also write the JSON result to this file, so a run can log text and emit data.
    #[arg(long, value_name = "PATH")]
    json_file: Option<String>,
    /// Seconds to wait for a uv subprocess.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum SortArg {
    Size,
    Age,
    Name,
}

impl From<SortArg> for SortOrder {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Size => SortOrder::Size,
            SortArg::Age => SortOrder::Age,
            SortArg::Name => SortOrder::Name,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Per-package size breakdown with last-access times.
    Report {
        #[command(flatten)]
        common: CommonArgs,
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
        /// Show only the first N packages.
        #[arg(long, value_name = "N", value_parser = parse_positive_usize)]
        top: Option<usize>,
        /// Show every package, however long the table.
        #[arg(long)]
        all: bool,
        /// Order packages by size (default), by age (coldest first) or by name.
        #[arg(long, value_enum, default_value_t = SortArg::Size)]
        sort: SortArg,
        /// Show a per-bucket size and role breakdown below the package table.
        #[arg(long)]
        buckets: bool,
    },
    /// Evict least-recently-used packages until the cache fits a budget.
    Gc {
        #[command(flatten)]
        common: CommonArgs,
        /// Cache size budget, e.g. 10GB, 4GiB or a byte count.
        #[arg(long, value_name = "SIZE")]
        max_size: Option<String>,
        /// Evict until at least this much space is free on the cache's filesystem.
        #[arg(long, value_name = "SIZE")]
        min_free: Option<String>,
        /// Never clean a package used more recently than this, e.g. 7d, 12h.
        #[arg(long, value_name = "DURATION")]
        min_age: Option<String>,
        /// Never clean matching packages (normalized name or glob). Repeatable and comma-separated.
        #[arg(long, value_name = "PKG")]
        keep: Vec<String>,
        /// Print the eviction list and run no mutating uv command.
        #[arg(long)]
        dry_run: bool,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Exit 2 if the cache is still over budget afterwards.
        #[arg(long)]
        fail_over: bool,
        /// Skip both initial and final `uv cache prune` stages.
        #[arg(long)]
        no_prune: bool,
    },
    /// Report the cache location, uv version, buckets and sizing accuracy.
    Doctor {
        #[command(flatten)]
        common: CommonArgs,
        /// Emit JSON instead of text.
        #[arg(long)]
        json: bool,
    },
}

fn parse_positive_usize(text: &str) -> Result<usize, String> {
    let val = text
        .parse::<usize>()
        .map_err(|_| format!("'{text}' is not a whole number"))?;
    if val < 1 {
        return Err("must be 1 or more".to_string());
    }
    Ok(val)
}

pub fn run_from_env() -> i32 {
    run_args(env::args_os())
}

pub fn run_args<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return EXIT_OK;
            }
            let _ = err.print();
            return EXIT_ERROR;
        }
    };
    let Some(cmd) = cli.command else {
        let help = Cli::try_parse_from([PROG, "--help"]).unwrap_err();
        let _ = help.print();
        return EXIT_ERROR;
    };

    match dispatch(cmd) {
        Ok(code) => code,
        Err(msg) => fail(&msg),
    }
}

fn dispatch(cmd: Command) -> Result<i32, String> {
    match cmd {
        Command::Report {
            common,
            json,
            top,
            all,
            sort,
            buckets,
        } => {
            validate_json_file(common.json_file.as_deref())?;
            let style = make_style(common.no_color, json);
            let (uv, layout) = open(&common, !json)?;
            let mut progress = Progress::new(!json);
            let res = report::scan(&layout, Some(&uv), Some(&mut progress), None, false)
                .map_err(|e| e.to_string());
            progress.finish();
            let scan = res?;
            let sort_order: SortOrder = sort.into();
            let text_top = if all || json {
                None
            } else if top.is_some() {
                top
            } else if io::stdout().is_terminal() {
                Some(DEFAULT_TOP)
            } else {
                None
            };
            let json_top = if all { None } else { top };
            let payload = report::to_json_value(&scan, json_top, sort_order);
            let text = report::render(&scan, text_top, sort_order, &style, buckets);
            emit(json, common.json_file.as_deref(), &payload, &text)?;
            Ok(EXIT_OK)
        }
        Command::Gc {
            common,
            max_size,
            min_free,
            min_age,
            keep,
            dry_run,
            json,
            fail_over,
            no_prune,
        } => {
            validate_json_file(common.json_file.as_deref())?;
            let style = make_style(common.no_color, json);
            let env_max = env::var("UVCW_MAX_SIZE").ok().filter(|s| !s.is_empty());
            let env_free = env::var("UVCW_MIN_FREE").ok().filter(|s| !s.is_empty());
            let raw_size = max_size.or(env_max);
            let raw_free = min_free.or(env_free);
            if raw_size.is_none() && raw_free.is_none() {
                return Err(
                    "give a budget: --max-size 10GB, --min-free 20GB, or both (UVCW_MAX_SIZE / UVCW_MIN_FREE also work)"
                        .to_string(),
                );
            }
            let max_bytes = match raw_size {
                Some(ref s) => Some(parse_size(s)?),
                None => None,
            };
            let free_bytes = match raw_free {
                Some(ref s) => Some(parse_size(s)?),
                None => None,
            };
            let env_age = env::var("UVCW_MIN_AGE").ok().filter(|s| !s.is_empty());
            let min_age_secs = match min_age.or(env_age) {
                Some(ref s) => parse_duration(s)?,
                None => 0.0,
            };
            let env_keep = env::var("UVCW_KEEP").ok();
            let keep_list = resolve_keep(keep, env_keep.as_deref());

            let (uv, layout) = open(&common, !json)?;
            let mut progress = Progress::new(!json);
            let opts = RunOptions {
                max_size: max_bytes,
                min_free: free_bytes,
                min_age: min_age_secs,
                keep: &keep_list,
                dry_run,
                prune: !no_prune,
                style: &style,
            };
            let header_cb = |text: &str| {
                let mut out = io::stdout().lock();
                let _ = writeln!(out, "{text}");
                let _ = out.flush();
            };
            let res = gc::run(
                &layout,
                &uv,
                &opts,
                Some(&mut progress),
                if json { None } else { Some(&header_cb) },
            )
            .map_err(|e| e.to_string());
            progress.finish();
            let result = res?;
            let payload = gc::to_json_value(&result);
            let text = gc::render(&result, &style, json);
            emit(json, common.json_file.as_deref(), &payload, &text)?;
            if fail_over && result.over_budget() {
                Ok(EXIT_OVER_BUDGET)
            } else {
                Ok(EXIT_OK)
            }
        }
        Command::Doctor { common, json } => {
            validate_json_file(common.json_file.as_deref())?;
            let style = make_style(common.no_color, json);
            let timeout = resolve_timeout(common.timeout)?;
            let mut progress = Progress::new(!json);
            let diag = doctor::diagnose(
                common.cache_dir.as_deref(),
                common.uv.as_deref(),
                Some(&mut progress),
                timeout,
            );
            progress.finish();
            if is_interrupted() {
                return Ok(interrupt_exit_code());
            }
            let payload = diag.to_json_value();
            let text = doctor::render(&diag, &style);
            emit(json, common.json_file.as_deref(), &payload, &text)?;
            Ok(if diag.failed() { EXIT_ERROR } else { EXIT_OK })
        }
    }
}

fn validate_json_file(json_file: Option<&str>) -> Result<(), String> {
    let Some(raw) = json_file else {
        return Ok(());
    };
    if raw.trim().is_empty() {
        return Err("--json-file path must not be empty".to_string());
    }
    let target = Path::new(raw);
    if target.exists() && target.is_dir() {
        return Err(format!(
            "--json-file path is a directory: {}",
            target.display()
        ));
    }
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.exists() {
        return Err(format!(
            "--json-file parent directory does not exist: {}",
            parent.display()
        ));
    }
    if !parent.is_dir() {
        return Err(format!(
            "--json-file parent is not a directory: {}",
            parent.display()
        ));
    }
    if target.exists() {
        fs::OpenOptions::new()
            .write(true)
            .open(target)
            .map_err(|e| format!("--json-file is not writable ({}): {e}", target.display()))?;
        return Ok(());
    }
    tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        format!(
            "--json-file parent directory is not writable ({}): {e}",
            parent.display()
        )
    })?;
    Ok(())
}

fn resolve_timeout(flag: Option<f64>) -> Result<f64, String> {
    if let Some(t) = flag {
        return validate_timeout(t).map_err(|e| e.to_string());
    }
    if let Ok(raw) = env::var("UVCW_TIMEOUT") {
        if !raw.is_empty() {
            let parsed = raw
                .parse::<f64>()
                .map_err(|_| format!("UVCW_TIMEOUT must be a number of seconds, got '{raw}'"))?;
            return validate_timeout(parsed).map_err(|e| e.to_string());
        }
    }
    Ok(DEFAULT_TIMEOUT)
}

fn open(common: &CommonArgs, echo: bool) -> Result<(Uv, CacheLayout), String> {
    let timeout = resolve_timeout(common.timeout)?;
    let mut uv =
        Uv::discover(common.uv.as_deref(), None, timeout, echo).map_err(|e| e.to_string())?;
    let (root, source) =
        discover_cache_dir(Some(&uv), common.cache_dir.as_deref()).map_err(|e| e.to_string())?;
    let layout = load_layout(&root, &source, false).map_err(|e| e.to_string())?;
    uv.cache_dir = Some(layout.root.clone());
    Ok((uv, layout))
}

fn make_style(no_color: bool, json: bool) -> Style {
    if no_color || json {
        Style::new(false)
    } else {
        Style::detect()
    }
}

fn emit(json: bool, json_file: Option<&str>, payload: &Value, text: &str) -> Result<(), String> {
    let rendered_json =
        serde_json::to_string_pretty(payload).map_err(|e| format!("JSON encode error: {e}"))?;
    let mut out = io::stdout().lock();
    if json {
        writeln!(out, "{rendered_json}").map_err(|e| format!("stdout error: {e}"))?;
    } else {
        writeln!(out, "{text}").map_err(|e| format!("stdout error: {e}"))?;
    }
    if let Some(path) = json_file {
        fs::write(path, format!("{rendered_json}\n"))
            .map_err(|e| format!("filesystem error: {e}"))?;
    }
    Ok(())
}

fn resolve_keep(keep: Vec<String>, env_keep: Option<&str>) -> Vec<String> {
    if !keep.is_empty() {
        return keep.iter().flat_map(|raw| split_env(raw)).collect();
    }
    env_keep.map(split_env).unwrap_or_default()
}

fn split_env(value: &str) -> Vec<String> {
    value
        .replace(';', ",")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn fail(message: &str) -> i32 {
    let _ = writeln!(io::stderr(), "{PROG}: error: {message}");
    if is_interrupted() {
        interrupt_exit_code()
    } else {
        EXIT_ERROR
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn keep_flag_overrides_env() {
        assert_eq!(
            resolve_keep(vec!["numpy".to_string()], Some("torch,scipy")),
            vec!["numpy".to_string()]
        );
        assert_eq!(
            resolve_keep(vec!["numpy,pandas".to_string()], Some("torch")),
            vec!["numpy".to_string(), "pandas".to_string()]
        );
        assert_eq!(
            resolve_keep(vec![String::new()], Some("torch")),
            Vec::<String>::new()
        );
        assert_eq!(
            resolve_keep(Vec::new(), Some("torch; nvidia-*")),
            vec!["torch".to_string(), "nvidia-*".to_string()]
        );
        assert_eq!(resolve_keep(Vec::new(), None), Vec::<String>::new());
    }

    #[test]
    fn validate_json_file_checks_real_writability() {
        let tmp = tempdir().unwrap();
        let file = tmp.path().join("out.json");
        fs::write(&file, b"existing").unwrap();
        assert!(validate_json_file(file.to_str()).is_ok());
        assert_eq!(fs::read(&file).unwrap(), b"existing");

        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms).unwrap();
        let is_root = cfg!(unix) && env::var("USER").as_deref() == Ok("root");
        if !is_root {
            assert!(validate_json_file(file.to_str()).is_err());
        }
        let mut restore = fs::metadata(&file).unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            restore.set_mode(0o644);
        }
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        {
            restore.set_readonly(false);
        }
        let _ = fs::set_permissions(&file, restore);
    }
}
