//! Byte accounting matching `diskus 0.9.0` / `uv cache size`, plus size and duration parsing.

use std::collections::HashSet;
use std::fs::{self, DirEntry};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::Serialize;

pub const POSIX: bool = cfg!(unix);

fn size_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+(?:\.\d+)?)\s*([a-zA-Z]*)$").unwrap())
}

fn duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+(?:\.\d+)?)\s*([a-zA-Z]+)$").unwrap())
}

fn size_unit(unit: &str) -> Option<u128> {
    match unit {
        "" | "b" => Some(1),
        "k" | "kb" => Some(1_000),
        "kib" => Some(1_024),
        "m" | "mb" => Some(1_000_000),
        "mib" => Some(1_048_576),
        "g" | "gb" => Some(1_000_000_000),
        "gib" => Some(1_073_741_824),
        "t" | "tb" => Some(1_000_000_000_000),
        "tib" => Some(1_099_511_627_776),
        _ => None,
    }
}

fn duration_unit(unit: &str) -> Option<f64> {
    match unit {
        "s" | "sec" | "secs" => Some(1.0),
        "m" | "min" | "mins" => Some(60.0),
        "h" | "hr" | "hrs" => Some(3600.0),
        "d" | "day" | "days" => Some(86400.0),
        "w" | "week" | "weeks" => Some(604800.0),
        _ => None,
    }
}

/// Parses sizes like `"10GB"`, `"500MiB"`, or bare byte counts without float rounding past 2^53.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let Some(caps) = size_re().captures(trimmed) else {
        return Err(format!(
            "'{text}' is not a size. Use a number with an optional unit, e.g. 10GB, 500MiB, 2.5GiB or a bare byte count."
        ));
    };
    let num_str = &caps[1];
    let raw_unit = &caps[2];
    let lower = raw_unit.to_ascii_lowercase();
    let Some(mult) = size_unit(&lower) else {
        return Err(format!(
            "'{text}' has an unknown size unit '{raw_unit}'. Known units: B, kB, KiB, MB, MiB, GB, GiB, TB, TiB."
        ));
    };
    let float_check = num_str.parse::<f64>().unwrap_or(f64::INFINITY) * (mult as f64);
    if !float_check.is_finite() {
        return Err(format!("Size is too large: '{text}'"));
    }
    let (int_part, frac_part) = match num_str.split_once('.') {
        Some((a, b)) => (a, b),
        None => (num_str, ""),
    };
    let whole: u128 = int_part
        .parse()
        .map_err(|_| format!("Size is too large: '{text}'"))?;
    let mut scaled = whole
        .checked_mul(mult)
        .ok_or_else(|| format!("Size is too large: '{text}'"))?;
    if !frac_part.is_empty() {
        // Trim trailing zeros and cap at 18 digits: 10^18 * TiB fits well inside u128
        // and preserves exact floor-to-byte precision for every supported unit.
        let trimmed_frac = frac_part.trim_end_matches('0');
        let capped_frac = &trimmed_frac[..trimmed_frac.len().min(18)];
        if !capped_frac.is_empty() {
            let frac: u128 = capped_frac
                .parse()
                .map_err(|_| format!("Size is too large: '{text}'"))?;
            let denom = 10u128.pow(capped_frac.len() as u32);
            let frac_bytes = frac
                .checked_mul(mult)
                .ok_or_else(|| format!("Size is too large: '{text}'"))?
                / denom;
            scaled = scaled
                .checked_add(frac_bytes)
                .ok_or_else(|| format!("Size is too large: '{text}'"))?;
        }
    }
    u64::try_from(scaled).map_err(|_| format!("Size is too large: '{text}'"))
}

pub fn parse_duration(text: &str) -> Result<f64, String> {
    let trimmed = text.trim();
    let Some(caps) = duration_re().captures(trimmed) else {
        return Err(format!(
            "'{text}' is not a duration. Use a number and a unit, e.g. 30m, 12h, 7d or 2w."
        ));
    };
    let num_str = &caps[1];
    let raw_unit = &caps[2];
    let lower = raw_unit.to_ascii_lowercase();
    let Some(mult) = duration_unit(&lower) else {
        return Err(format!(
            "'{text}' has an unknown duration unit '{raw_unit}'. Known units: s, m, h, d, w."
        ));
    };
    let value = num_str.parse::<f64>().unwrap_or(f64::INFINITY) * mult;
    if !value.is_finite() {
        return Err(format!("Duration is too large: '{text}'"));
    }
    Ok(value)
}

pub fn format_size(num_bytes: u64) -> String {
    let mut value = num_bytes as f64;
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut index = 0;
    while value.abs() >= 1024.0 && index < units.len() - 1 {
        value /= 1024.0;
        index += 1;
    }
    if index == 0 {
        format!("{value:.0} B")
    } else {
        format!("{value:.1} {}", units[index])
    }
}

pub fn format_age(seconds: Option<f64>) -> String {
    let Some(mut secs) = seconds else {
        return "unknown".to_string();
    };
    if secs < 0.0 {
        secs = 0.0;
    }
    if secs < 90.0 {
        "just now".to_string()
    } else if secs < 5400.0 {
        format!("{:.0} minutes ago", secs / 60.0)
    } else if secs < 172800.0 {
        format!("{:.0} hours ago", secs / 3600.0)
    } else {
        format!("{:.0} days ago", secs / 86400.0)
    }
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Usage {
    pub disk_bytes: u64,
    pub physical_bytes: u64,
    pub reclaim_bytes: u64,
    pub shared_bytes: u64,
    pub files: u64,
    pub dirs: u64,
    pub hardlinked_files: u64,
    pub last_used: Option<f64>,
}

impl Usage {
    pub fn merge(&mut self, other: &Usage, with_time: bool) {
        self.disk_bytes += other.disk_bytes;
        self.physical_bytes += other.physical_bytes;
        self.reclaim_bytes += other.reclaim_bytes;
        self.files += other.files;
        self.dirs += other.dirs;
        self.hardlinked_files += other.hardlinked_files;
        self.shared_bytes += other.shared_bytes;
        if with_time {
            self.touch(other.last_used);
        }
    }

    pub fn touch(&mut self, when: Option<f64>) {
        let Some(w) = when else { return };
        if self.last_used.is_none_or(|cur| w > cur) {
            self.last_used = Some(w);
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub is_dir: bool,
    pub is_reg: bool,
    pub is_reparse: bool,
    pub size: u64,
    pub blocks_bytes: u64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub atime: f64,
    pub mtime: f64,
    pub atime_ns: i128,
    pub mtime_ns: i128,
}

impl FileInfo {
    fn disk_unit(&self) -> u64 {
        if POSIX {
            self.blocks_bytes
        } else {
            self.size
        }
    }

    fn reclaim_unit(&self) -> u64 {
        if POSIX && self.nlink != 1 {
            0
        } else {
            self.disk_unit()
        }
    }

    pub fn last_used(&self) -> f64 {
        self.atime.max(self.mtime)
    }
}

#[cfg(unix)]
pub fn stat_path(path: &Path) -> Option<FileInfo> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    let atime_ns = i128::from(meta.atime()) * 1_000_000_000 + i128::from(meta.atime_nsec());
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    Some(FileInfo {
        is_dir: ft.is_dir(),
        is_reg: ft.is_file(),
        is_reparse: ft.is_symlink(),
        size: meta.len(),
        blocks_bytes: meta.blocks().saturating_mul(512),
        dev: meta.dev(),
        ino: meta.ino(),
        nlink: meta.nlink(),
        atime: (atime_ns as f64) / 1e9,
        mtime: (mtime_ns as f64) / 1e9,
        atime_ns,
        mtime_ns,
    })
}

#[cfg(windows)]
pub fn stat_path(path: &Path) -> Option<FileInfo> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    const WINDOWS_EPOCH_DIFF_100NS: i128 = 116_444_736_000_000_000;

    let meta = fs::symlink_metadata(path).ok()?;
    let attrs = meta.file_attributes();
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink();
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 && !is_reparse;
    let is_reg = !is_dir && !is_reparse;

    let atime_ns = (i128::from(meta.last_access_time()) - WINDOWS_EPOCH_DIFF_100NS) * 100;
    let mtime_ns = (i128::from(meta.last_write_time()) - WINDOWS_EPOCH_DIFF_100NS) * 100;
    let size = meta.file_size();

    let mut dev = 0u64;
    let mut ino = 0u64;
    let mut nlink = 1u64;

    if !is_reparse {
        if let Ok(file) = fs::OpenOptions::new()
            .read(false)
            .access_mode(0)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            // SAFETY: file handle stays open for the duration of the call.
            unsafe {
                let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                if GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0 {
                    dev = u64::from(info.dwVolumeSerialNumber);
                    ino = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
                    nlink = u64::from(info.nNumberOfLinks);
                }
            }
        }
    }

    Some(FileInfo {
        is_dir,
        is_reg,
        is_reparse,
        size,
        blocks_bytes: size,
        dev,
        ino,
        nlink,
        atime: (atime_ns as f64) / 1e9,
        mtime: (mtime_ns as f64) / 1e9,
        atime_ns,
        mtime_ns,
    })
}

#[derive(Debug, Default)]
pub struct Counter {
    seen_inodes: HashSet<(u64, u64)>,
    pub atime_equal_mtime: u64,
    pub atime_samples: u64,
    pub stat_errors: u64,
}

impl Counter {
    pub fn record_error(&mut self) {
        self.stat_errors += 1;
    }

    pub fn add(&mut self, usage: &mut Usage, info: &FileInfo) {
        let unit = info.disk_unit();
        if info.is_dir {
            usage.dirs += 1;
            usage.disk_bytes += unit;
            usage.physical_bytes += unit;
            usage.touch(Some(info.mtime));
            return;
        }
        usage.files += 1;
        usage.touch(Some(if info.is_reg {
            info.last_used()
        } else {
            info.mtime
        }));
        if info.is_reg {
            self.atime_samples += 1;
            if info.atime_ns == info.mtime_ns {
                self.atime_equal_mtime += 1;
            }
        }
        let hardlinked = info.nlink > 1;
        if hardlinked {
            usage.hardlinked_files += 1;
        }
        let key = (info.dev, info.ino);
        let duplicate = hardlinked && info.ino != 0 && self.seen_inodes.contains(&key);
        if hardlinked && info.ino != 0 {
            self.seen_inodes.insert(key);
        }
        usage.disk_bytes += if duplicate && POSIX { 0 } else { unit };
        if duplicate {
            usage.shared_bytes += unit;
        } else {
            usage.physical_bytes += unit;
        }
        usage.reclaim_bytes += info.reclaim_unit();
    }

    pub fn atime_looks_frozen(&self) -> bool {
        if self.atime_samples < 20 {
            return false;
        }
        (self.atime_equal_mtime as f64) >= (self.atime_samples as f64) * 0.99
    }
}

pub fn walk<F>(root: &Path, on_error: &mut dyn FnMut(), mut visit: F)
where
    F: FnMut(&Path, &[String], &FileInfo),
{
    let Some(root_info) = stat_path(root) else {
        on_error();
        return;
    };
    visit(root, &[], &root_info);
    if !root_info.is_dir || root_info.is_reparse {
        return;
    }

    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];
    while let Some((current, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&current) else {
            on_error();
            continue;
        };
        for item in rd {
            let Ok(entry) = item else {
                on_error();
                continue;
            };
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let mut parts = prefix.clone();
            parts.push(name);
            let Some(info) = stat_path(&path) else {
                on_error();
                continue;
            };
            visit(&path, &parts, &info);
            if info.is_dir && !info.is_reparse {
                stack.push((path, parts));
            }
        }
    }
}

pub fn scandir_tree<P, F>(root: &Path, mut prune: P, mut visit: F)
where
    P: FnMut(&[String]) -> bool,
    F: FnMut(&DirEntry, &[String]),
{
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];
    while let Some((current, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&current) else {
            continue;
        };
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let mut parts = prefix.clone();
            parts.push(name);
            let pruned = prune(&parts);
            visit(&item, &parts);
            if pruned {
                continue;
            }
            if let Some(info) = stat_path(&item.path()) {
                if info.is_dir && !info.is_reparse {
                    stack.push((item.path(), parts));
                }
            }
        }
    }
}

pub fn measure_tree(root: &Path) -> Usage {
    let mut counter = Counter::default();
    let mut usage = Usage::default();
    let mut errs = 0u64;
    walk(root, &mut || errs += 1, |_path, _parts, info| {
        counter.add(&mut usage, info);
    });
    counter.stat_errors += errs;
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_size_exact_and_errors() {
        assert_eq!(parse_size("10GB").unwrap(), 10_000_000_000);
        assert_eq!(parse_size("2.5GiB").unwrap(), 2_684_354_560);
        assert_eq!(parse_size("42").unwrap(), 42);
        assert_eq!(
            parse_size("9007199254740993").unwrap(),
            9_007_199_254_740_993
        );
        assert_eq!(
            parse_size("1.000000000000000000000000000000000000000GB").unwrap(),
            1_000_000_000
        );
        assert_eq!(
            parse_size("1.500000000000000000000000000000000000000GB").unwrap(),
            1_500_000_000
        );
        assert_eq!(
            parse_size("1.123456789012345678999999999999999999999GB").unwrap(),
            1_123_456_789
        );
        assert!(parse_size("10ZZ").is_err());
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn parse_duration_and_format() {
        assert_eq!(parse_duration("7d").unwrap(), 604800.0);
        assert_eq!(parse_duration("30m").unwrap(), 1800.0);
        assert!(parse_duration("5x").is_err());
        assert_eq!(format_size(1000), "1000 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_age(None), "unknown");
        assert_eq!(format_age(Some(10.0)), "just now");
        assert_eq!(format_age(Some(86400.0 * 3.0)), "3 days ago");
    }
}
