import json
import os
from pathlib import Path
import subprocess
import sys
import textwrap

import pytest

from uv_cache_warden import __version__, gc

from conftest import FakeUv

ROOT = Path(__file__).resolve().parents[1]


@pytest.mark.parametrize(
    "mode",
    [
        "prune-only",
        "dry-run",
        "report",
        "clean",
        "failed-prune",
        "over-budget-bound",
        "doctor-healthy",
        "doctor-unhealthy",
    ],
)
def test_action_outputs_and_summary(cache, tmp_path, mode):
    cache.add_package("cold", size=100_000)
    size = [200_000]
    uv = FakeUv(cache.root, size=lambda: size[0], prune_effect=lambda: size.__setitem__(0, 100_000))
    if mode == "report":
        data = {
            "total": {"disk_bytes": 2 * 1024**3},
            "package_count": 3,
            "unattributed": {"disk_bytes": 1024},
            "protected": {"disk_bytes": 2 * 1024**2},
            "uv_cache_size_bytes": 2 * 1024**3,
        }
    elif mode == "doctor-healthy":
        data = {
            "uvcw_version": __version__,
            "healthy": True,
            "checks": [
                {"name": "uv", "status": "ok", "detail": "0.13.13"},
                {"name": "bucket sizes", "status": "ok", "detail": "wheels-v8", "buckets": {"wheels-v8": 200_000}},
                {
                    "name": "reconciliation",
                    "status": "ok",
                    "detail": "ok",
                    "uvcw_bytes": 200_000,
                    "uv_cache_size_bytes": 200_000,
                },
            ],
        }
    elif mode == "doctor-unhealthy":
        data = {
            "ok": False,
            "checks": [{"name": "CACHEDIR.TAG", "status": "fail", "detail": "missing"}],
        }
    elif mode == "over-budget-bound":
        uv_no_prune = FakeUv(cache.root, size=lambda: 200_000)
        data = gc.to_json(
            gc.run(
                cache.layout(),
                uv_no_prune,
                budget=50_000,
                keep=["cold"],
                prune=False,
                bound_by="--min-free",
            )
        )
    else:
        data = gc.to_json(gc.run(cache.layout(), uv, budget=100_000, dry_run=mode == "dry-run"))
        if mode == "clean":
            data["evicted_count"] = 1
        if mode == "failed-prune":
            data["prune_steps"][0]["ok"] = False
            data["over_budget"] = True
    result = tmp_path / "result.json"
    result.write_text(json.dumps(data), encoding="utf-8")
    output, summary = tmp_path / "outputs", tmp_path / "summary"
    source = (ROOT / "action.yml").read_text(encoding="utf-8")
    script = textwrap.dedent(source.split("<<'PY'\n", 1)[1].split("\n        PY", 1)[0])
    env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_STEP_SUMMARY=str(summary), UVCW_SUMMARY="true")
    proc = subprocess.run([sys.executable, "-", str(result)], input=script, env=env,
                          capture_output=True, text=True, timeout=30)
    assert proc.returncode == 0, proc.stderr
    values = dict(line.split("=", 1) for line in output.read_text().splitlines())
    assert set(values) == {"size-before", "size-after", "reclaimed", "evicted", "over-budget", "json-path"}
    if mode == "report":
        expected_after = 2 * 1024**3
        expected_over = "false"
    elif mode == "doctor-healthy":
        expected_after = 200_000
        expected_over = "false"
    elif mode == "doctor-unhealthy":
        expected_after = 0
        expected_over = "true"
    else:
        expected_after = data["size_after_bytes"]
        expected_over = "true" if data["over_budget"] else "false"
    assert int(values["size-after"]) == expected_after
    assert int(values["evicted"]) == data.get("evicted_count", 0)
    assert values["over-budget"] == expected_over
    text = summary.read_text()
    if mode == "prune-only":
        assert "Budget met by initial prune; no packages cleaned." in text
        assert "| initial prune | ok; cache after 97.7 KiB |" in text
    elif mode == "dry-run":
        assert "package evictions are conditional" in text
        assert "Cache after is measured and unchanged" in text
    elif mode == "failed-prune":
        assert "| initial prune | failed;" in text
        assert "Budget met by initial prune" not in text
    elif mode == "over-budget-bound":
        assert "| budget | 48.8 KiB (--min-free) |" in text
        assert "Still over budget (--min-free) by 146.5 KiB." in text
        assert "Held back:" in text and "kept by --keep" in text
    elif mode == "report":
        assert "| cache size | 2.0 GiB |" in text
        assert "| packages | 3 |" in text
        assert "| unattributed | 1.0 KiB |" in text
        assert "| protected | 2.0 MiB |" in text
    elif mode == "doctor-healthy":
        assert "| healthy | true |" in text
        assert "| cache size | 195.3 KiB |" in text
        assert "| uv | [ok] 0.13.13 |" in text
    elif mode == "doctor-unhealthy":
        assert "| healthy | false |" in text
        assert "| cache size | 0 B |" in text
        assert "| CACHEDIR.TAG | [fail] missing |" in text
    else:
        assert "Budget met by initial prune" not in text


def test_release_versions_and_workflow_guards_match():
    action = (ROOT / "action.yml").read_text(encoding="utf-8")
    manifest = (ROOT / "pyproject.toml").read_text(encoding="utf-8")
    ci = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    assert 'default: "{}"'.format(__version__) in action
    assert 'version = "{}"'.format(__version__) in manifest
    assert 'Programming Language :: Python :: 3.14' in manifest
    assert ci.count('version: "0.13.13"') == 2
    assert ci.count("astral-sh/setup-uv@v10.4.2") == 2
    assert '"3.14"' in ci
    for os_name in ("ubuntu-latest", "macos-latest", "windows-latest"):
        assert os_name in ci
    assert "mode: doctor" in ci
    assert "python -m pytest -q -m integration" in ci
    assert '"${{ runner.temp }}/clean/bin/uv-cache-warden" --version' in ci
    assert "uses: ./" in ci and "version: local" in ci


@pytest.mark.skipif(os.name == "nt", reason="Action shell regressions require POSIX bash")
@pytest.mark.parametrize(
    "scenario",
    ["no-result", "invalid-json", "output-error", "no-prune", "fail-over", "doctor", "doctor-fail"],
)
def test_action_shell_fails_closed_and_passes_options(tmp_path, scenario):
    source = (ROOT / "action.yml").read_text(encoding="utf-8")
    script = textwrap.dedent(source.split("    - name: Run uv-cache-warden", 1)[1].split("      run: |\n", 1)[1])
    stub = tmp_path / "uvcw"
    stub.write_text("#!/usr/bin/env python3\n" + textwrap.dedent("""\
        import json, os, sys
        from pathlib import Path
        mode = os.environ['SCENARIO']
        target = Path(sys.argv[sys.argv.index('--json-file') + 1])
        if mode in ('doctor', 'doctor-fail'):
            if sys.argv[1] != 'doctor':
                sys.exit(9)
            healthy = mode == 'doctor'
            target.write_text(json.dumps({
                'healthy': healthy,
                'checks': [{'name': 'uv', 'status': 'ok' if healthy else 'fail', 'detail': 'checked'}],
            }))
            sys.exit(0 if healthy else 1)
        if mode == 'no-result':
            sys.exit(0)
        if mode == 'invalid-json':
            target.write_text('{')
            sys.exit(0)
        if mode == 'no-prune' and '--no-prune' not in sys.argv:
            sys.exit(9)
        target.write_text(json.dumps({
            'size_before_bytes': 200, 'size_after_bytes': 100,
            'reclaimed_bytes': 100, 'evicted_count': 1,
            'over_budget': mode == 'fail-over',
        }))
        sys.exit(2 if mode == 'fail-over' else 0)
        """))
    stub.chmod(0o755)
    output = tmp_path / "outputs"
    if scenario == "output-error":
        output.mkdir()
    is_doctor = scenario in ("doctor", "doctor-fail")
    env = dict(os.environ, SCENARIO=scenario, PATH=str(tmp_path) + os.pathsep + os.environ["PATH"],
               RUNNER_TEMP=str(tmp_path), UVCW_CACHE_DIR="",
               UVCW_MODE="doctor" if is_doctor else "gc",
               UVCW_MAX_SIZE="" if is_doctor else "100",
               UVCW_MIN_FREE="", UVCW_FAIL_OVER="true", UVCW_NO_PRUNE="true", UVCW_SUMMARY="false",
               GITHUB_OUTPUT=str(output))
    proc = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True, timeout=30)
    expected = 0 if scenario in ("no-prune", "doctor") else 2 if scenario == "fail-over" else 1
    assert proc.returncode == expected, proc.stdout + proc.stderr
    if is_doctor:
        values = dict(line.split("=", 1) for line in output.read_text().splitlines())
        assert values["over-budget"] == ("false" if scenario == "doctor" else "true")
