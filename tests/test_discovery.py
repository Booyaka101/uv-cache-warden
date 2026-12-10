import os

import pytest

from uv_cache_warden import discovery
from uv_cache_warden.discovery import DiscoveryError, bucket_prefix


@pytest.mark.parametrize(
    "name,expected",
    [
        ("wheels-v6", "wheels"),
        ("wheels-v7", "wheels"),
        ("sdists-v9", "sdists"),
        ("flat-index-v4", "flat-index"),
        ("archive-v0", "archive"),
        ("CACHEDIR.TAG", None),
        ("wheels", None),
        ("wheels-vX", None),
    ],
)
def test_bucket_prefix(name, expected):
    assert bucket_prefix(name) == expected


def test_layout_finds_buckets(cache):
    cache.add_package("rich")
    layout = cache.layout()
    assert layout.bucket_names["wheels"] == "wheels-v6"
    assert layout.bucket_names["archive"] == "archive-v0"
    assert layout.unknown == []


def test_layout_keeps_the_highest_bucket_version(cache):
    (cache.root / "wheels-v10").mkdir()
    layout = cache.layout()
    assert layout.bucket_names["wheels"] == "wheels-v10"
    assert layout.obsolete_buckets == ("wheels-v6",)


def test_layout_lists_all_obsolete_buckets_sorted(cache):
    (cache.root / "wheels-v7").mkdir()
    (cache.root / "wheels-v10").mkdir()
    (cache.root / "sdists-v11").mkdir()
    (cache.root / "quantum-v1").mkdir()
    layout = cache.layout()
    assert layout.bucket_names["wheels"] == "wheels-v10"
    assert layout.bucket_names["sdists"] == "sdists-v11"
    assert layout.obsolete_buckets == ("sdists-v9", "wheels-v6", "wheels-v7")
    assert layout.unknown == ["quantum-v1"]


def test_layout_flags_unknown_buckets(cache):
    (cache.root / "quantum-v1").mkdir()
    layout = cache.layout()
    assert layout.unknown == ["quantum-v1"]


def test_refuses_a_directory_with_no_buckets(tmp_path):
    (tmp_path / "Documents").mkdir()
    (tmp_path / "notes.txt").write_text("hello")
    with pytest.raises(DiscoveryError) as excinfo:
        discovery.load_layout(tmp_path)
    assert "no uv cache buckets" in str(excinfo.value)


def test_refuses_a_missing_directory(tmp_path):
    with pytest.raises(DiscoveryError) as excinfo:
        discovery.load_layout(tmp_path / "nope")
    assert "does not exist" in str(excinfo.value)


def test_refuses_a_file(tmp_path):
    target = tmp_path / "file"
    target.write_text("x")
    with pytest.raises(DiscoveryError):
        discovery.load_layout(target)


def test_refuses_the_home_directory(monkeypatch, tmp_path):
    home = tmp_path / "home"
    (home / "wheels-v6").mkdir(parents=True)
    monkeypatch.setattr(os.path, "expanduser", lambda path: str(home))
    with pytest.raises(DiscoveryError) as excinfo:
        discovery.load_layout(home)
    assert "home directory" in str(excinfo.value)


def test_discover_prefers_uv(cache, monkeypatch):
    from conftest import FakeUv

    monkeypatch.delenv("UVCW_CACHE_DIR", raising=False)
    cache.add_package("rich")
    uv = FakeUv(cache_dir=cache.root)
    root, source = discovery.discover_cache_dir(uv=uv)
    assert root == cache.root
    assert source == "uv cache dir"


def test_discover_falls_back_to_env(cache, monkeypatch):
    monkeypatch.setenv("UV_CACHE_DIR", str(cache.root))
    monkeypatch.delenv("UVCW_CACHE_DIR", raising=False)
    root, source = discovery.discover_cache_dir(uv=None)
    assert root == cache.root
    assert source == "$UV_CACHE_DIR"


def test_discover_reports_when_nothing_exists(monkeypatch, tmp_path):
    for name in ("UVCW_CACHE_DIR", "UV_CACHE_DIR", "XDG_CACHE_HOME", "LOCALAPPDATA"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(os.path, "expanduser", lambda path: str(tmp_path / "nowhere"))
    with pytest.raises(DiscoveryError) as excinfo:
        discovery.discover_cache_dir(uv=None)
    assert "Could not locate uv's cache" in str(excinfo.value)


def test_check_cachedir_tag_valid_and_missing(tmp_path):
    status, _ = discovery.check_cachedir_tag(tmp_path)
    assert status == "missing"

    tag = tmp_path / "CACHEDIR.TAG"
    tag.write_bytes(discovery.CACHEDIR_TAG_SIGNATURE + b"\n# created by uv\n")
    status, _ = discovery.check_cachedir_tag(tmp_path)
    assert status == "ok"


def test_check_cachedir_tag_rejects_corrupt_dir_and_unreadable(tmp_path, monkeypatch):
    tag = tmp_path / "CACHEDIR.TAG"
    tag.write_bytes(b"Signature: wrong")
    status, _ = discovery.check_cachedir_tag(tmp_path)
    assert status == "invalid"

    tag.unlink()
    tag.mkdir()
    status, _ = discovery.check_cachedir_tag(tmp_path)
    assert status == "invalid"

    tag.rmdir()
    tag.write_bytes(discovery.CACHEDIR_TAG_SIGNATURE)

    def boom(*_args, **_kwargs):
        raise PermissionError("denied")

    monkeypatch.setattr(os, "lstat", boom)
    status, detail = discovery.check_cachedir_tag(tmp_path)
    assert status == "invalid"
    assert "denied" in detail


@pytest.mark.skipif(os.name == "nt", reason="POSIX symlinks require no extra privilege")
def test_check_cachedir_tag_rejects_symlink(tmp_path):
    real = tmp_path / "real.tag"
    real.write_bytes(discovery.CACHEDIR_TAG_SIGNATURE)
    (tmp_path / "CACHEDIR.TAG").symlink_to(real)
    status, detail = discovery.check_cachedir_tag(tmp_path)
    assert status == "invalid"
    assert "symlink" in detail


def test_windows_fallback_prefers_localappdata_before_home(monkeypatch, tmp_path):
    for name in ("UVCW_CACHE_DIR", "UV_CACHE_DIR", "XDG_CACHE_HOME"):
        monkeypatch.delenv(name, raising=False)
    home = tmp_path / "home"
    local_app = tmp_path / "appdata"
    (home / ".cache" / "uv").mkdir(parents=True)
    (local_app / "uv" / "cache").mkdir(parents=True)
    monkeypatch.setattr(os.path, "expanduser", lambda _p: str(home))
    monkeypatch.setenv("LOCALAPPDATA", str(local_app))

    monkeypatch.setattr(discovery.sys, "platform", "win32")
    sources = [src for src, _ in discovery.candidate_dirs()]
    assert sources.index(r"%LOCALAPPDATA%\uv\cache") < sources.index("~/.cache/uv")
    root, source = discovery.discover_cache_dir(uv=None)
    assert root == local_app / "uv" / "cache"
    assert source == r"%LOCALAPPDATA%\uv\cache"

    monkeypatch.setattr(discovery.sys, "platform", "linux")
    sources = [src for src, _ in discovery.candidate_dirs()]
    assert sources.index("~/.cache/uv") < sources.index(r"%LOCALAPPDATA%\uv\cache")
    root, source = discovery.discover_cache_dir(uv=None)
    assert root == home / ".cache" / "uv"
    assert source == "~/.cache/uv"


def test_load_layout_guards_oserror_on_stat_and_resolve(monkeypatch, tmp_path):
    from pathlib import Path

    def raise_oserror(self):
        raise OSError("network unreachable")

    monkeypatch.setattr(Path, "exists", raise_oserror)
    with pytest.raises(DiscoveryError, match="Cannot inspect cache directory"):
        discovery.load_layout(tmp_path)

    monkeypatch.undo()
    target = tmp_path / "cache"
    (target / "wheels-v8").mkdir(parents=True)
    monkeypatch.setattr(Path, "resolve", raise_oserror)
    with pytest.raises(DiscoveryError, match="Cannot inspect cache directory"):
        discovery.load_layout(target)


def test_empty_cache_error_uses_wildcard_versions(tmp_path):
    (tmp_path / "empty").mkdir()
    with pytest.raises(DiscoveryError, match=r"wheels-v\*.*sdists-v\*"):
        discovery.load_layout(tmp_path / "empty")
