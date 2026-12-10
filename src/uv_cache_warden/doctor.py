"""Environment diagnostics: what uvcw can see, and what it will get wrong here.

The two questions worth answering before trusting a budget are whether our byte count agrees
with uv's, and whether access times mean anything on this filesystem. Both are checked against
the real machine rather than assumed.
"""

import os
import platform
import re
import shutil
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, List, Optional, Tuple

from . import __version__, report as report_mod
from .discovery import (
    PROTECTED_PREFIXES,
    DiscoveryError,
    check_cachedir_tag,
    discover_cache_dir,
    load_layout,
)
from .sizing import POSIX, format_size
from .style import Style, labelled
from .uvcmd import DEFAULT_TIMEOUT, Uv, UvError

OK = "ok"
WARN = "warn"
FAIL = "fail"


@dataclass
class Check:
    name: str
    status: str
    detail: str
    extra: dict = field(default_factory=dict)

    def as_json(self) -> dict:
        return {"name": self.name, "status": self.status, "detail": self.detail, **self.extra}


@dataclass
class Diagnosis:
    checks: List[Check] = field(default_factory=list)

    def add(self, name: str, status: str, detail: str, **extra: object) -> None:
        self.checks.append(Check(name, status, detail, dict(extra)))

    @property
    def failed(self) -> bool:
        return any(check.status == FAIL for check in self.checks)

    def as_json(self) -> dict:
        return {
            "schema_version": 1,
            "uvcw_version": __version__,
            "healthy": not self.failed,
            "checks": [check.as_json() for check in self.checks],
        }


def to_json(diagnosis: Diagnosis) -> dict:
    return diagnosis.as_json()


def atime_policy(path: Path) -> Optional[str]:
    """A definitive answer about access-time tracking, when the OS can give one.

    Windows disables NTFS last-access updates by default, and Linux mounts are commonly
    `relatime` or `noatime`. Either turns LRU into write-order, which is worth saying out loud
    rather than inferring from timestamps.
    """
    if os.name == "nt":
        return _windows_atime_policy()
    return _proc_mounts_atime_policy(path)


def _windows_atime_policy() -> Optional[str]:
    try:
        import winreg

        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\FileSystem",
        ) as key:
            value, _ = winreg.QueryValueEx(key, "NtfsDisableLastAccessUpdate")
    except (ImportError, OSError):
        return None
    # Bit 0 set means updates are disabled; bit 1 means the value is system-managed.
    return "NtfsDisableLastAccessUpdate={} (updates {})".format(
        value, "disabled" if int(value) & 1 else "enabled"
    )


def _proc_mounts_atime_policy(
    path: Path, mounts_path: str = "/proc/self/mounts"
) -> Optional[str]:
    try:
        with open(mounts_path, "r") as handle:
            mounts = [line.split() for line in handle]
    except OSError:
        return None
    best = None
    for fields in mounts:
        if len(fields) < 4:
            continue
        point = _unescape_mount(fields[1])
        if _under(path, point):
            if best is None or len(point) > len(best[1]):
                best = (_unescape_mount(fields[0]), point, fields[3])
    if best is None:
        return None
    options = [opt for opt in best[2].split(",") if opt in ("noatime", "relatime", "strictatime")]
    return "{} mounted at {} with {}".format(
        best[0], best[1], ",".join(options) if options else "default atime options"
    )


_MOUNT_ESCAPE_RE = re.compile(r"\\([0-7]{3})")


def _unescape_mount(text: str) -> str:
    return _MOUNT_ESCAPE_RE.sub(lambda m: chr(int(m.group(1), 8)), text)


def _parse_uv_version(raw: Optional[str]) -> Optional[Tuple[int, int, int]]:
    if not raw:
        return None
    match = re.search(r"\b(\d+)\.(\d+)\.(\d+)\b", raw)
    if match is None:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def _under(path: Path, mount_point: str) -> bool:
    here = os.path.abspath(str(path))
    return here == mount_point or here.startswith(mount_point.rstrip("/") + "/")


def diagnose(
    cache_dir: Optional[Path] = None,
    uv_path: Optional[str] = None,
    progress: Optional[Callable[[int], None]] = None,
    timeout: float = DEFAULT_TIMEOUT,
) -> Diagnosis:
    result = Diagnosis()
    result.add(
        "uv-cache-warden",
        OK,
        "{} on Python {} ({})".format(
            __version__, platform.python_version(), platform.platform()
        ),
        version=__version__,
        python=platform.python_version(),
        platform=platform.platform(),
        executable=sys.executable,
    )

    uv: Optional[Uv] = None
    uv_version_str: Optional[str] = None
    try:
        uv = Uv.discover(uv_path, echo=False, timeout=timeout)
        uv_version_str = uv.version()
        result.add("uv", OK, "{} at {}".format(uv_version_str, uv.executable), path=uv.executable)
    except UvError as exc:
        result.add("uv", FAIL, str(exc))
        uv = None

    try:
        root, source = discover_cache_dir(uv=uv, override=cache_dir)
    except (DiscoveryError, UvError) as exc:
        result.add("cache directory", FAIL, str(exc))
        return result
    result.add("cache directory", OK, "{} (from {})".format(root, source), path=str(root))

    try:
        layout = load_layout(root, source=source)
    except DiscoveryError as exc:
        result.add("cache layout", FAIL, str(exc))
        return result

    if uv is not None:
        uv.cache_dir = layout.root

    result.add(
        "buckets",
        OK,
        ", ".join(sorted(layout.bucket_names.values())),
        found=sorted(layout.bucket_names.values()),
    )
    if layout.unknown:
        result.add(
            "unknown buckets",
            WARN,
            "{} look like uv buckets but are not ones this version knows. Their bytes count "
            "toward the total and are never attributed.".format(", ".join(sorted(layout.unknown))),
            names=sorted(layout.unknown),
        )
    if layout.obsolete_buckets:
        result.add(
            "obsolete buckets",
            WARN,
            "{} are older bucket generations left behind by an earlier uv version. "
            "`uv cache prune` reclaims them.".format(", ".join(layout.obsolete_buckets)),
            names=list(layout.obsolete_buckets),
        )

    try:
        scan = report_mod.scan(layout, uv, progress=progress)
    except UvError as exc:
        result.add("cache scan", FAIL, str(exc))
        return result

    tag_status, tag_detail = check_cachedir_tag(layout.root)
    nonempty = scan.total.files > 0 or scan.total.dirs > 1 or bool(layout.buckets)
    parsed_uv = _parse_uv_version(scan.uv_version or uv_version_str)
    if tag_status == "ok":
        result.add("CACHEDIR.TAG", OK, tag_detail, tag_status=tag_status)
    elif not nonempty:
        result.add(
            "CACHEDIR.TAG",
            OK,
            "{} (cache is empty)".format(tag_detail),
            tag_status=tag_status,
        )
    else:
        status = FAIL if (parsed_uv is not None and parsed_uv >= (0, 14, 0)) else WARN
        result.add(
            "CACHEDIR.TAG",
            status,
            "{}; uv >= 0.14 requires a valid CACHEDIR.TAG in non-empty cache directories "
            "when running without --force.".format(tag_detail),
            tag_status=tag_status,
        )

    if scan.stat_errors > 0:
        result.add(
            "scan errors",
            WARN,
            "{} path(s) could not be read or stat'd (permissions or path length); "
            "reported totals may be lower than actual disk usage.".format(scan.stat_errors),
            stat_errors=scan.stat_errors,
        )
    # Biggest first: which bucket is eating the disk is the only reason to read this line.
    inventory = "  ".join(
        "{} {}".format(layout.bucket_names.get(name, name), format_size(usage.disk_bytes))
        for name, usage in sorted(scan.buckets.items(), key=lambda kv: -kv[1].disk_bytes)
    )
    result.add(
        "bucket sizes",
        OK,
        inventory or "empty",
        buckets={
            layout.bucket_names.get(name, name): usage.disk_bytes
            for name, usage in scan.buckets.items()
        },
    )

    result.add(
        "packages",
        OK,
        "{} attributed, {} unattributed, {} protected ({})".format(
            len(scan.packages),
            format_size(scan.unattributed.disk_bytes),
            format_size(scan.protected.disk_bytes),
            ", ".join(sorted(PROTECTED_PREFIXES)),
        ),
        count=len(scan.packages),
        unattributed_bytes=scan.unattributed.disk_bytes,
        protected_bytes=scan.protected.disk_bytes,
    )

    delta = scan.reconciliation_delta
    if scan.uv_cache_size is None:
        status = WARN if scan.uv_consulted else OK
        detail = (
            "this uv has no `cache size --output-format machine`; totals come from our own walk"
            if scan.uv_consulted
            else "not checked (uv unavailable)"
        )
        result.add("reconciliation", status, detail, uv_cache_size_bytes=None)
    else:
        status = OK if (delta or 0.0) <= 0.02 else WARN
        result.add(
            "reconciliation",
            status,
            "uvcw {} vs `uv cache size` {} ({:.2%})".format(
                format_size(scan.total.disk_bytes), format_size(scan.uv_cache_size), delta or 0.0
            ),
            uvcw_bytes=scan.total.disk_bytes,
            uv_cache_size_bytes=scan.uv_cache_size,
            delta=delta,
        )

    result.add(
        "hardlinks",
        OK,
        "{} of {} files are hardlinked, {} of it shared within the cache. Real footprint {}, "
        "uv counts {}.".format(
            scan.total.hardlinked_files,
            scan.total.files,
            format_size(scan.total.shared_bytes),
            format_size(scan.total.physical_bytes),
            format_size(scan.total.disk_bytes),
        ),
        hardlinked_files=scan.total.hardlinked_files,
        files=scan.total.files,
        shared_bytes=scan.total.shared_bytes,
        physical_bytes=scan.total.physical_bytes,
    )

    policy = atime_policy(layout.root)
    if scan.atime_reliable:
        detail = "access times track reads, so eviction order is true LRU"
        if policy:
            detail = "{}; {}".format(detail, policy)
        result.add("access times", OK, detail, reliable=True, policy=policy)
    else:
        detail = (
            "access times never differ from modification times, so eviction falls back to "
            "write order"
        )
        if policy:
            detail = "{}; {}".format(detail, policy)
        result.add("access times", WARN, detail, reliable=False, policy=policy)

    try:
        usage = shutil.disk_usage(str(layout.root))
        result.add(
            "filesystem",
            OK,
            "{} free of {} where the cache lives".format(
                format_size(usage.free), format_size(usage.total)
            ),
            free_bytes=usage.free,
            total_bytes=usage.total,
        )
    except OSError as exc:
        result.add("filesystem", WARN, "cannot read free space: {}".format(exc))

    result.add(
        "sizing mode",
        OK,
        "st_blocks*512 with hardlink dedupe" if POSIX else "st_size, uv does not dedupe here",
        posix=POSIX,
    )
    return result


def render(diagnosis: Diagnosis, style: Optional[Style] = None) -> str:
    style = style if style is not None else Style()
    width = max(len(check.name) for check in diagnosis.checks)
    marks = {
        OK: (" ok ", ("green",)),
        WARN: ("warn", ("yellow",)),
        FAIL: ("fail", ("red",)),
    }
    lines = []
    for check in diagnosis.checks:
        text, colour = marks[check.status]
        mark = "[{}] ".format(style.paint(text, *colour))
        lines.append(mark + labelled(check.name, check.detail, width, style, indent=len(text) + 3))
    return "\n".join(lines)
