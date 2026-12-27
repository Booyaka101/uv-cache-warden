//! Single-pass cache scan classified into packages, buckets, unattributed, and protected.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

use crate::attribute::{self, Attribution};
use crate::discovery::{
    bucket_prefix, CacheLayout, METADATA_BUCKETS, NAME_INDEXED, PROTECTED_PREFIXES,
};
use crate::sizing::{format_age, format_size, now_secs, walk, Counter, Usage};
use crate::style::{share, table, Align, Progress, Style};
use crate::uvcmd::{Uv, UvError};

pub const ROOT_BUCKET: &str = "(root)";
pub const PACKAGE_BUCKETS: &[&str] = &["archive", "wheels", "sdists", "simple"];
pub const PRUNEABLE_BUCKETS: &[&str] = &["environments", "builds"];
pub const CAS_BUCKETS: &[&str] = &["files"];
pub const DEFAULT_TOP: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Size,
    Age,
    Name,
}

#[derive(Debug, Clone)]
pub struct PackageUsage {
    pub name: String,
    pub usage: Usage,
    pub versions: usize,
    pub archives: usize,
}

impl PackageUsage {
    pub fn last_used(&self) -> Option<f64> {
        self.usage.last_used
    }
}

pub struct Scan {
    pub layout: CacheLayout,
    pub packages: HashMap<String, PackageUsage>,
    pub buckets: BTreeMap<String, Usage>,
    pub unattributed: Usage,
    pub protected: Usage,
    pub total: Usage,
    pub counter: Counter,
    pub attribution: Attribution,
    pub shared_archives: u64,
    pub unreferenced_archives: u64,
    pub unreferenced_bytes: u64,
    pub scanned_at: f64,
    pub uv_consulted: bool,
    pub uv_cache_size: Option<u64>,
    pub uv_version: Option<String>,
    pub stat_errors: u64,
    pub pruneable_bytes: u64,
}

impl Scan {
    pub fn atime_reliable(&self) -> bool {
        !self.counter.atime_looks_frozen()
    }

    pub fn sorted_packages(&self, order: SortOrder) -> Vec<&PackageUsage> {
        let mut pkgs: Vec<&PackageUsage> = self.packages.values().collect();
        match order {
            SortOrder::Age => {
                pkgs.sort_by(|a, b| {
                    let ta = a.last_used().unwrap_or(0.0);
                    let tb = b.last_used().unwrap_or(0.0);
                    ta.total_cmp(&tb).then_with(|| a.name.cmp(&b.name))
                });
            }
            SortOrder::Name => {
                pkgs.sort_by(|a, b| a.name.cmp(&b.name));
            }
            SortOrder::Size => {
                pkgs.sort_by(|a, b| {
                    b.usage
                        .disk_bytes
                        .cmp(&a.usage.disk_bytes)
                        .then_with(|| a.name.cmp(&b.name))
                });
            }
        }
        pkgs
    }

    pub fn by_last_used(&self) -> Vec<&PackageUsage> {
        self.sorted_packages(SortOrder::Age)
    }

    pub fn age_of(&self, package: &PackageUsage) -> Option<f64> {
        package
            .last_used()
            .map(|when| (self.scanned_at - when).max(0.0))
    }

    pub fn reconciliation_delta(&self) -> Option<f64> {
        let uv_sz = self.uv_cache_size?;
        if uv_sz == 0 {
            return None;
        }
        Some((self.total.disk_bytes as f64 - uv_sz as f64).abs() / (uv_sz as f64))
    }
}

pub fn scan(
    layout: &CacheLayout,
    uv: Option<&Uv>,
    mut progress: Option<&mut Progress>,
    uv_total: Option<u64>,
    uv_total_checked: bool,
) -> Result<Scan, UvError> {
    let mut tick = || {
        if let Some(p) = progress.as_deref_mut() {
            p.tick();
        }
    };

    let attribution = attribute::build(layout, &mut tick, false);
    let mut packages: HashMap<String, PackageUsage> = HashMap::new();
    let mut buckets: BTreeMap<String, Usage> = BTreeMap::new();
    let mut unattributed = Usage::default();
    let mut protected = Usage::default();
    let mut total = Usage::default();
    let mut counter = Counter::default();
    let mut archive_usage: HashMap<String, Usage> = HashMap::new();
    let mut stat_errors = 0u64;

    walk(
        &layout.root,
        &mut || {
            stat_errors += 1;
        },
        |_path, parts, info| {
            tick();
            let top_dir = parts.first().map(String::as_str);
            let prefix = top_dir.and_then(bucket_prefix);
            let bucket = match (prefix, top_dir) {
                (Some(pref), Some(top))
                    if layout.bucket_names.get(pref).map(String::as_str) == Some(top) =>
                {
                    Some(pref)
                }
                _ => None,
            };
            let bucket_key = if let Some(b) = bucket {
                b.to_string()
            } else if let Some(top) = top_dir {
                if layout.obsolete_buckets.iter().any(|x| x == top)
                    || layout.unknown.iter().any(|x| x == top)
                {
                    top.to_string()
                } else {
                    ROOT_BUCKET.to_string()
                }
            } else {
                ROOT_BUCKET.to_string()
            };

            let mut entry_usage = Usage::default();
            counter.add(&mut entry_usage, info);
            buckets
                .entry(bucket_key)
                .or_default()
                .merge(&entry_usage, true);
            total.merge(&entry_usage, true);

            if let Some(b) = bucket {
                if PROTECTED_PREFIXES.contains(&b) {
                    protected.merge(&entry_usage, true);
                    return;
                }
            }

            let owner = match bucket {
                Some(b) if NAME_INDEXED.contains(&b) => {
                    attribute::package_from_parts(b, &parts[1..])
                }
                Some("archive") if parts.len() >= 2 => {
                    let archive_id = &parts[1];
                    archive_usage
                        .entry(archive_id.clone())
                        .or_default()
                        .merge(&entry_usage, true);
                    attribution.sole_owner(archive_id).map(str::to_string)
                }
                _ => None,
            };

            let Some(owner_name) = owner else {
                unattributed.merge(&entry_usage, true);
                return;
            };
            let with_time = bucket.is_none_or(|b| !METADATA_BUCKETS.contains(&b));
            packages
                .entry(owner_name.clone())
                .or_insert_with(|| PackageUsage {
                    name: owner_name,
                    usage: Usage::default(),
                    versions: 0,
                    archives: 0,
                })
                .usage
                .merge(&entry_usage, with_time);
        },
    );

    counter.stat_errors += stat_errors;

    for (name, pkg) in &mut packages {
        pkg.versions = attribution
            .package_versions
            .get(name)
            .map_or(0, |s| s.len());
    }

    let mut unreferenced_archives = 0u64;
    let mut unreferenced_bytes = 0u64;
    let mut shared_archives = 0u64;
    for (archive_id, usage) in &archive_usage {
        match attribution.archive_owners.get(archive_id) {
            None => {
                unreferenced_archives += 1;
                unreferenced_bytes += usage.disk_bytes;
            }
            Some(owners) if owners.is_empty() => {
                unreferenced_archives += 1;
                unreferenced_bytes += usage.disk_bytes;
            }
            Some(owners) if owners.len() > 1 => {
                shared_archives += 1;
            }
            Some(owners) => {
                if let Some(Some(owner)) = owners.iter().next() {
                    if let Some(pkg) = packages.get_mut(owner) {
                        pkg.archives += 1;
                    }
                }
            }
        }
    }

    let pruneable_bytes: u64 = PRUNEABLE_BUCKETS
        .iter()
        .filter_map(|name| buckets.get(*name))
        .map(|u| u.disk_bytes)
        .sum::<u64>()
        + layout
            .obsolete_buckets
            .iter()
            .filter_map(|name| buckets.get(name))
            .map(|u| u.disk_bytes)
            .sum::<u64>()
        + unreferenced_bytes;

    if let Some(p) = progress {
        p.finish();
    }

    let mut uv_consulted = false;
    let mut uv_cache_size = None;
    let mut uv_version = None;
    if let Some(u) = uv {
        uv_consulted = true;
        if uv_total_checked || uv_total.is_some() {
            uv_cache_size = uv_total;
        } else {
            uv_cache_size = match u.cache_size() {
                Ok(v) => v,
                Err(UvError::Failed { .. }) => None,
                Err(e) => return Err(e),
            };
        }
        uv_version = match u.version() {
            Ok(v) => Some(v),
            Err(UvError::Failed { .. }) => None,
            Err(e) => return Err(e),
        };
    }

    let total_stat_errors = counter.stat_errors;
    Ok(Scan {
        layout: layout.clone(),
        packages,
        buckets,
        unattributed,
        protected,
        total,
        counter,
        attribution,
        shared_archives,
        unreferenced_archives,
        unreferenced_bytes,
        scanned_at: now_secs(),
        uv_consulted,
        uv_cache_size,
        uv_version,
        stat_errors: total_stat_errors,
        pruneable_bytes,
    })
}

#[derive(Serialize)]
struct PackageJson<'a> {
    name: &'a str,
    versions: usize,
    archives: usize,
    last_used: Option<f64>,
    age_seconds: Option<f64>,
    #[serde(flatten)]
    usage: &'a Usage,
}

#[derive(Serialize)]
struct ReportJson<'a> {
    schema_version: u32,
    cache_dir: String,
    cache_dir_source: &'a str,
    scanned_at: f64,
    uv_version: Option<&'a str>,
    uv_cache_size_bytes: Option<u64>,
    reconciliation_delta: Option<f64>,
    atime_reliable: bool,
    buckets: BTreeMap<String, &'a Usage>,
    packages: Vec<PackageJson<'a>>,
    package_count: usize,
    unattributed: &'a Usage,
    protected: &'a Usage,
    unreferenced_archives: u64,
    unreferenced_bytes: u64,
    pruneable_bytes: u64,
    shared_archives: u64,
    unresolved_links: u64,
    stat_errors: u64,
    total: &'a Usage,
}

pub fn to_json_value(result: &Scan, top: Option<usize>, sort: SortOrder) -> serde_json::Value {
    let mut pkgs = result.sorted_packages(sort);
    if let Some(n) = top {
        pkgs.truncate(n);
    }
    let buckets = result
        .buckets
        .iter()
        .map(|(k, v)| {
            let display = result
                .layout
                .bucket_names
                .get(k)
                .cloned()
                .unwrap_or_else(|| k.clone());
            (display, v)
        })
        .collect();
    let payload = ReportJson {
        schema_version: 1,
        cache_dir: result.layout.root.to_string_lossy().into_owned(),
        cache_dir_source: &result.layout.source,
        scanned_at: result.scanned_at,
        uv_version: result.uv_version.as_deref(),
        uv_cache_size_bytes: result.uv_cache_size,
        reconciliation_delta: result.reconciliation_delta(),
        atime_reliable: result.atime_reliable(),
        buckets,
        packages: pkgs
            .into_iter()
            .map(|p| PackageJson {
                name: &p.name,
                versions: p.versions,
                archives: p.archives,
                last_used: p.last_used(),
                age_seconds: result.age_of(p),
                usage: &p.usage,
            })
            .collect(),
        package_count: result.packages.len(),
        unattributed: &result.unattributed,
        protected: &result.protected,
        unreferenced_archives: result.unreferenced_archives,
        unreferenced_bytes: result.unreferenced_bytes,
        pruneable_bytes: result.pruneable_bytes,
        shared_archives: result.shared_archives,
        unresolved_links: result.attribution.unresolved_links,
        stat_errors: result.stat_errors,
        total: &result.total,
    };
    serde_json::to_value(payload).expect("report JSON serializes")
}

fn bucket_role(name: &str, layout: &CacheLayout) -> &'static str {
    if PACKAGE_BUCKETS.contains(&name) {
        "packages"
    } else if PRUNEABLE_BUCKETS.contains(&name) {
        "pruneable"
    } else if PROTECTED_PREFIXES.contains(&name) {
        "protected"
    } else if CAS_BUCKETS.contains(&name) {
        "cas"
    } else if layout.obsolete_buckets.iter().any(|x| x == name) {
        "obsolete"
    } else {
        "other"
    }
}

pub fn render(
    result: &Scan,
    top: Option<usize>,
    sort: SortOrder,
    style: &Style,
    show_buckets: bool,
) -> String {
    let packages = result.sorted_packages(sort);
    let shown_len = top.map_or(packages.len(), |n| n.min(packages.len()));
    let shown = &packages[..shown_len];
    let hidden = packages.len() - shown_len;
    let total = result.total.disk_bytes;

    let mut rows: Vec<Vec<String>> = vec![vec![
        "PACKAGE".into(),
        "VERS".into(),
        "SIZE".into(),
        "SHARE".into(),
        "LAST USED".into(),
    ]];
    let mut row_styles: Vec<Option<&[&str]>> = vec![Some(&["bold"])];

    for pkg in shown {
        rows.push(vec![
            pkg.name.clone(),
            if pkg.versions > 0 {
                pkg.versions.to_string()
            } else {
                "-".to_string()
            },
            format_size(pkg.usage.disk_bytes),
            share(pkg.usage.disk_bytes, total),
            format_age(result.age_of(pkg)),
        ]);
        row_styles.push(None);
    }

    if hidden > 0 {
        let remainder: u64 = packages[shown_len..]
            .iter()
            .map(|p| p.usage.disk_bytes)
            .sum();
        rows.push(vec![
            format!("... {hidden} more"),
            String::new(),
            format_size(remainder),
            share(remainder, total),
            String::new(),
        ]);
        row_styles.push(Some(&["dim"]));
    }

    for (label, usage) in [
        ("unattributed", &result.unattributed),
        ("protected", &result.protected),
    ] {
        if usage.disk_bytes > 0 || (label == "unattributed" && packages.is_empty()) {
            rows.push(vec![
                label.to_string(),
                String::new(),
                format_size(usage.disk_bytes),
                share(usage.disk_bytes, total),
                String::new(),
            ]);
            row_styles.push(Some(&["dim"]));
        }
    }

    let total_note = result
        .uv_cache_size
        .map(|sz| format!("(uv cache size: {})", format_size(sz)))
        .unwrap_or_default();
    rows.push(vec![
        "TOTAL".into(),
        String::new(),
        format_size(result.total.disk_bytes),
        String::new(),
        total_note,
    ]);
    row_styles.push(Some(&["bold"]));

    let aligns = [
        Align::Left,
        Align::Right,
        Align::Right,
        Align::Right,
        Align::Left,
    ];
    let mut lines = vec![table(&rows, &aligns, Some(&row_styles), style)];

    if show_buckets && !result.buckets.is_empty() {
        lines.push(String::new());
        let mut bucket_rows = vec![vec![
            "BUCKET".into(),
            "SIZE".into(),
            "SHARE".into(),
            "ROLE".into(),
        ]];
        let mut bucket_styles: Vec<Option<&[&str]>> = vec![Some(&["bold"])];
        let mut sorted_buckets: Vec<(&String, &Usage)> = result.buckets.iter().collect();
        sorted_buckets.sort_by(|a, b| {
            b.1.disk_bytes
                .cmp(&a.1.disk_bytes)
                .then_with(|| a.0.cmp(b.0))
        });
        for (name, usage) in sorted_buckets {
            let display = result
                .layout
                .bucket_names
                .get(name)
                .map(String::as_str)
                .unwrap_or(name.as_str());
            let role = bucket_role(name, &result.layout);
            bucket_rows.push(vec![
                display.to_string(),
                format_size(usage.disk_bytes),
                share(usage.disk_bytes, total),
                role.to_string(),
            ]);
            bucket_styles.push(if matches!(role, "obsolete" | "other") {
                Some(&["dim"])
            } else {
                None
            });
        }
        lines.push(table(
            &bucket_rows,
            &[Align::Left, Align::Right, Align::Right, Align::Left],
            Some(&bucket_styles),
            style,
        ));
    }

    let notes = footnotes(result);
    if !notes.is_empty() {
        lines.push(String::new());
        for note in notes {
            lines.push(style.note(&note));
        }
    }
    lines.join("\n")
}

fn footnotes(result: &Scan) -> Vec<String> {
    let mut notes = Vec::new();
    let reclaim = result.total.reclaim_bytes;
    let total = result.total.disk_bytes;
    if (reclaim as f64 - total as f64).abs() > (total as f64) * 0.01 {
        notes.push(format!(
            "Clearing the whole cache would free {} by uv's own accounting (hardlinked files shared with existing .venv directories remain on disk); the {} above is what `uv cache size` reports.",
            format_size(reclaim),
            format_size(total)
        ));
    }
    if result.total.shared_bytes > 0 {
        notes.push(format!(
            "{} of hardlinked content is shared between cache entries; the real footprint is {}.",
            format_size(result.total.shared_bytes),
            format_size(result.total.physical_bytes)
        ));
    }
    let mut pruneable_sources: Vec<String> = Vec::new();
    let mut sorted_pruneable = PRUNEABLE_BUCKETS.to_vec();
    sorted_pruneable.sort();
    for name in sorted_pruneable {
        if result.buckets.get(name).is_some_and(|u| u.disk_bytes > 0) {
            pruneable_sources.push(
                result
                    .layout
                    .bucket_names
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.to_string()),
            );
        }
    }
    for name in &result.layout.obsolete_buckets {
        if result.buckets.get(name).is_some_and(|u| u.disk_bytes > 0) {
            pruneable_sources.push(name.clone());
        }
    }
    if result.pruneable_bytes > 0 && !pruneable_sources.is_empty() {
        if result.unreferenced_archives > 0 {
            pruneable_sources.push(format!(
                "{} unreferenced archive(s)",
                result.unreferenced_archives
            ));
        }
        notes.push(format!(
            "{} in pruneable targets ({}) can be reclaimed by `uv cache prune`.",
            format_size(result.pruneable_bytes),
            pruneable_sources.join(", ")
        ));
    } else if result.unreferenced_archives > 0 {
        notes.push(format!(
            "{} unreferenced archive(s) holding {} can only be reclaimed by `uv cache prune`.",
            result.unreferenced_archives,
            format_size(result.unreferenced_bytes)
        ));
    }
    if result.stat_errors > 0 {
        notes.push(format!(
            "{} path(s) could not be read or stat'd during scan (permissions or path length); totals may be lower than actual disk usage.",
            result.stat_errors
        ));
    }
    if result.shared_archives > 0 {
        notes.push(format!(
            "{} archive(s) are referenced by more than one package and are counted as unattributed.",
            result.shared_archives
        ));
    }
    if !result.atime_reliable() {
        notes.push(
            "Access times on this filesystem never differ from modification times (noatime?), so LAST USED reflects when an entry was written."
                .to_string(),
        );
    }
    if let Some(delta) = result.reconciliation_delta() {
        if delta > 0.02 {
            notes.push(format!(
                "Our total differs from `uv cache size` by {:.1}%; the cache probably changed while we scanned it.",
                delta * 100.0
            ));
        }
    }
    if result.uv_consulted && result.uv_cache_size.is_none() {
        notes.push(
            "This uv has no `uv cache size --output-format machine`; totals are measured directly and cannot be cross-checked."
                .to_string(),
        );
    }
    notes
}
