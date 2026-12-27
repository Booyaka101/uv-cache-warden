//! Locate uv's cache directory and confirm it holds recognizable uv buckets.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::uvcmd::{Uv, UvError};

pub const BUCKET_PREFIXES: &[&str] = &[
    "archive",
    "binaries",
    "builds",
    "environments",
    "files",
    "flat-index",
    "git",
    "interpreter",
    "osv",
    "python",
    "sdists",
    "simple",
    "wheels",
];

pub const NAME_INDEXED: &[&str] = &["wheels", "sdists", "simple"];
pub const METADATA_BUCKETS: &[&str] = &["simple"];
pub const PROTECTED_PREFIXES: &[&str] = &["python", "osv"];
pub const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

fn bucket_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([a-z][a-z-]*)-v(\d+)$").unwrap())
}

#[derive(Debug, Clone)]
pub struct DiscoveryError(pub String);

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for DiscoveryError {}

#[derive(Debug, Clone)]
pub struct CacheLayout {
    pub root: PathBuf,
    pub source: String,
    pub buckets: BTreeMap<String, PathBuf>,
    pub bucket_names: BTreeMap<String, String>,
    pub unknown: Vec<String>,
    pub obsolete_buckets: Vec<String>,
}

impl CacheLayout {
    pub fn path(&self, prefix: &str) -> Option<&Path> {
        self.buckets.get(prefix).map(PathBuf::as_path)
    }
}

pub fn is_known_bucket(prefix: &str) -> bool {
    BUCKET_PREFIXES.contains(&prefix)
}

pub fn check_cachedir_tag(root: &Path) -> (&'static str, String) {
    let tag = root.join("CACHEDIR.TAG");
    let meta = match fs::symlink_metadata(&tag) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                "missing",
                format!("CACHEDIR.TAG is missing in {}", root.display()),
            );
        }
        Err(e) => {
            return ("invalid", format!("cannot stat CACHEDIR.TAG: {e}"));
        }
    };
    if meta.file_type().is_symlink() {
        return (
            "invalid",
            "CACHEDIR.TAG must be a regular file, not a symlink".to_string(),
        );
    }
    if !meta.file_type().is_file() {
        return ("invalid", "CACHEDIR.TAG is not a regular file".to_string());
    }
    let mut file = match fs::File::open(&tag) {
        Ok(f) => f,
        Err(e) => return ("invalid", format!("cannot read CACHEDIR.TAG: {e}")),
    };
    let mut buf = vec![0u8; CACHEDIR_TAG_SIGNATURE.len()];
    let mut read = 0;
    while read < buf.len() {
        match file.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) => return ("invalid", format!("cannot read CACHEDIR.TAG: {e}")),
        }
    }
    if &buf[..read] != CACHEDIR_TAG_SIGNATURE {
        return (
            "invalid",
            "CACHEDIR.TAG does not match the standard signature".to_string(),
        );
    }
    ("ok", "valid CACHEDIR.TAG present".to_string())
}

pub fn bucket_prefix(name: &str) -> Option<&str> {
    bucket_re()
        .captures(name)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let drive = env::var_os("HOMEDRIVE")?;
                let path = env::var_os("HOMEPATH")?;
                let mut p = PathBuf::from(drive);
                p.push(path);
                Some(p)
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

pub fn candidate_dirs() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Some(val) = env::var_os("UVCW_CACHE_DIR").filter(|v| !v.is_empty()) {
        out.push(("$UVCW_CACHE_DIR".to_string(), PathBuf::from(val)));
    }
    if let Some(val) = env::var_os("UV_CACHE_DIR").filter(|v| !v.is_empty()) {
        out.push(("$UV_CACHE_DIR".to_string(), PathBuf::from(val)));
    }
    if let Some(val) = env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        out.push((
            "$XDG_CACHE_HOME/uv".to_string(),
            PathBuf::from(val).join("uv"),
        ));
    }
    let home = home_dir();
    let local_appdata = env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    if cfg!(windows) {
        if let Some(la) = local_appdata {
            out.push((
                "%LOCALAPPDATA%\\uv\\cache".to_string(),
                la.join("uv").join("cache"),
            ));
        }
        if let Some(h) = home {
            out.push(("~/.cache/uv".to_string(), h.join(".cache").join("uv")));
        }
    } else {
        if let Some(h) = home {
            out.push(("~/.cache/uv".to_string(), h.join(".cache").join("uv")));
        }
        if let Some(la) = local_appdata {
            out.push((
                "%LOCALAPPDATA%\\uv\\cache".to_string(),
                la.join("uv").join("cache"),
            ));
        }
    }
    out
}

pub fn discover_cache_dir(
    uv: Option<&Uv>,
    override_dir: Option<&Path>,
) -> Result<(PathBuf, String), Box<dyn std::error::Error>> {
    if let Some(dir) = override_dir {
        return Ok((dir.to_path_buf(), "--cache-dir".to_string()));
    }
    if let Some(val) = env::var_os("UVCW_CACHE_DIR").filter(|v| !v.is_empty()) {
        return Ok((PathBuf::from(val), "$UVCW_CACHE_DIR".to_string()));
    }
    if let Some(u) = uv {
        match u.resolve_cache_dir() {
            Ok(resolved) if !resolved.as_os_str().is_empty() => {
                return Ok((resolved, "uv cache dir".to_string()));
            }
            Err(UvError::Failed { .. }) => {}
            Err(e) => return Err(Box::new(e)),
            _ => {}
        }
    }
    for (source, path) in candidate_dirs() {
        if path.is_dir() {
            return Ok((path, source));
        }
    }
    Err(Box::new(DiscoveryError(
        "Could not locate uv's cache. Tried `uv cache dir` and the documented fallbacks ($UV_CACHE_DIR, $XDG_CACHE_HOME/uv, ~/.cache/uv, %LOCALAPPDATA%\\uv\\cache). Pass --cache-dir explicitly.".to_string(),
    )))
}

pub fn load_layout(
    root: &Path,
    source: &str,
    allow_empty: bool,
) -> Result<CacheLayout, DiscoveryError> {
    if !root.exists() {
        return Err(DiscoveryError(format!(
            "Cache directory does not exist: {}",
            root.display()
        )));
    }
    if !root.is_dir() {
        return Err(DiscoveryError(format!(
            "Cache path is not a directory: {}",
            root.display()
        )));
    }
    let resolved = fs::canonicalize(root).map_err(|e| {
        DiscoveryError(format!(
            "Cannot inspect cache directory {}: {e}",
            root.display()
        ))
    })?;
    if resolved.parent().is_none() || resolved.parent() == Some(resolved.as_path()) {
        return Err(DiscoveryError(format!(
            "Refusing to treat a filesystem root as a cache: {}",
            resolved.display()
        )));
    }
    if let Some(home_resolved) = home_dir().and_then(|h| fs::canonicalize(h).ok()) {
        if resolved == home_resolved {
            return Err(DiscoveryError(format!(
                "Refusing to treat your home directory as a cache: {}",
                resolved.display()
            )));
        }
    }

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let rd = fs::read_dir(root).map_err(|e| {
        DiscoveryError(format!(
            "Cannot read cache directory {}: {e}",
            root.display()
        ))
    })?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_dir() {
                entries.push((name, path));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut buckets: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut bucket_names: BTreeMap<String, String> = BTreeMap::new();
    let mut bucket_versions: HashMap<String, u64> = HashMap::new();
    let mut seen_known: HashMap<String, Vec<String>> = HashMap::new();
    let mut unknown: Vec<String> = Vec::new();

    for (name, path) in entries {
        let Some(caps) = bucket_re().captures(&name) else {
            continue;
        };
        let prefix = caps[1].to_string();
        let version: u64 = caps[2].parse().unwrap_or(0);
        if !is_known_bucket(&prefix) {
            unknown.push(name);
            continue;
        }
        seen_known
            .entry(prefix.clone())
            .or_default()
            .push(name.clone());
        let replace = bucket_versions
            .get(&prefix)
            .is_none_or(|prev| version >= *prev);
        if replace {
            buckets.insert(prefix.clone(), path);
            bucket_names.insert(prefix.clone(), name);
            bucket_versions.insert(prefix, version);
        }
    }

    let mut obsolete_buckets = Vec::new();
    for (prefix, names) in seen_known {
        let active = bucket_names.get(&prefix).map(String::as_str);
        for name in names {
            if Some(name.as_str()) != active {
                obsolete_buckets.push(name);
            }
        }
    }
    obsolete_buckets.sort();

    if buckets.is_empty() && !allow_empty {
        return Err(DiscoveryError(format!(
            "{} contains no uv cache buckets (expected directories such as wheels-v*, sdists-v* or archive-v*). Refusing to touch it.",
            root.display()
        )));
    }

    Ok(CacheLayout {
        root: root.to_path_buf(),
        source: source.to_string(),
        buckets,
        bucket_names,
        unknown,
        obsolete_buckets,
    })
}
