//! Map cache paths back to package names accepted by `uv cache clean`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use crate::discovery::CacheLayout;
use crate::sizing::scandir_tree;

const MAX_LINK_BYTES: u64 = 512;
const SIDECAR_SUFFIXES: &[&str] = &[".lock", ".whl", ".http", ".rev", ".msgpack"];
const ALWAYS_SIDECAR_NAMES: &[&str] = &[".lock", ".gitignore"];

fn link_content_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^archive-v(\d+)[/\\]([^/\\\s]+)$").unwrap())
}

fn package_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?$").unwrap())
}

fn normalize_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.]+").unwrap())
}

pub fn is_package_name(name: &str) -> bool {
    package_name_re().is_match(name)
}

pub fn normalize_name(name: &str) -> String {
    normalize_re().replace_all(name, "-").to_ascii_lowercase()
}

#[derive(Debug, Clone)]
pub struct LinkRef {
    pub referrer: PathBuf,
    pub archive_id: String,
    pub package: Option<String>,
}

#[derive(Debug, Default)]
pub struct Attribution {
    pub archive_owners: HashMap<String, HashSet<Option<String>>>,
    pub links: Vec<LinkRef>,
    pub package_versions: HashMap<String, HashSet<String>>,
    pub unresolved_links: u64,
}

impl Attribution {
    pub fn sole_owner(&self, archive_id: &str) -> Option<&str> {
        let owners = self.archive_owners.get(archive_id)?;
        if owners.len() == 1 {
            owners.iter().next()?.as_deref()
        } else {
            None
        }
    }

    pub fn note_version(&mut self, package: &str, version: &str) {
        if !version.is_empty() {
            self.package_versions
                .entry(package.to_string())
                .or_default()
                .insert(version.to_string());
        }
    }
}

pub fn package_from_parts(bucket: &str, parts: &[String]) -> Option<String> {
    let kind = parts.first()?.as_str();
    match bucket {
        "simple" => match (kind, parts.get(1), parts.get(2)) {
            ("pypi", Some(p), _) => strip_rkyv(p),
            ("index", _, Some(p)) => strip_rkyv(p),
            _ => None,
        },
        "wheels" => match (kind, parts.get(1), parts.get(2)) {
            ("pypi", Some(p), _) => valid_name(p),
            ("index" | "url", _, Some(p)) => valid_name(p),
            _ => None,
        },
        "sdists" => match (kind, parts.get(1), parts.get(2)) {
            ("pypi", Some(p), _) => valid_name(p),
            ("index", _, Some(p)) => valid_name(p),
            _ => None,
        },
        _ => None,
    }
}

pub fn version_from_parts(bucket: &str, parts: &[String]) -> Option<String> {
    let kind = parts.first()?.as_str();
    match bucket {
        "wheels" => match kind {
            "pypi" => parts.get(2).and_then(|s| wheel_version(s)),
            "index" | "url" => parts.get(3).and_then(|s| wheel_version(s)),
            _ => None,
        },
        "sdists" => match kind {
            "pypi" => parts.get(2).cloned(),
            "index" => parts.get(3).cloned(),
            _ => None,
        },
        _ => None,
    }
}

pub fn read_link(path: &Path, archive_version: Option<u64>) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    let content = if meta.file_type().is_symlink() {
        let target = fs::read_link(path).ok()?;
        let joined = path.parent().map(|p| p.join(&target)).unwrap_or(target);
        let norm = normalize_lexical(&joined);
        let name = norm.file_name()?.to_string_lossy();
        let parent_name = norm.parent()?.file_name()?.to_string_lossy();
        format!("{parent_name}/{name}")
    } else if !meta.file_type().is_file() || meta.len() > MAX_LINK_BYTES {
        return None;
    } else {
        let mut file = fs::File::open(path).ok()?;
        let mut buf = Vec::new();
        file.by_ref()
            .take(MAX_LINK_BYTES + 1)
            .read_to_end(&mut buf)
            .ok()?;
        String::from_utf8(buf).ok()?.trim().to_string()
    };

    let caps = link_content_re().captures(&content)?;
    let ver: u64 = caps[1].parse().ok()?;
    let id = &caps[2];
    if id == "." || id == ".." {
        return None;
    }
    if let Some(expected) = archive_version {
        if ver != expected {
            return None;
        }
    }
    Some(id.to_string())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub fn build(layout: &CacheLayout, on_entry: &mut dyn FnMut(), record_links: bool) -> Attribution {
    let mut attribution = Attribution::default();
    let archive_root = layout.path("archive");
    let archive_version = layout
        .bucket_names
        .get("archive")
        .and_then(|n| bucket_version(n));

    for bucket in ["wheels", "sdists"] {
        let Some(root) = layout.path(bucket) else {
            continue;
        };
        scandir_tree(root, should_prune, |entry, parts| {
            on_entry();
            if is_sidecar(parts) {
                return;
            }
            let path = entry.path();
            let package = package_from_parts(bucket, parts);
            if let Some(pkg) = &package {
                if let Some(ver) = version_from_parts(bucket, parts) {
                    attribution.note_version(pkg, &ver);
                }
            }
            let Some(archive_id) = read_link(&path, archive_version) else {
                return;
            };
            if let Some(arch) = archive_root {
                if !arch.join(&archive_id).is_dir() {
                    attribution.unresolved_links += 1;
                    return;
                }
            }
            if record_links {
                attribution.links.push(LinkRef {
                    referrer: path,
                    archive_id: archive_id.clone(),
                    package: package.clone(),
                });
            }
            attribution
                .archive_owners
                .entry(archive_id)
                .or_default()
                .insert(package);
        });
    }

    attribution
}

fn bucket_version(bucket_name: &str) -> Option<u64> {
    bucket_name.rsplit_once("-v")?.1.parse().ok()
}

fn should_prune(parts: &[String]) -> bool {
    let Some(name) = parts.last().map(String::as_str) else {
        return false;
    };
    if ALWAYS_SIDECAR_NAMES.contains(&name) {
        return true;
    }
    if name == "src" {
        if parts.len() < 3 {
            return false;
        }
        if parts.len() == 3 && matches!(parts[0].as_str(), "index" | "url") {
            return false;
        }
        return true;
    }
    false
}

fn is_sidecar(parts: &[String]) -> bool {
    if should_prune(parts) {
        return true;
    }
    let Some(name) = parts.last() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    SIDECAR_SUFFIXES.iter().any(|suf| lower.ends_with(suf))
}

fn valid_name(name: &str) -> Option<String> {
    is_package_name(name).then(|| normalize_name(name))
}

fn strip_rkyv(name: &str) -> Option<String> {
    name.strip_suffix(".rkyv").and_then(valid_name)
}

fn wheel_version(entry: &str) -> Option<String> {
    let head = entry.split_once('-').map(|(h, _)| h).unwrap_or(entry);
    (!head.is_empty()).then(|| head.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_normalization_and_validation() {
        assert_eq!(normalize_name("Zope.Interface__foo"), "zope-interface-foo");
        assert!(is_package_name("torch"));
        assert!(is_package_name("nvidia-cuda-runtime-cu12"));
        assert!(!is_package_name("-bad"));
        assert!(!is_package_name("bad/name"));
    }

    #[test]
    fn package_from_parts_layouts() {
        let p: Vec<String> = ["pypi", "My_Pkg", "1.0.0-py3-none-any"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(package_from_parts("wheels", &p).as_deref(), Some("my-pkg"));
        assert_eq!(version_from_parts("wheels", &p).as_deref(), Some("1.0.0"));
        let s: Vec<String> = ["pypi", "My_Pkg.rkyv"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(package_from_parts("simple", &s).as_deref(), Some("my-pkg"));
    }
}
