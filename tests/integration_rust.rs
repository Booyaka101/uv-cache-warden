use std::fs;
use std::path::Path;

use tempfile::tempdir;
use uv_cache_warden::attribute::{build, normalize_name};
use uv_cache_warden::discovery::{check_cachedir_tag, load_layout, CACHEDIR_TAG_SIGNATURE};
use uv_cache_warden::gc::{plan, SKIP_KEEP, SKIP_MIN_AGE};
use uv_cache_warden::report::{scan, SortOrder};

fn write_bytes(path: &Path, data: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, data).unwrap();
}

fn make_cache(root: &Path, with_tag: bool) {
    for b in [
        "archive-v0",
        "wheels-v6",
        "sdists-v9",
        "simple-v24",
        "builds-v0",
        "python-v0",
    ] {
        fs::create_dir_all(root.join(b)).unwrap();
    }
    if with_tag {
        write_bytes(&root.join("CACHEDIR.TAG"), CACHEDIR_TAG_SIGNATURE);
    }
}

fn add_pkg(root: &Path, name: &str, ver: &str, size: usize, archive_id: &str) {
    let wd = root.join("wheels-v6").join("pypi").join(name);
    fs::create_dir_all(&wd).unwrap();
    write_bytes(&wd.join(format!("{ver}-py3-none-any.http")), &[b'h'; 32]);
    write_bytes(
        &wd.join(format!("{ver}-py3-none-any")),
        format!("archive-v0/{archive_id}").as_bytes(),
    );
    write_bytes(
        &root
            .join("simple-v24")
            .join("pypi")
            .join(format!("{name}.rkyv")),
        &[b'r'; 64],
    );
    write_bytes(
        &root.join("archive-v0").join(archive_id).join("mod.py"),
        &vec![b'x'; size],
    );
}

#[test]
fn cachedir_tag_and_layout_guards() {
    let tmp = tempdir().unwrap();
    let empty = tmp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    assert!(load_layout(&empty, "test", false).is_err());
    assert!(load_layout(&empty, "test", true).is_ok());
    assert_eq!(check_cachedir_tag(&empty).0, "missing");

    make_cache(&empty, false);
    assert_eq!(check_cachedir_tag(&empty).0, "missing");
    write_bytes(&empty.join("CACHEDIR.TAG"), b"wrong");
    assert_eq!(check_cachedir_tag(&empty).0, "invalid");
    write_bytes(&empty.join("CACHEDIR.TAG"), CACHEDIR_TAG_SIGNATURE);
    assert_eq!(check_cachedir_tag(&empty).0, "ok");
}

#[test]
fn scan_attribution_shared_and_src_package() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    add_pkg(&root, "alpha", "1.0.0", 4096, "arch-alpha");
    add_pkg(&root, "src", "0.1.0", 2048, "arch-src");
    add_pkg(&root, "beta", "2.0.0", 1024, "arch-beta");
    // Shared archive between alpha and beta
    write_bytes(
        &root.join("archive-v0").join("arch-shared").join("s.py"),
        &[b's'; 2048],
    );
    for owner in ["alpha", "beta"] {
        write_bytes(
            &root
                .join("wheels-v6")
                .join("pypi")
                .join(owner)
                .join("9.0-py3-none-any"),
            b"archive-v0/arch-shared",
        );
    }
    // Unreferenced archive
    write_bytes(
        &root.join("archive-v0").join("arch-orphan").join("o.py"),
        &[b'o'; 1500],
    );
    // Stale archive version link must be ignored
    write_bytes(
        &root
            .join("wheels-v6")
            .join("pypi")
            .join("beta")
            .join("8.0-py3-none-any"),
        b"archive-v9/arch-stale",
    );
    write_bytes(
        &root.join("archive-v0").join("arch-stale").join("z.py"),
        &[b'z'; 500],
    );

    let layout = load_layout(&root, "test", false).unwrap();
    let mut noop = || {};
    let attr = build(&layout, &mut noop, false);
    assert_eq!(attr.sole_owner("arch-alpha"), Some("alpha"));
    assert_eq!(attr.sole_owner("arch-src"), Some("src"));
    assert_eq!(attr.sole_owner("arch-shared"), None);
    assert_eq!(attr.sole_owner("arch-stale"), None);

    let sc = scan(&layout, None, None, None, false).unwrap();
    assert_eq!(sc.shared_archives, 1);
    assert_eq!(sc.unreferenced_archives, 2);
    assert!(sc.packages.contains_key("src"));
    assert_eq!(sc.sorted_packages(SortOrder::Name)[0].name, "alpha");
}

#[test]
fn gc_plan_respects_keep_glob_and_min_age() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    add_pkg(&root, "nvidia-cuda", "12.0", 5000, "arch-nv");
    add_pkg(&root, "torch", "2.5", 4000, "arch-torch");
    add_pkg(&root, "numpy", "2.0", 3000, "arch-np");

    let layout = load_layout(&root, "test", false).unwrap();
    let sc = scan(&layout, None, None, None, false).unwrap();
    let keep = vec!["nvidia-*".to_string(), normalize_name("TORCH")];
    let p = plan(&sc, 1000, 0.0, &keep, None, &[]);
    assert_eq!(p.evict.len(), 1);
    assert_eq!(p.evict[0].name, "numpy");
    assert_eq!(
        p.skipped.iter().filter(|s| s.reason == SKIP_KEEP).count(),
        2
    );

    let p_age = plan(&sc, 1000, 86400.0, &keep, None, &[]);
    assert!(p_age.evict.is_empty());
    assert!(p_age.skipped.iter().any(|s| s.reason == SKIP_MIN_AGE));
}
