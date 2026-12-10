import io
import pytest

from uv_cache_warden import doctor
from uv_cache_warden.uvcmd import UvNotFound, UvTimeout

from conftest import FakeUv, write_file


@pytest.mark.parametrize("stage", ["version", "resolve_cache_dir", "cache_size"])
@pytest.mark.parametrize("error", [UvNotFound("uv disappeared"), UvTimeout(["uv"], 1)])
def test_subprocess_errors_remain_structured_diagnostics(cache, monkeypatch, stage, error):
    cache.add_package("rich")
    uv = FakeUv(cache.root, size=100)

    def fail(*args, **kwargs):
        raise error

    monkeypatch.setattr(uv, stage, fail)
    monkeypatch.setattr(doctor.Uv, "discover", lambda *args, **kwargs: uv)
    override = None if stage == "resolve_cache_dir" else cache.root
    result = doctor.diagnose(cache_dir=override)
    assert result.failed
    assert result.as_json()["healthy"] is False
    assert any(str(error) in check.detail for check in result.checks)
    assert uv.mutating_calls == []


@pytest.mark.parametrize(
    "uv_ver,expected_status,expected_healthy",
    [
        ("uv 0.13.13", doctor.WARN, True),
        ("uv 0.14.0", doctor.FAIL, False),
        ("uv 0.14.2 (deadbeef 2026-12-20)", doctor.FAIL, False),
    ],
)
def test_cachedir_tag_missing_on_nonempty_cache(cache, monkeypatch, uv_ver, expected_status, expected_healthy):
    cache.add_package("rich", size=4096)
    (cache.root / "CACHEDIR.TAG").unlink()
    uv = FakeUv(cache.root, size=4096)
    monkeypatch.setattr(uv, "version", lambda: uv_ver)
    monkeypatch.setattr(doctor.Uv, "discover", lambda *args, **kwargs: uv)

    result = doctor.diagnose(cache_dir=cache.root)
    tag_check = next(c for c in result.checks if c.name == "CACHEDIR.TAG")
    assert tag_check.status == expected_status
    assert "uv >= 0.14" in tag_check.detail
    assert result.as_json()["healthy"] is expected_healthy
    assert result.as_json()["schema_version"] == 1
    assert doctor.to_json(result) == result.as_json()


def test_cachedir_tag_ok_when_valid(cache, monkeypatch):
    cache.add_package("rich", size=4096)
    uv = FakeUv(cache.root, size=4096)
    monkeypatch.setattr(uv, "version", lambda: "uv 0.14.0")
    monkeypatch.setattr(doctor.Uv, "discover", lambda *args, **kwargs: uv)

    result = doctor.diagnose(cache_dir=cache.root)
    tag_check = next(c for c in result.checks if c.name == "CACHEDIR.TAG")
    assert tag_check.status == doctor.OK


def test_cachedir_tag_corrupt_fails_on_0_14(cache, monkeypatch):
    cache.add_package("rich", size=4096)
    (cache.root / "CACHEDIR.TAG").write_bytes(b"corrupt")
    uv = FakeUv(cache.root, size=4096)
    monkeypatch.setattr(uv, "version", lambda: "uv 0.14.0")
    monkeypatch.setattr(doctor.Uv, "discover", lambda *args, **kwargs: uv)

    result = doctor.diagnose(cache_dir=cache.root)
    tag_check = next(c for c in result.checks if c.name == "CACHEDIR.TAG")
    assert tag_check.status == doctor.FAIL


def test_atime_policy_unescapes_proc_mounts(tmp_path, monkeypatch):
    mount_dir = tmp_path / "my space" / "cache"
    mount_dir.mkdir(parents=True)
    escaped_mount = tmp_path.as_posix() + "/my\\040space"
    mounts_file = tmp_path / "mounts"
    mounts_file.write_text("D:\\134src {} ext4 rw,noatime 0 0\n".format(escaped_mount), encoding="utf-8")

    monkeypatch.setattr(doctor.os.path, "abspath", lambda p: str(p).replace("\\", "/"))
    policy = doctor._proc_mounts_atime_policy(mount_dir, mounts_path=str(mounts_file))
    assert policy is not None
    assert "D:\\src mounted at " in policy
    assert "my space" in policy
    assert "noatime" in policy


def test_obsolete_buckets_unknown_buckets_and_stat_errors_surfaced(cache, monkeypatch):
    cache.add_package("rich", size=10_000)
    write_file(cache.root / "wheels-v5" / "pypi" / "old" / "old.whl", 5_000)
    write_file(cache.root / "future-v1" / "x", 5_000)
    uv = FakeUv(cache.root, size=1)  # Triggers reconciliation WARN (> 2% delta)
    monkeypatch.setattr(doctor.Uv, "discover", lambda *args, **kwargs: uv)

    real_scan = doctor.report_mod.scan

    def scan_with_err(*args, **kwargs):
        s = real_scan(*args, **kwargs)
        s.stat_errors = 2
        return s

    monkeypatch.setattr(doctor.report_mod, "scan", scan_with_err)
    result = doctor.diagnose(cache_dir=cache.root)

    checks = {c.name: c for c in result.checks}
    assert checks["obsolete buckets"].status == doctor.WARN
    assert "wheels-v5" in checks["obsolete buckets"].detail
    assert checks["unknown buckets"].status == doctor.WARN
    assert checks["scan errors"].status == doctor.WARN
    assert checks["reconciliation"].status == doctor.WARN

    rendered = doctor.render(result)
    assert "[ ok ]" in rendered
    assert "[warn]" in rendered
