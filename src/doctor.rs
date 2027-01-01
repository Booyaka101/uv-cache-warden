//! Environment diagnostics for uv, cache layout, CACHEDIR.TAG, parity, and access times.

use std::collections::BTreeMap;
use std::env;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::discovery::{check_cachedir_tag, discover_cache_dir, load_layout, PROTECTED_PREFIXES};
use crate::report;
use crate::sizing::{format_size, POSIX};
use crate::style::{labelled, Progress, Style};
use crate::uvcmd::{is_interrupted, Uv};
use crate::VERSION;

pub const OK: &str = "ok";
pub const WARN: &str = "warn";
pub const FAIL: &str = "fail";

fn uv_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(\d+)\.(\d+)\.(\d+)\b").unwrap())
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    pub status: String,
    pub detail: String,
    pub extra: Map<String, Value>,
}

impl Check {
    pub fn as_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".into(), json!(self.name));
        map.insert("status".into(), json!(self.status));
        map.insert("detail".into(), json!(self.detail));
        for (k, v) in &self.extra {
            map.insert(k.clone(), v.clone());
        }
        Value::Object(map)
    }
}

#[derive(Debug, Default)]
pub struct Diagnosis {
    pub checks: Vec<Check>,
}

impl Diagnosis {
    pub fn add(&mut self, name: &str, status: &str, detail: String, extra: Map<String, Value>) {
        self.checks.push(Check {
            name: name.to_string(),
            status: status.to_string(),
            detail,
            extra,
        });
    }

    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.status == FAIL)
    }

    pub fn to_json_value(&self) -> Value {
        #[derive(Serialize)]
        struct Payload<'a> {
            schema_version: u32,
            uvcw_version: &'a str,
            healthy: bool,
            checks: Vec<Value>,
        }
        serde_json::to_value(Payload {
            schema_version: 1,
            uvcw_version: VERSION,
            healthy: !self.failed(),
            checks: self.checks.iter().map(Check::as_json).collect(),
        })
        .expect("doctor JSON serializes")
    }
}

fn parse_uv_version(raw: Option<&str>) -> Option<(u64, u64, u64)> {
    let caps = uv_version_re().captures(raw?)?;
    Some((
        caps[1].parse().ok()?,
        caps[2].parse().ok()?,
        caps[3].parse().ok()?,
    ))
}

/// Formats the Windows `NtfsDisableLastAccessUpdate` DWORD per MS-FSA bitfield rules:
/// bit 0 (`0x1`) disables updates, bit 1 (`0x2`) selects system-managed vs user-managed,
/// and bit 31 (`0x80000000`) marks extended bitfield flags initialized.
pub fn format_ntfs_last_access_policy(data: u32) -> String {
    let updates = if (data & 0x1) != 0 {
        "updates disabled"
    } else {
        "updates enabled"
    };
    let managed = if (data & 0x2) != 0 {
        "system-managed"
    } else {
        "user-managed"
    };
    format!("NtfsDisableLastAccessUpdate=0x{data:08x} ({managed}, {updates})")
}

#[cfg(any(target_os = "macos", test))]
const MACOS_MNT_NOATIME: u32 = 0x1000_0000;
#[cfg(any(target_os = "macos", test))]
const MACOS_MNT_STRICTATIME: u32 = 0x8000_0000;

#[cfg(any(not(windows), test))]
fn format_mount_atime_policy(dev: &str, point: &str, opts: &[&str]) -> String {
    let shown = if opts.is_empty() {
        "default atime options".to_string()
    } else {
        opts.join(",")
    };
    format!("{dev} mounted at {point} with {shown}")
}

#[cfg(any(target_os = "macos", test))]
pub fn format_macos_atime_policy(dev: &str, point: &str, flags: u32) -> String {
    let mut opts = Vec::new();
    if (flags & MACOS_MNT_NOATIME) != 0 {
        opts.push("noatime");
    }
    if (flags & MACOS_MNT_STRICTATIME) != 0 {
        opts.push("strictatime");
    }
    format_mount_atime_policy(dev, point, &opts)
}

#[cfg(windows)]
pub fn atime_policy(_path: &Path) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    let subkey: Vec<u16> = "SYSTEM\\CurrentControlSet\\Control\\FileSystem\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "NtfsDisableLastAccessUpdate\0".encode_utf16().collect();
    let mut hkey = std::ptr::null_mut();
    // SAFETY: NUL-terminated static strings and read-only registry query.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut data: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            (&mut data as *mut u32).cast::<u8>(),
            &mut size,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return None;
        }
        Some(format_ntfs_last_access_policy(data))
    }
}

#[cfg(target_os = "macos")]
pub fn atime_policy(path: &Path) -> Option<String> {
    use std::ffi::{CStr, CString};
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let c_path = CString::new(canonical.as_os_str().as_bytes()).ok()?;
    // SAFETY: c_path is NUL-terminated and statfs fills the out buffer on 0 return.
    unsafe {
        let mut stat: MaybeUninit<libc::statfs> = MaybeUninit::zeroed();
        if libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        let stat = stat.assume_init();
        let dev = CStr::from_ptr(stat.f_mntfromname.as_ptr())
            .to_string_lossy()
            .into_owned();
        let point = CStr::from_ptr(stat.f_mntonname.as_ptr())
            .to_string_lossy()
            .into_owned();
        Some(format_macos_atime_policy(&dev, &point, stat.f_flags))
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
pub fn atime_policy(path: &Path) -> Option<String> {
    proc_mounts_atime_policy(path, "/proc/self/mounts")
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn proc_mounts_atime_policy(path: &Path, mounts_path: &str) -> Option<String> {
    let text = std::fs::read_to_string(mounts_path).ok()?;
    let here = std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut best: Option<(String, String, String)> = None;
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        let point = unescape_mount(fields[1]);
        let under = here == point || here.starts_with(&format!("{}/", point.trim_end_matches('/')));
        if under && best.as_ref().is_none_or(|b| point.len() > b.1.len()) {
            best = Some((unescape_mount(fields[0]), point, fields[3].to_string()));
        }
    }
    let (dev, point, opts_raw) = best?;
    let opts: Vec<&str> = opts_raw
        .split(',')
        .filter(|o| matches!(*o, "noatime" | "relatime" | "strictatime"))
        .collect();
    Some(format_mount_atime_policy(&dev, &point, &opts))
}

#[cfg(any(all(not(windows), not(target_os = "macos")), test))]
fn unescape_mount(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let val =
                (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(val as char);
            i += 4;
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn extra_map<const N: usize>(items: [(&str, Value); N]) -> Map<String, Value> {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn diagnose(
    cache_dir: Option<&Path>,
    uv_path: Option<&str>,
    progress: Option<&mut Progress>,
    timeout: f64,
) -> Diagnosis {
    let mut result = Diagnosis::default();
    let plat = format!("{}-{}", env::consts::OS, env::consts::ARCH);
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    result.add(
        "uv-cache-warden",
        OK,
        format!("{VERSION} ({plat})"),
        extra_map([
            ("version", json!(VERSION)),
            ("platform", json!(plat)),
            ("executable", json!(exe)),
        ]),
    );

    let mut uv_opt: Option<Uv> = None;
    let mut uv_version_str: Option<String> = None;
    match Uv::discover(uv_path, None, timeout, false) {
        Ok(u) => match u.version() {
            Ok(ver) => {
                result.add(
                    "uv",
                    OK,
                    format!("{ver} at {}", u.executable.display()),
                    extra_map([("path", json!(u.executable.to_string_lossy().into_owned()))]),
                );
                uv_version_str = Some(ver);
                uv_opt = Some(u);
            }
            Err(e) => {
                result.add("uv", FAIL, e.to_string(), Map::new());
                if is_interrupted() {
                    return result;
                }
            }
        },
        Err(e) => {
            result.add("uv", FAIL, e.to_string(), Map::new());
            if is_interrupted() {
                return result;
            }
        }
    }

    let (root, source) = match discover_cache_dir(uv_opt.as_ref(), cache_dir) {
        Ok(pair) => pair,
        Err(e) => {
            result.add("cache directory", FAIL, e.to_string(), Map::new());
            return result;
        }
    };
    result.add(
        "cache directory",
        OK,
        format!("{} (from {source})", root.display()),
        extra_map([("path", json!(root.to_string_lossy().into_owned()))]),
    );

    let layout = match load_layout(&root, &source, false) {
        Ok(l) => l,
        Err(e) => {
            result.add("cache layout", FAIL, e.to_string(), Map::new());
            return result;
        }
    };
    if let Some(u) = uv_opt.as_mut() {
        u.cache_dir = Some(layout.root.clone());
    }

    let mut found: Vec<String> = layout.bucket_names.values().cloned().collect();
    found.sort();
    result.add(
        "buckets",
        OK,
        found.join(", "),
        extra_map([("found", json!(found))]),
    );
    if !layout.unknown.is_empty() {
        let mut names = layout.unknown.clone();
        names.sort();
        result.add(
            "unknown buckets",
            WARN,
            format!(
                "{} look like uv buckets but are not ones this version knows. Their bytes count toward the total and are never attributed.",
                names.join(", ")
            ),
            extra_map([("names", json!(names))]),
        );
    }
    if !layout.obsolete_buckets.is_empty() {
        result.add(
            "obsolete buckets",
            WARN,
            format!(
                "{} are older bucket generations left behind by an earlier uv version. `uv cache prune` reclaims them.",
                layout.obsolete_buckets.join(", ")
            ),
            extra_map([("names", json!(layout.obsolete_buckets))]),
        );
    }

    let scan = match report::scan(&layout, uv_opt.as_ref(), progress, None, false) {
        Ok(s) => s,
        Err(e) => {
            result.add("cache scan", FAIL, e.to_string(), Map::new());
            return result;
        }
    };

    let (tag_status, tag_detail) = check_cachedir_tag(&layout.root);
    let nonempty = scan.total.files > 0 || scan.total.dirs > 1 || !layout.buckets.is_empty();
    let parsed_uv = parse_uv_version(scan.uv_version.as_deref().or(uv_version_str.as_deref()));
    if tag_status == "ok" {
        result.add(
            "CACHEDIR.TAG",
            OK,
            tag_detail,
            extra_map([("tag_status", json!(tag_status))]),
        );
    } else if !nonempty {
        result.add(
            "CACHEDIR.TAG",
            OK,
            format!("{tag_detail} (cache is empty)"),
            extra_map([("tag_status", json!(tag_status))]),
        );
    } else {
        let st = if parsed_uv.is_some_and(|v| v >= (0, 14, 0)) {
            FAIL
        } else {
            WARN
        };
        result.add(
            "CACHEDIR.TAG",
            st,
            format!(
                "{tag_detail}; uv >= 0.14 requires a valid CACHEDIR.TAG in non-empty cache directories when running without --force."
            ),
            extra_map([("tag_status", json!(tag_status))]),
        );
    }

    if scan.stat_errors > 0 {
        result.add(
            "scan errors",
            WARN,
            format!(
                "{} path(s) could not be read or stat'd (permissions or path length); reported totals may be lower than actual disk usage.",
                scan.stat_errors
            ),
            extra_map([("stat_errors", json!(scan.stat_errors))]),
        );
    }

    let mut inv_items: Vec<(&String, u64)> = scan
        .buckets
        .iter()
        .map(|(k, u)| (k, u.disk_bytes))
        .collect();
    inv_items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let inventory = inv_items
        .iter()
        .map(|(name, bytes)| {
            let display = layout
                .bucket_names
                .get(*name)
                .map(String::as_str)
                .unwrap_or(name.as_str());
            format!("{display} {}", format_size(*bytes))
        })
        .collect::<Vec<_>>()
        .join("  ");
    let bucket_map: BTreeMap<String, u64> = scan
        .buckets
        .iter()
        .map(|(k, u)| {
            let display = layout
                .bucket_names
                .get(k)
                .cloned()
                .unwrap_or_else(|| k.clone());
            (display, u.disk_bytes)
        })
        .collect();
    result.add(
        "bucket sizes",
        OK,
        if inventory.is_empty() {
            "empty".to_string()
        } else {
            inventory
        },
        extra_map([("buckets", json!(bucket_map))]),
    );

    let mut protected_sorted = PROTECTED_PREFIXES.to_vec();
    protected_sorted.sort();
    result.add(
        "packages",
        OK,
        format!(
            "{} attributed, {} unattributed, {} protected ({})",
            scan.packages.len(),
            format_size(scan.unattributed.disk_bytes),
            format_size(scan.protected.disk_bytes),
            protected_sorted.join(", ")
        ),
        extra_map([
            ("count", json!(scan.packages.len())),
            ("unattributed_bytes", json!(scan.unattributed.disk_bytes)),
            ("protected_bytes", json!(scan.protected.disk_bytes)),
        ]),
    );

    match scan.uv_cache_size {
        None => {
            let st = if scan.uv_consulted { WARN } else { OK };
            let detail = if scan.uv_consulted {
                "this uv has no `cache size --output-format machine`; totals come from our own walk"
            } else {
                "not checked (uv unavailable)"
            };
            result.add(
                "reconciliation",
                st,
                detail.to_string(),
                extra_map([("uv_cache_size_bytes", Value::Null)]),
            );
        }
        Some(uv_sz) => {
            let delta = scan.reconciliation_delta().unwrap_or(0.0);
            let st = if delta <= 0.02 { OK } else { WARN };
            result.add(
                "reconciliation",
                st,
                format!(
                    "uvcw {} vs `uv cache size` {} ({:.2}%)",
                    format_size(scan.total.disk_bytes),
                    format_size(uv_sz),
                    delta * 100.0
                ),
                extra_map([
                    ("uvcw_bytes", json!(scan.total.disk_bytes)),
                    ("uv_cache_size_bytes", json!(uv_sz)),
                    ("delta", json!(delta)),
                ]),
            );
        }
    }

    result.add(
        "hardlinks",
        OK,
        format!(
            "{} of {} files are hardlinked, {} of it shared within the cache. Real footprint {}, uv counts {}.",
            scan.total.hardlinked_files,
            scan.total.files,
            format_size(scan.total.shared_bytes),
            format_size(scan.total.physical_bytes),
            format_size(scan.total.disk_bytes),
        ),
        extra_map([
            ("hardlinked_files", json!(scan.total.hardlinked_files)),
            ("files", json!(scan.total.files)),
            ("shared_bytes", json!(scan.total.shared_bytes)),
            ("physical_bytes", json!(scan.total.physical_bytes)),
        ]),
    );

    let policy = atime_policy(&layout.root);
    if scan.atime_reliable() {
        let mut detail = "access times track reads, so eviction order is true LRU".to_string();
        if let Some(p) = &policy {
            detail = format!("{detail}; {p}");
        }
        result.add(
            "access times",
            OK,
            detail,
            extra_map([("reliable", json!(true)), ("policy", json!(policy))]),
        );
    } else {
        let mut detail =
            "access times never differ from modification times, so eviction falls back to write order"
                .to_string();
        if let Some(p) = &policy {
            detail = format!("{detail}; {p}");
        }
        result.add(
            "access times",
            WARN,
            detail,
            extra_map([("reliable", json!(false)), ("policy", json!(policy))]),
        );
    }

    match (
        fs2::available_space(&layout.root),
        fs2::total_space(&layout.root),
    ) {
        (Ok(free), Ok(total)) => {
            result.add(
                "filesystem",
                OK,
                format!(
                    "{} free of {} where the cache lives",
                    format_size(free),
                    format_size(total)
                ),
                extra_map([("free_bytes", json!(free)), ("total_bytes", json!(total))]),
            );
        }
        (Err(e), _) | (_, Err(e)) => {
            result.add(
                "filesystem",
                WARN,
                format!("cannot read free space: {e}"),
                Map::new(),
            );
        }
    }

    result.add(
        "sizing mode",
        OK,
        if POSIX {
            "st_blocks*512 with hardlink dedupe"
        } else {
            "st_size, uv does not dedupe here"
        }
        .to_string(),
        extra_map([("posix", json!(POSIX))]),
    );
    result
}

pub fn render(diagnosis: &Diagnosis, style: &Style) -> String {
    let width = diagnosis
        .checks
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(0);
    diagnosis
        .checks
        .iter()
        .map(|check| {
            let (text, colour): (&str, &[&str]) = match check.status.as_str() {
                OK => (" ok ", &["green"]),
                WARN => ("warn", &["yellow"]),
                _ => ("fail", &["red"]),
            };
            let mark = format!("[{}] ", style.paint(text, colour));
            format!(
                "{mark}{}",
                labelled(&check.name, &check.detail, width, style, text.len() + 3)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_mount_octal() {
        assert_eq!(unescape_mount("/mnt/my\\040cache"), "/mnt/my cache");
    }

    #[test]
    fn parse_uv_semver() {
        assert_eq!(parse_uv_version(Some("uv 0.14.0 (abc)")), Some((0, 14, 0)));
        assert_eq!(parse_uv_version(Some("uv 0.13.13")), Some((0, 13, 13)));
        assert_eq!(parse_uv_version(Some("no ver")), None);
    }

    #[test]
    fn ntfs_last_access_bitfield_decoding() {
        assert_eq!(
            format_ntfs_last_access_policy(0x8000_0003),
            "NtfsDisableLastAccessUpdate=0x80000003 (system-managed, updates disabled)"
        );
        assert_eq!(
            format_ntfs_last_access_policy(0x8000_0002),
            "NtfsDisableLastAccessUpdate=0x80000002 (system-managed, updates enabled)"
        );
        assert_eq!(
            format_ntfs_last_access_policy(0x8000_0001),
            "NtfsDisableLastAccessUpdate=0x80000001 (user-managed, updates disabled)"
        );
        assert_eq!(
            format_ntfs_last_access_policy(0x8000_0000),
            "NtfsDisableLastAccessUpdate=0x80000000 (user-managed, updates enabled)"
        );
        assert_eq!(
            format_ntfs_last_access_policy(1),
            "NtfsDisableLastAccessUpdate=0x00000001 (user-managed, updates disabled)"
        );
    }

    #[test]
    fn macos_statfs_atime_formatting() {
        assert_eq!(
            format_macos_atime_policy("/dev/disk3s5", "/System/Volumes/Data", MACOS_MNT_NOATIME),
            "/dev/disk3s5 mounted at /System/Volumes/Data with noatime"
        );
        assert_eq!(
            format_macos_atime_policy("/dev/disk3s5", "/", MACOS_MNT_STRICTATIME),
            "/dev/disk3s5 mounted at / with strictatime"
        );
        assert_eq!(
            format_macos_atime_policy("/dev/disk3s5", "/", 0),
            "/dev/disk3s5 mounted at / with default atime options"
        );
    }
}
