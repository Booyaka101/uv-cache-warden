use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::tempdir;
use uv_cache_warden::attribute::{build, normalize_name};
use uv_cache_warden::discovery::{check_cachedir_tag, load_layout, CACHEDIR_TAG_SIGNATURE};
use uv_cache_warden::gc::{plan, SKIP_KEEP, SKIP_MIN_AGE};
use uv_cache_warden::report::{scan, SortOrder};
use uv_cache_warden::uvcmd::{Uv, UvError};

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
    // Stale archive version link must be ignored and must not inflate versions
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
    // Dangling link to missing archive must not inflate versions either
    write_bytes(
        &root
            .join("wheels-v6")
            .join("pypi")
            .join("alpha")
            .join("7.0-py3-none-any"),
        b"archive-v0/arch-missing",
    );

    let layout = load_layout(&root, "test", false).unwrap();
    let mut noop = || {};
    let attr = build(&layout, &mut noop, false);
    assert_eq!(attr.sole_owner("arch-alpha"), Some("alpha"));
    assert_eq!(attr.sole_owner("arch-src"), Some("src"));
    assert_eq!(attr.sole_owner("arch-shared"), None);
    assert_eq!(attr.sole_owner("arch-stale"), None);
    assert_eq!(attr.unresolved_links, 1);

    let sc = scan(&layout, None, None, None, false).unwrap();
    assert_eq!(sc.shared_archives, 1);
    assert_eq!(sc.unreferenced_archives, 2);
    // Each has its own version plus the valid shared 9.0 link; dangling 7.0 and stale 8.0 are ignored.
    assert_eq!(sc.packages["alpha"].versions, 2);
    assert_eq!(sc.packages["beta"].versions, 2);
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

fn find_python() -> String {
    for candidate in ["python3", "python"] {
        if let Ok(status) = Command::new(candidate).args(["-c", "import sys"]).status() {
            if status.success() {
                return candidate.to_string();
            }
        }
    }
    panic!("python3 or python is required for fake-uv integration tests");
}

fn write_fake_uv(dir: &Path, script_body: &str) -> PathBuf {
    let py = find_python();
    let script = dir.join("fake_uv.py");
    write_bytes(&script, script_body.as_bytes());
    #[cfg(windows)]
    {
        let wrapper = dir.join("fake_uv.cmd");
        let content = format!("@echo off\r\n\"{py}\" \"{}\" %*\r\n", script.display());
        write_bytes(&wrapper, content.as_bytes());
        wrapper
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = dir.join("fake_uv.sh");
        let content = format!("#!/bin/sh\nexec \"{py}\" \"{}\" \"$@\"\n", script.display());
        write_bytes(&wrapper, content.as_bytes());
        let mut perms = fs::metadata(&wrapper).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&wrapper, perms).unwrap();
        wrapper
    }
}

#[test]
fn cli_keep_flag_overrides_env() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    add_pkg(&root, "torch", "2.5", 4096, "arch-torch");
    add_pkg(&root, "numpy", "2.0", 4096, "arch-numpy");
    let uv = write_fake_uv(
        tmp.path(),
        r#"
import sys
args = sys.argv[1:]
if "--version" in args:
    print("uv 0.13.13")
elif args[:2] == ["cache", "size"]:
    print("20000")
else:
    print("unexpected", args, file=sys.stderr)
    sys.exit(1)
"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .env("UVCW_KEEP", "torch")
        .args([
            "gc",
            "--cache-dir",
            root.to_str().unwrap(),
            "--uv",
            uv.to_str().unwrap(),
            "--max-size",
            "100",
            "--keep",
            "numpy",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let evicted: Vec<&str> = json["evicted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    let skipped: Vec<&str> = json["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(evicted.contains(&"torch"), "evicted={evicted:?}");
    assert!(!evicted.contains(&"numpy"), "evicted={evicted:?}");
    assert!(skipped.contains(&"numpy"), "skipped={skipped:?}");
    assert!(!skipped.contains(&"torch"), "skipped={skipped:?}");
}

#[test]
fn non_utf8_subprocess_output_does_not_truncate() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    add_pkg(&root, "alpha", "1.0", 2048, "arch-alpha");
    let uv = write_fake_uv(
        tmp.path(),
        r#"
import sys
args = sys.argv[1:]
if "--version" in args:
    print("uv 0.13.13")
elif args[:2] == ["cache", "size"]:
    sys.stdout.buffer.write(b"banner \xff\xfe bytes\n123456\n")
    sys.stderr.buffer.write(b"note \xff\xfe localized\n")
    sys.stdout.flush()
    sys.stderr.flush()
elif args[:2] == ["cache", "dir"]:
    sys.stdout.buffer.write(b"prefix \xff\xfe\n" + sys.argv[0].encode("utf-8") + b"\n")
    sys.stdout.flush()
"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .args([
            "report",
            "--cache-dir",
            root.to_str().unwrap(),
            "--uv",
            uv.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["uv_cache_size_bytes"].as_u64(), Some(123_456));
}

#[test]
fn cas_interleaved_prune_continues_and_avoids_redundant_final() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    // Each package is ~6 KiB so round 1 (10000 -> budget 4500) plans only 1 package.
    add_pkg(&root, "pkg-a", "1.0", 6000, "arch-a");
    add_pkg(&root, "pkg-b", "1.0", 6000, "arch-b");

    // Case 1: cleaning pkg-a leaves size at 10000 until intermediate prune drops it to 6000;
    // round 2 cleans pkg-b (size stays 6000) and intermediate prune drops it to 2000.
    let state_path = tmp.path().join("state.json");
    let uv = write_fake_uv(
        tmp.path(),
        &format!(
            r#"
import json, os, sys
STATE = r"{}"
args = sys.argv[1:]
if os.path.exists(STATE):
    st = json.load(open(STATE))
else:
    st = {{"size": 10000, "pending_free": 0, "prunes": 0}}
def save():
    json.dump(st, open(STATE, "w"))
if "--version" in args:
    print("uv 0.13.13")
elif args[:2] == ["cache", "size"]:
    print(st["size"])
elif args[:2] == ["cache", "clean"]:
    st["pending_free"] += 4000
    save()
elif args[:2] == ["cache", "prune"]:
    st["prunes"] += 1
    if st["pending_free"] > 0:
        st["size"] = max(1000, st["size"] - st["pending_free"])
        st["pending_free"] = 0
    save()
"#,
            state_path.display()
        ),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .args([
            "gc",
            "--cache-dir",
            root.to_str().unwrap(),
            "--uv",
            uv.to_str().unwrap(),
            "--max-size",
            "4500",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let stages: Vec<&str> = json["prune_steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["stage"].as_str().unwrap())
        .collect();
    assert_eq!(stages, vec!["initial", "intermediate", "intermediate"]);
    assert_eq!(json["rounds"].as_u64(), Some(2));
    assert_eq!(json["evicted_count"].as_u64(), Some(2));
    assert_eq!(json["size_after_bytes"].as_u64(), Some(2000));
    assert_eq!(json["over_budget"].as_bool(), Some(false));

    // Case 2: --no-prune stops after round 1 with zero prune calls.
    let _ = fs::remove_file(&state_path);
    let out_np = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .args([
            "gc",
            "--cache-dir",
            root.to_str().unwrap(),
            "--uv",
            uv.to_str().unwrap(),
            "--max-size",
            "4500",
            "--no-prune",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out_np.status.success());
    let json_np: Value = serde_json::from_slice(&out_np.stdout).unwrap();
    assert_eq!(json_np["prune_steps"].as_array().unwrap().len(), 0);
    assert_eq!(json_np["rounds"].as_u64(), Some(1));
    assert_eq!(json_np["over_budget"].as_bool(), Some(true));
}

#[test]
fn timeout_and_interrupt_reap_child_and_join_threads() {
    let tmp = tempdir().unwrap();
    let marker = tmp.path().join("survived.txt");
    let py = find_python();
    let script = format!(
        "import time; time.sleep(5); open(r'{}', 'w').write('survived')",
        marker.display()
    );
    let uv = Uv::discover(Some(&py), None, 0.3, false).unwrap();
    let t0 = Instant::now();
    let err = uv.run(&["-c", &script], true).unwrap_err();
    assert!(matches!(err, UvError::Timeout { .. }), "got {err:?}");
    assert!(t0.elapsed() < Duration::from_secs(3));
    assert!(!marker.exists());

    let uv_int = Uv::discover(Some(&py), None, 10.0, false).unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    let flag_bg = Arc::clone(&flag);
    let setter = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        flag_bg.store(true, Ordering::Release);
    });
    let t1 = Instant::now();
    let err = uv_int
        .run_with_interrupt(&["-c", &script], true, &flag)
        .unwrap_err();
    setter.join().unwrap();
    assert!(matches!(err, UvError::Interrupted { .. }), "got {err:?}");
    assert!(t1.elapsed() < Duration::from_secs(3));
    thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists());
}

#[test]
fn cli_json_file_rejects_readonly_before_mutation() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("cache");
    make_cache(&root, true);
    add_pkg(&root, "alpha", "1.0", 2048, "arch-alpha");
    let out_file = tmp.path().join("report.json");
    fs::write(&out_file, b"keep-me").unwrap();
    let mut perms = fs::metadata(&out_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&out_file, perms).unwrap();

    let called = tmp.path().join("uv_called.txt");
    let uv = write_fake_uv(
        tmp.path(),
        &format!(
            "open(r\"{}\", \"w\").write(\"yes\")\nprint(\"uv 0.13.13\")\n",
            called.display()
        ),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .args([
            "gc",
            "--cache-dir",
            root.to_str().unwrap(),
            "--uv",
            uv.to_str().unwrap(),
            "--max-size",
            "10",
            "--json-file",
            out_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let is_root = cfg!(unix) && std::env::var("USER").as_deref() == Ok("root");
    if !is_root {
        assert!(!out.status.success());
        assert!(!called.exists());
        assert_eq!(fs::read(&out_file).unwrap(), b"keep-me");
    }

    let mut restore = fs::metadata(&out_file).unwrap().permissions();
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
    let _ = fs::set_permissions(&out_file, restore);
}

#[cfg(unix)]
#[test]
fn sigint_reaps_active_uv_child() {
    let tmp = tempdir().unwrap();
    let pid_file = tmp.path().join("uv.pid");
    let uv = write_fake_uv(
        tmp.path(),
        &format!(
            "import os, time\nopen(r'{}', 'w').write(str(os.getpid()))\ntime.sleep(30)\n",
            pid_file.display()
        ),
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_uvcw"))
        .args(["doctor", "--uv", uv.to_str().unwrap()])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pid_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(pid_file.exists(), "fake uv never started");
    let uv_pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    thread::sleep(Duration::from_millis(100));
    let alive = unsafe { libc::kill(uv_pid, 0) == 0 };
    assert!(!alive, "fake uv child pid {uv_pid} was still alive");
}
