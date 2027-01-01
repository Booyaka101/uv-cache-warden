//! LRU eviction down to a byte budget, performed entirely through uv subcommands.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;

use crate::attribute::{is_package_name, normalize_name};
use crate::discovery::{load_layout, CacheLayout, DiscoveryError};
use crate::report::{self, Scan};
use crate::sizing::{format_age, format_size, measure_tree, now_secs};
use crate::style::{table, Align, Progress, Style};
use crate::uvcmd::{is_cachedir_tag_error, is_interrupted, Uv, UvError};

pub const MAX_ROUNDS: usize = 10;
pub const BOUND_MAX_SIZE: &str = "--max-size";
pub const BOUND_MIN_FREE: &str = "--min-free";
pub const SKIP_KEEP: &str = "kept by --keep";
pub const SKIP_MIN_AGE: &str = "used within --min-age";
pub const SKIP_INVALID: &str = "not a name `uv cache clean` accepts";

#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub name: String,
    pub disk_bytes: u64,
    pub age_seconds: Option<f64>,
    pub versions: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    pub name: String,
    pub disk_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub budget: u64,
    pub size_before: u64,
    pub evict: Vec<Candidate>,
    pub skipped: Vec<Skipped>,
    pub projected: u64,
    pub unattributed_bytes: u64,
    pub protected_bytes: u64,
    pub pruneable_bytes: u64,
    pub package_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Eviction {
    pub name: String,
    pub disk_bytes: u64,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PruneStep {
    pub stage: String,
    pub ok: bool,
    pub detail: String,
    pub size_after_bytes: u64,
}

pub struct RunResult {
    pub cache_dir: String,
    pub budget: u64,
    pub size_before: u64,
    pub size_after: u64,
    pub dry_run: bool,
    pub evicted: Vec<Eviction>,
    pub skipped: Vec<Skipped>,
    pub plans: Vec<Plan>,
    pub pruned: bool,
    pub prune_detail: String,
    pub prune_steps: Vec<PruneStep>,
    pub eviction_projection_conditional: bool,
    pub atime_reliable: bool,
    pub bound_by: String,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub min_free: Option<u64>,
    pub rounds: usize,
    pub duration: f64,
}

impl RunResult {
    pub fn reclaimed(&self) -> u64 {
        self.size_before.saturating_sub(self.size_after)
    }

    pub fn succeeded(&self) -> usize {
        self.evicted.iter().filter(|e| e.ok).count()
    }

    pub fn failed(&self) -> Vec<&Eviction> {
        self.evicted.iter().filter(|e| !e.ok).collect()
    }

    pub fn projected_after(&self) -> u64 {
        if self.dry_run {
            if let Some(first) = self.plans.first() {
                return first.projected;
            }
        }
        self.size_after
    }

    pub fn over_budget(&self) -> bool {
        if self.projected_after() > self.budget {
            return true;
        }
        if let Some(min_free) = self.min_free {
            if self.projected_after() == 0 {
                let free = if self.dry_run {
                    self.free_before
                } else {
                    self.free_after.or(self.free_before)
                };
                if free.is_some_and(|f| f < min_free) {
                    return true;
                }
            }
        }
        false
    }
}

pub fn budget_for(
    cache_size: u64,
    root: &Path,
    max_size: Option<u64>,
    min_free: Option<u64>,
) -> Result<(u64, String), DiscoveryError> {
    let mut candidates: Vec<(u64, String)> = Vec::new();
    if let Some(ms) = max_size {
        candidates.push((ms, BOUND_MAX_SIZE.to_string()));
    }
    if let Some(mf) = min_free {
        let free = fs2::available_space(root).map_err(|e| {
            DiscoveryError(format!(
                "Cannot read free space for {}: {e}",
                root.display()
            ))
        })?;
        let shortfall = mf.saturating_sub(free);
        candidates.push((
            cache_size.saturating_sub(shortfall),
            BOUND_MIN_FREE.to_string(),
        ));
    }
    candidates
        .into_iter()
        .min_by_key(|(bytes, _)| *bytes)
        .ok_or_else(|| {
            DiscoveryError("at least one of max_size or min_free is required".to_string())
        })
}

pub fn normalize_keep_pattern(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    let n = chars.len();
    while i < n {
        let ch = chars[i];
        if ch == '[' {
            let mut j = i + 1;
            let negated = j < n && chars[j] == '!';
            if negated {
                j += 1;
            }
            let body_start = j;
            if j < n && chars[j] == ']' {
                j += 1;
            }
            if let Some(rel) = chars[j..].iter().position(|&c| c == ']') {
                let close = j + rel;
                out.push('[');
                if negated {
                    out.push('!');
                }
                let mut has_delim = false;
                let mut has_rbracket = false;
                let mut body = String::new();
                let mut k = body_start;
                while k < close {
                    if k + 2 < close && chars[k + 1] == '-' {
                        body.push(chars[k].to_ascii_lowercase());
                        body.push('-');
                        body.push(chars[k + 2].to_ascii_lowercase());
                        k += 3;
                    } else {
                        let c = chars[k];
                        if c == ']' && k == body_start {
                            has_rbracket = true;
                        } else if matches!(c, '.' | '_' | '-') {
                            has_delim = true;
                        } else {
                            body.push(c.to_ascii_lowercase());
                        }
                        k += 1;
                    }
                }
                if has_rbracket {
                    out.push(']');
                }
                out.push_str(&body);
                if has_delim {
                    out.push('-');
                }
                out.push(']');
                i = close + 1;
                continue;
            }
        }
        if matches!(ch, '.' | '_' | '-') {
            while i + 1 < n && matches!(chars[i + 1], '.' | '_' | '-') {
                i += 1;
            }
            out.push('-');
        } else {
            out.push(ch.to_ascii_lowercase());
        }
        i += 1;
    }
    out
}

/// Case-sensitive glob matching mirroring Python's `fnmatch.fnmatchcase` (`*`, `?`, `[...]`).
pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let s: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_inner(&s, &p)
}

fn fnmatch_inner(s: &[char], p: &[char]) -> bool {
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_si = si;
                    pi += 1;
                    continue;
                }
                '?' => {
                    si += 1;
                    pi += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_class(s[si], &p[pi..]) {
                        if matched {
                            si += 1;
                            pi += next_pi;
                            continue;
                        }
                    } else if s[si] == '[' {
                        si += 1;
                        pi += 1;
                        continue;
                    }
                }
                c if c == s[si] => {
                    si += 1;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_class(ch: char, pat: &[char]) -> Option<(bool, usize)> {
    let mut j = 1;
    let negated = j < pat.len() && pat[j] == '!';
    if negated {
        j += 1;
    }
    if j < pat.len() && pat[j] == ']' {
        j += 1;
    }
    let rel = pat[j..].iter().position(|&c| c == ']')?;
    let close = j + rel;
    let body = &pat[if negated { 2 } else { 1 }..close];
    let mut matched = false;
    let mut k = 0;
    while k < body.len() {
        if k + 2 < body.len() && body[k + 1] == '-' {
            if ch >= body[k] && ch <= body[k + 2] {
                matched = true;
            }
            k += 3;
        } else {
            if ch == body[k] {
                matched = true;
            }
            k += 1;
        }
    }
    Some((if negated { !matched } else { matched }, close + 1))
}

pub fn plan(
    scan: &Scan,
    budget: u64,
    min_age: f64,
    keep: &[String],
    size_before: Option<u64>,
    excluded: &[String],
) -> Plan {
    let mut keep_exact: HashSet<String> = HashSet::new();
    let mut keep_globs: Vec<String> = Vec::new();
    for raw in keep {
        let pat = normalize_keep_pattern(raw);
        if pat.contains('*') || pat.contains('?') || pat.contains('[') {
            keep_globs.push(pat);
        } else {
            keep_exact.insert(pat);
        }
    }
    let mut excluded_set: HashSet<String> = excluded.iter().map(|n| normalize_name(n)).collect();
    let current = size_before.unwrap_or(scan.total.disk_bytes);
    let mut result = Plan {
        budget,
        size_before: current,
        evict: Vec::new(),
        skipped: Vec::new(),
        projected: current,
        unattributed_bytes: scan.unattributed.disk_bytes,
        protected_bytes: scan.protected.disk_bytes,
        pruneable_bytes: scan.pruneable_bytes,
        package_count: scan.packages.len(),
    };
    if current <= budget {
        return result;
    }

    let mut projected = current;
    for package in scan.by_last_used() {
        let normalized = normalize_name(&package.name);
        if excluded_set.contains(&normalized) {
            continue;
        }
        let age = scan.age_of(package);
        if keep_exact.contains(&normalized)
            || keep_globs.iter().any(|pat| fnmatchcase(&normalized, pat))
        {
            result.skipped.push(Skipped {
                name: package.name.clone(),
                disk_bytes: package.usage.disk_bytes,
                reason: SKIP_KEEP.to_string(),
            });
            continue;
        }
        if !is_package_name(&package.name) {
            result.skipped.push(Skipped {
                name: package.name.clone(),
                disk_bytes: package.usage.disk_bytes,
                reason: SKIP_INVALID.to_string(),
            });
            continue;
        }
        if min_age > 0.0 && age.is_none_or(|a| a < min_age) {
            result.skipped.push(Skipped {
                name: package.name.clone(),
                disk_bytes: package.usage.disk_bytes,
                reason: SKIP_MIN_AGE.to_string(),
            });
            continue;
        }
        if projected <= budget {
            continue;
        }
        result.evict.push(Candidate {
            name: package.name.clone(),
            disk_bytes: package.usage.disk_bytes,
            age_seconds: age,
            versions: package.versions,
        });
        excluded_set.insert(normalized);
        projected = projected.saturating_sub(package.usage.disk_bytes);
    }
    result.projected = projected;
    result
}

pub struct RunOptions<'a> {
    pub max_size: Option<u64>,
    pub min_free: Option<u64>,
    pub min_age: f64,
    pub keep: &'a [String],
    pub dry_run: bool,
    pub prune: bool,
    pub style: &'a Style,
}

pub fn run(
    initial_layout: &CacheLayout,
    uv: &Uv,
    opts: &RunOptions<'_>,
    mut progress: Option<&mut Progress>,
    on_header: Option<&dyn Fn(&str)>,
) -> Result<RunResult, Box<dyn std::error::Error>> {
    let started = now_secs();
    let mut layout = initial_layout.clone();
    let first_scan = report::scan(&layout, Some(uv), progress.as_deref_mut(), None, false)?;
    let size_before = first_scan
        .uv_cache_size
        .unwrap_or(first_scan.total.disk_bytes);
    let (budget, bound_by) = budget_for(size_before, &layout.root, opts.max_size, opts.min_free)?;

    let mut result = RunResult {
        cache_dir: layout.root.to_string_lossy().into_owned(),
        budget,
        size_before,
        size_after: size_before,
        dry_run: opts.dry_run,
        evicted: Vec::new(),
        skipped: Vec::new(),
        plans: Vec::new(),
        pruned: false,
        prune_detail: String::new(),
        prune_steps: Vec::new(),
        eviction_projection_conditional: opts.dry_run && opts.prune && size_before > budget,
        atime_reliable: first_scan.atime_reliable(),
        bound_by,
        free_before: fs2::available_space(&layout.root).ok(),
        free_after: None,
        min_free: opts.min_free,
        rounds: 0,
        duration: 0.0,
    };

    if let Some(cb) = on_header {
        cb(&render_header(&result, opts.style).join("\n"));
    }

    let initially_over = size_before > budget;
    let mut current_scan: Option<Scan> = Some(first_scan);
    let mut current_size = size_before;
    let mut measured_uv_size: Option<u64> = current_scan.as_ref().and_then(|s| s.uv_cache_size);
    let mut measured_uv_checked = true;
    let mut evicted_names: Vec<String> = Vec::new();
    let mut evicted_set: HashSet<String> = HashSet::new();
    let mut needs_final_prune = false;

    if initially_over && !opts.dry_run && opts.prune {
        if let Some(p) = progress.as_deref_mut() {
            p.finish();
        }
        let (uv_sz, checked) = run_prune(&mut result, "initial", uv, &layout)?;
        measured_uv_size = uv_sz;
        measured_uv_checked = checked;
        current_scan = None;
        current_size = result.size_after;
    }

    for round_index in 0..MAX_ROUNDS {
        if is_interrupted() {
            return Err(Box::new(UvError::Interrupted {
                args: vec!["gc".to_string()],
            }));
        }
        if current_scan.is_none() {
            layout = load_layout(&layout.root, &layout.source, true)?;
            let scanned = report::scan(
                &layout,
                Some(uv),
                progress.as_deref_mut(),
                measured_uv_size,
                measured_uv_checked,
            )?;
            current_size = scanned.uv_cache_size.unwrap_or(scanned.total.disk_bytes);
            result.size_after = current_size;
            current_scan = Some(scanned);
        }
        let step = plan(
            current_scan.as_ref().unwrap(),
            budget,
            opts.min_age,
            opts.keep,
            Some(current_size),
            &evicted_names,
        );
        let evict_empty = step.evict.is_empty();
        if round_index == 0 {
            result.skipped = step.skipped.clone();
        }
        result.rounds = round_index + 1;
        let to_evict = step.evict.clone();
        result.plans.push(step);

        if evict_empty {
            break;
        }
        if opts.dry_run {
            result.evicted = to_evict
                .into_iter()
                .map(|c| Eviction {
                    name: c.name,
                    disk_bytes: c.disk_bytes,
                    ok: true,
                    detail: "dry run".to_string(),
                })
                .collect();
            break;
        }

        if let Some(p) = progress.as_deref_mut() {
            p.finish();
        }
        let round_start_size = current_size;
        let mut round_succeeded = 0usize;
        for candidate in to_evict {
            if is_interrupted() {
                return Err(Box::new(UvError::Interrupted {
                    args: vec!["cache".to_string(), "clean".to_string(), candidate.name],
                }));
            }
            if evicted_set.insert(candidate.name.clone()) {
                evicted_names.push(candidate.name.clone());
            }
            let outcome = uv.cache_clean(&candidate.name)?;
            if outcome.ok() {
                round_succeeded += 1;
                needs_final_prune = true;
                result.evicted.push(Eviction {
                    name: candidate.name,
                    disk_bytes: candidate.disk_bytes,
                    ok: true,
                    detail: String::new(),
                });
            } else {
                let detail = first_error(&outcome.stderr)
                    .unwrap_or_else(|| format!("exit {}", outcome.code));
                result.evicted.push(Eviction {
                    name: candidate.name,
                    disk_bytes: candidate.disk_bytes,
                    ok: false,
                    detail,
                });
            }
        }

        current_scan = None;
        let (mut measured, mut uv_sz, mut checked) = measure(uv, &layout)?;
        if measured > budget && round_succeeded > 0 && measured >= round_start_size && opts.prune {
            // In files-v0 CAS caches, cleaning a package can leave bytes referenced until pruned.
            let (p_uv_sz, p_checked) = run_prune(&mut result, "intermediate", uv, &layout)?;
            measured = result.size_after;
            uv_sz = p_uv_sz;
            checked = p_checked;
            needs_final_prune = false;
        }
        measured_uv_size = uv_sz;
        measured_uv_checked = checked;
        current_size = measured;
        result.size_after = measured;
        if measured <= budget || round_succeeded == 0 || measured >= round_start_size {
            break;
        }
    }

    if !opts.dry_run && opts.prune && needs_final_prune {
        if let Some(p) = progress {
            p.finish();
        }
        run_prune(&mut result, "final", uv, &layout)?;
    }

    result.free_after = fs2::available_space(&layout.root).ok();
    result.duration = (now_secs() - started).max(0.0);
    Ok(result)
}

fn run_prune(
    result: &mut RunResult,
    stage: &str,
    uv: &Uv,
    layout: &CacheLayout,
) -> Result<(Option<u64>, bool), UvError> {
    let outcome = uv.cache_prune(false)?;
    let mut detail = String::new();
    if !outcome.ok() {
        detail = first_error(&outcome.stderr).unwrap_or_else(|| format!("exit {}", outcome.code));
        let failure = format!("{stage}: {detail}");
        if result.prune_detail.is_empty() {
            result.prune_detail = failure;
        } else {
            result.prune_detail.push_str("; ");
            result.prune_detail.push_str(&failure);
        }
    }
    result.pruned = result.pruned || outcome.ok();
    let (measured, uv_sz, checked) = measure(uv, layout)?;
    result.size_after = measured;
    result.prune_steps.push(PruneStep {
        stage: stage.to_string(),
        ok: outcome.ok(),
        detail,
        size_after_bytes: measured,
    });
    Ok((uv_sz, checked))
}

fn measure(uv: &Uv, layout: &CacheLayout) -> Result<(u64, Option<u64>, bool), UvError> {
    let uv_size = match uv.cache_size() {
        Ok(v) => v,
        Err(UvError::Failed { .. }) => None,
        Err(e) => return Err(e),
    };
    if let Some(sz) = uv_size {
        return Ok((sz, Some(sz), true));
    }
    Ok((measure_tree(&layout.root).disk_bytes, None, true))
}

fn first_error(stderr: &str) -> Option<String> {
    let mut first_non_empty = None;
    for line in stderr.lines() {
        let stripped = line.trim();
        if stripped.to_ascii_lowercase().starts_with("error") {
            return Some(stripped.to_string());
        }
        if first_non_empty.is_none() && !stripped.is_empty() {
            first_non_empty = Some(stripped.to_string());
        }
    }
    first_non_empty
}

fn render_header(result: &RunResult, style: &Style) -> Vec<String> {
    let mut lines = vec![format!(
        "{}  budget {} ({})  currently {}",
        style.heading(&format!("cache {}", result.cache_dir)),
        style.heading(&format_size(result.budget)),
        result.bound_by,
        style.heading(&format_size(result.size_before)),
    )];
    if let Some(free) = result.free_before {
        lines.push(style.dim(&format!("  {} free on this filesystem", format_size(free))));
    }
    if (result.size_before > result.budget || result.over_budget()) && !result.atime_reliable {
        lines.push(style.note(
            "access times are not tracked on this filesystem, so eviction order is by write time rather than true last use.",
        ));
    }
    lines
}

pub fn render(result: &RunResult, style: &Style, include_header: bool) -> String {
    let mut lines = if include_header {
        render_header(result, style)
    } else {
        Vec::new()
    };

    if result.size_before <= result.budget && !result.over_budget() {
        lines.push(style.paint(
            &format!(
                "Already under budget ({} <= {}). Nothing to do.",
                format_size(result.size_before),
                format_size(result.budget)
            ),
            &["green"],
        ));
        return lines.join("\n");
    }

    if result.evicted.is_empty() {
        if !result.over_budget() && !result.prune_steps.is_empty() {
            lines.push("Budget met by initial prune; no packages cleaned.".to_string());
        } else {
            lines.push("No package is eligible for eviction.".to_string());
        }
        if result.pruned && result.reclaimed() > 0 {
            lines.push(format!(
                "uv cache prune reclaimed {}; cache now {}.",
                format_size(result.reclaimed()),
                format_size(result.size_after)
            ));
        }
        lines.extend(render_outcome(result, style));
        return lines.join("\n");
    }

    if !lines.is_empty() {
        lines.push(String::new());
    }
    let total_packages = result.plans.first().map_or(0, |p| p.package_count);
    lines.push(style.heading(&format!(
        "{} ({} of {total_packages} packages):",
        if result.dry_run {
            "would evict"
        } else {
            "evicted"
        },
        result.evicted.len(),
    )));

    let ages: HashMap<&str, Option<f64>> = result
        .plans
        .iter()
        .flat_map(|p| p.evict.iter())
        .map(|c| (c.name.as_str(), c.age_seconds))
        .collect();
    let rows: Vec<Vec<String>> = result
        .evicted
        .iter()
        .map(|item| {
            vec![
                format!("  {}", item.name),
                format_size(item.disk_bytes),
                format_age(ages.get(item.name.as_str()).copied().flatten()),
                if item.ok {
                    String::new()
                } else {
                    format!("FAILED: {}", item.detail)
                },
            ]
        })
        .collect();
    let styles: Vec<Option<&[&str]>> = result
        .evicted
        .iter()
        .map(|item| if item.ok { None } else { Some(&["red"][..]) })
        .collect();
    lines.push(table(
        &rows,
        &[Align::Left, Align::Right, Align::Left, Align::Left],
        Some(&styles),
        style,
    ));
    lines.push(String::new());
    lines.extend(render_outcome(result, style));
    lines.join("\n")
}

fn render_outcome(result: &RunResult, style: &Style) -> Vec<String> {
    let mut lines = Vec::new();
    if result.dry_run {
        lines.push(format!(
            "dry run: nothing was removed. Projected {} -> {} (budget {}).",
            format_size(result.size_before),
            format_size(result.projected_after()),
            format_size(result.budget),
        ));
        if result.eviction_projection_conditional {
            lines.push(
                "A real run prunes first; projected package evictions may disappear.".to_string(),
            );
        }
        let pruneable = result.plans.last().map_or(0, |p| p.pruneable_bytes);
        if pruneable > 0 {
            lines.push(format!(
                "{} in pruneable targets (environments, builds, obsolete buckets, or unreferenced archives) can be reclaimed by `uv cache prune`.",
                format_size(pruneable)
            ));
        }
    } else {
        if !result.prune_detail.is_empty() {
            lines.push(style.paint(
                &format!("uv cache prune failed: {}", result.prune_detail),
                &["red"],
            ));
        }
        if !result.evicted.is_empty() {
            let s = result.succeeded();
            lines.push(format!(
                "reclaimed {}; cache now {} (budget {}); evicted {s} package{}",
                format_size(result.reclaimed()),
                format_size(result.size_after),
                format_size(result.budget),
                if s == 1 { "" } else { "s" }
            ));
        }
        let failed = result.failed();
        if !failed.is_empty() {
            let names: Vec<&str> = failed.iter().map(|i| i.name.as_str()).collect();
            lines.push(style.paint(
                &format!(
                    "{} package(s) could not be cleaned: {}",
                    failed.len(),
                    names.join(", ")
                ),
                &["red"],
            ));
        }
        let has_tag_error = (!result.prune_detail.is_empty()
            && is_cachedir_tag_error(&result.prune_detail))
            || failed.iter().any(|i| is_cachedir_tag_error(&i.detail));
        if has_tag_error {
            lines.push(style.note(
                "uv >= 0.14 requires a valid CACHEDIR.TAG in non-empty cache directories when running without --force; run `uvcw doctor` to inspect it.",
            ));
        }
    }
    if result.over_budget() {
        lines.extend(explain_shortfall(result, style));
    } else if !result.dry_run && !result.evicted.is_empty() {
        lines.push(style.paint("under budget.", &["green"]));
    }
    lines
}

fn explain_shortfall(result: &RunResult, style: &Style) -> Vec<String> {
    let prefix = if result.dry_run {
        "projected:"
    } else {
        "result:"
    };
    let projected = result.projected_after();
    let mut lines = if projected <= result.budget {
        if let Some(min_free) = result.min_free {
            let free = if result.dry_run {
                result.free_before
            } else {
                result.free_after.or(result.free_before)
            }
            .unwrap_or(0);
            let disk_short = min_free.saturating_sub(free);
            vec![style.paint(
                &format!(
                    "{prefix} cache is empty (0 B) while free disk space ({}) is still {} below --min-free ({}).",
                    format_size(free),
                    format_size(disk_short),
                    format_size(min_free)
                ),
                &["yellow"],
            )]
        } else {
            vec![style.paint(&format!("{prefix} still over budget by 0 B."), &["yellow"])]
        }
    } else {
        vec![style.paint(
            &format!(
                "{prefix} still over budget by {}.",
                format_size(projected - result.budget)
            ),
            &["yellow"],
        )]
    };

    let Some(last) = result.plans.last() else {
        return lines;
    };
    let mut held: HashMap<&str, u64> = HashMap::new();
    for item in &last.skipped {
        *held.entry(item.reason.as_str()).or_default() += item.disk_bytes;
    }
    let mut sorted_held: Vec<(&str, u64)> = held.into_iter().collect();
    sorted_held.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (reason, total) in sorted_held {
        lines.push(format!(
            "  {} held back by packages {reason}",
            format_size(total)
        ));
    }
    if last.unattributed_bytes > 0 {
        lines.push(format!(
            "  {} is unattributed (no package name to pass to `uv cache clean`); only `uv cache prune` can touch it",
            format_size(last.unattributed_bytes)
        ));
    }
    if last.protected_bytes > 0 {
        lines.push(format!(
            "  {} is in protected buckets (managed Python interpreters, vulnerability database) which uvcw never evicts",
            format_size(last.protected_bytes)
        ));
    }
    lines
}

#[derive(Serialize)]
struct GcJson<'a> {
    schema_version: u32,
    cache_dir: &'a str,
    dry_run: bool,
    budget_bytes: u64,
    size_before_bytes: u64,
    size_after_bytes: u64,
    reclaimed_bytes: u64,
    over_budget: bool,
    atime_reliable: bool,
    bound_by: &'a str,
    free_before_bytes: Option<u64>,
    free_after_bytes: Option<u64>,
    rounds: usize,
    pruned: bool,
    prune_detail: &'a str,
    prune_steps: &'a [PruneStep],
    eviction_projection_conditional: bool,
    evicted: &'a [Eviction],
    evicted_count: usize,
    package_count: usize,
    failed: Vec<&'a Eviction>,
    skipped: &'a [Skipped],
    unattributed_bytes: u64,
    protected_bytes: u64,
    pruneable_bytes: u64,
    duration_seconds: f64,
}

pub fn to_json_value(result: &RunResult) -> serde_json::Value {
    let final_plan = result.plans.last();
    let payload = GcJson {
        schema_version: 1,
        cache_dir: &result.cache_dir,
        dry_run: result.dry_run,
        budget_bytes: result.budget,
        size_before_bytes: result.size_before,
        size_after_bytes: result.size_after,
        reclaimed_bytes: result.reclaimed(),
        over_budget: result.over_budget(),
        atime_reliable: result.atime_reliable,
        bound_by: &result.bound_by,
        free_before_bytes: result.free_before,
        free_after_bytes: result.free_after,
        rounds: result.rounds,
        pruned: result.pruned,
        prune_detail: &result.prune_detail,
        prune_steps: &result.prune_steps,
        eviction_projection_conditional: result.eviction_projection_conditional,
        evicted: &result.evicted,
        evicted_count: result.succeeded(),
        package_count: result.plans.first().map_or(0, |p| p.package_count),
        failed: result.failed(),
        skipped: &result.skipped,
        unattributed_bytes: final_plan.map_or(0, |p| p.unattributed_bytes),
        protected_bytes: final_plan.map_or(0, |p| p.protected_bytes),
        pruneable_bytes: final_plan.map_or(0, |p| p.pruneable_bytes),
        duration_seconds: result.duration,
    };
    serde_json::to_value(payload).expect("gc JSON serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_glob_normalization_and_matching() {
        assert_eq!(normalize_keep_pattern("NVIDIA_CUDA*"), "nvidia-cuda*");
        assert!(fnmatchcase(
            "nvidia-cuda-runtime",
            &normalize_keep_pattern("nvidia-*")
        ));
        assert!(fnmatchcase("torch", &normalize_keep_pattern("torch*")));
        assert!(!fnmatchcase("numpy", &normalize_keep_pattern("nvidia-*")));
        assert!(fnmatchcase("zope-a", &normalize_keep_pattern("zope_[ab]")));
        assert!(!fnmatchcase("zope-c", &normalize_keep_pattern("zope_[ab]")));
        assert_eq!(normalize_keep_pattern("foo[._]bar"), "foo[-]bar");
        assert!(fnmatchcase(
            "foo-bar",
            &normalize_keep_pattern("foo[._]bar")
        ));
        assert!(!fnmatchcase(
            "fooxbar",
            &normalize_keep_pattern("foo[._]bar")
        ));
        assert_eq!(normalize_keep_pattern("foo[._a]bar"), "foo[a-]bar");
        assert!(fnmatchcase(
            "foo-bar",
            &normalize_keep_pattern("foo[._a]bar")
        ));
        assert!(fnmatchcase(
            "fooabar",
            &normalize_keep_pattern("foo[._a]bar")
        ));
        assert!(!fnmatchcase(
            "foo0bar",
            &normalize_keep_pattern("foo[._a]bar")
        ));
        assert!(!fnmatchcase(
            "foo-bar",
            &normalize_keep_pattern("foo[!._]bar")
        ));
        assert!(fnmatchcase(
            "fooxbar",
            &normalize_keep_pattern("foo[!._]bar")
        ));
        assert_eq!(normalize_keep_pattern("foo[a-z._]bar"), "foo[a-z-]bar");
    }
}
