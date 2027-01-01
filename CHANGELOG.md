# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[semantic versioning](https://semver.org/spec/v2.0.0.html).

## [2.1.0] - 2027-01-01

### Added

- Static musl Linux release binaries (`uvcw-linux-x86_64`, `uvcw-linux-aarch64`), Intel macOS
  (`uvcw-macos-x86_64`), Apple Silicon macOS (`uvcw-macos-aarch64`), and static-CRT Windows
  (`uvcw.exe`), verified for no `PT_INTERP` segment on Linux musl builds.
- Composite Action runner dispatch on both `RUNNER_OS` and `RUNNER_ARCH` (`X64` and `ARM64`),
  with Action default updated to `2.1.0`.
- `intermediate` prune stage in `gc` when a clean round succeeds without reducing cache size
  (common with `files-v0` content-addressed caches), continuing eviction rounds once pruning
  frees bytes and skipping a redundant `final` prune when no further cleans occur.
- Signal/Ctrl+C handling (`SIGINT`/`SIGTERM` via `libc::sigaction` on Unix,
  `CTRL_C`/`CTRL_BREAK`/`CTRL_CLOSE` via `SetConsoleCtrlHandler` on Windows) with a `ChildGuard`
  that kills and reaps the active `uv` child and returns `130` (`143` for `SIGTERM`).
- macOS `atime_policy()` detection via `libc::statfs` (`MNT_NOATIME`, `MNT_STRICTATIME`).

### Fixed

- Explicit `--keep` flags now override `UVCW_KEEP` instead of appending to it.
- `--json-file` now validates effective write permission on existing targets via
  `OpenOptions::new().write(true).open(target)` instead of checking only `readonly()`.
- Subprocess stream `pump()` now reads raw lines with `read_until(b'\n')` and
  `String::from_utf8_lossy` (retrying on `EINTR`) so non-UTF-8 bytes never truncate output.
- Reader threads are always joined on timeout, wait-error, and interrupt paths.
- `normalize_keep_pattern()` now normalizes `.`/`_` delimiters inside `[...]` character classes
  without turning them into accidental character ranges.
- Windows `NtfsDisableLastAccessUpdate` now decodes MS-FSA bitfield flags as hex plus human
  meaning (bit 0 disables updates, bit 1 selects system-managed vs user-managed, bit 31 marks
  extended flags initialized).
- `parse_size()` trims trailing zeros and caps fractional digits at 18 so long decimal inputs
  no longer overflow `10u128.pow()`.
- `attribute::build()` calls `note_version()` only after verifying a valid, resolved archive
  link so stale or dangling links do not inflate `package_versions`.
- Refreshed stale `README.md` (`MAX_ROUNDS` = 10, 5 release assets, `intermediate` prune stage,
  interrupt exit codes) and `.github/readme-spec.json`.

## [2.0.0] - 2026-12-27

### Changed

- Ported `uvcw` from Python to a pure Rust crate (`edition = "2021"`, MSRV `1.87`, MIT) shipping
  single static binaries (`uvcw.exe`, `uvcw-linux-x86_64`, `uvcw-macos-aarch64`) with
  `SHA256SUMS.txt` on GitHub Releases. The legacy PyPI package stays frozen at `1.2.0`.
- Preserved byte-for-byte cache accounting parity (`disk_bytes`, `physical_bytes`, `reclaim_bytes`,
  `CACHEDIR.TAG` checks, prune-first LRU eviction, `--keep` glob matching, and JSON schema v1).
- Updated the composite GitHub Action to download and SHA256-verify release binaries (with
  `version: local` building via `cargo build --release --locked` and `1.x` pins falling back to
  frozen PyPI releases).
- Replaced Python CI/PyPI publish workflows with cross-platform Rust CI (`ubuntu-latest`,
  `macos-latest`, `windows-latest`) and `.github/workflows/release.yml`.

## [1.2.0] - 2026-12-10

### Added

- `uv 0.14` readiness: `check_cachedir_tag()` validation in `discovery.py`, a `CACHEDIR.TAG`
  preflight check in `uvcw doctor` (warns on uv <0.14, fails on uv >=0.14 when missing or
  invalid in a non-empty cache), and a targeted `uvcw doctor` hint in `gc` when uv rejects a
  missing or invalid cache tag.
- `--keep` glob/wildcard matching (`nvidia-*`, `torch*`) on normalized package names, plus
  comma/semicolon splitting on the CLI (`--keep a,b`) matching `UVCW_KEEP` and the Action.
- `uvcw report --buckets` per-bucket table (`packages`, `pruneable`, `protected`, `cas`,
  `obsolete`, `other`), `pruneable_bytes` reporting on `report` and `gc --dry-run`, and
  `stat_errors` surfacing for unreadable or `MAX_PATH`-truncated entries.
- `"schema_version": 1` on `report`, `gc`, and `doctor` JSON payloads.
- Composite Action `mode: doctor`, adaptive `fmt_bytes()` job summaries with `bound_by` and
  shortfall explanations, Python 3.14 classifier and CI matrix coverage, and a 3-OS Action
  matrix (`ubuntu-latest`, `macos-latest`, `windows-latest`).

### Changed

- `gc` prints its initial cache/budget header before streaming mutating `uv cache prune` and
  `uv cache clean` output, and clears progress lines before invoking `uv`.
- Eliminated redundant `uv cache size` subprocess calls across `cli.py`, `gc.py`, and
  `report.py`, streamed `report` progress during `attribute.build()`, and stopped retaining
  full `Attribution.links` lists during `report.scan()`.
- Raised `MAX_ROUNDS` from 3 to 10 (stopping immediately on zero progress or zero evictions)
  so cross-package hardlinks in `content-addressed-cache` do not stall early.
- The Action defaults to `1.2.0`, passes `--no-cache` (and `--reinstall` for `local`) to
  `uv tool install`, probes runnable `python3`/`python` to avoid the Windows Store stub, and
  uses Bash 3.2-safe empty-array expansion (`${args[@]+"${args[@]}"}`) for macOS runners.
- Updated `README.md` (`setup-uv@v10.4.2`, `uv 0.13.13`, `if: always()`, PyTorch/CUDA, cron,
  and Docker recipes) and `docs/upstream-notes.md`.

### Fixed

- Older bucket generations (e.g. `wheels-v6` alongside `wheels-v7`) and unknown buckets are
  no longer merged into active buckets or attributed to live packages.
- Sidecar pruning in `attribute.py` only skips `src` at version depth so a package literally
  named `src` is attributed normally.
- On Windows, `sizing.py` reuses `entry.stat()` for reparse points while keeping `os.stat()`
  on non-reparse directories and files so NTFS index allocations match `uv cache size`,
  counts `OSError` drops in `stat_errors`, and checks `%LOCALAPPDATA%\uv\cache` before
  `~/.cache/uv`.
- `atime` frozen detection now samples only regular files using nanosecond timestamps, and
  `doctor` unescapes octal sequences (`\040`, etc.) in `/proc/self/mounts`.
- CLI syntax errors now exit with code `1` so exit `2` is exclusively `--fail-over`, `--min-free`
  flags empty caches on full disks as over budget, `gc.to_json()` reads final-scan
  unattributed/protected totals, `--json-file` parent/writability is checked before mutation,
  and `Uv.discover` / `resolve_cache_dir` handle Windows forward-slash paths and multiline output.

## [1.1.0] - 2026-10-17

### Changed

- Over-budget real GC now runs native `uv cache prune` before selecting any package. It
  re-measures and refreshes bucket layout and attribution even after a returned prune failure.
  If pruning meets the budget, no package clean is issued. A final prune runs only
  after at least one successful package clean. `--no-prune` disables both stages.
- Dry runs retain measured after-size and existing package projections, but explicitly warn
  that pruning in a real run may make those projected evictions unnecessary.
- The Action defaults to 1.1.0 and includes prune stages and conditional projections in its
  summary, without changing its existing outputs. Documentation and terminal captures use a
  real uv 0.13.1 scratch-cache run with successful offline reinstall.

### Added

- Additive JSON fields `prune_steps` (stage, status, diagnostic and measured after-size) and
  `eviction_projection_conditional`. `pruned` remains true when any stage succeeds;
  `prune_detail` aggregates stage-labelled failures.
- Regression checks for prune-only preservation, partial failure, refreshed stale buckets,
  dry-run file invariance, fatal subprocess errors and Action summaries. CI pins uv 0.13.1;
  integration subprocess failures fail rather than silently skip.
- Action `no-prune` input for parity with the CLI, defaulting to false.

### Fixed

- Timeouts and missing executables now propagate through discovery, scanning and GC
  measurement to the CLI instead of falling back and potentially continuing mutation.
  Ordinary measurement failures still fall back to the existing filesystem walk.
- Previously attempted names no longer consume later rounds' projected savings. Failed
  cleans are not retried, and surviving eligible packages can be considered within the
  existing three-round limit.
- Failed Action invocations no longer emit stale outputs or summaries from a previous run.
- Post-mutation inventory refresh accepts a cache whose last recognized bucket uv removed;
  initial discovery still refuses directories without recognized cache buckets.
- Action result parsing and output-write failures now fail the step instead of being masked.
- Cancellation stops and reaps the uv subprocess. All commands, including `doctor`, honor
  validated finite positive timeouts; diagnostic subprocess failures stay structured.
- Package aliases share normalized attribution and keep/min-age protection. Unknown archive
  referrers prevent sole-ownership claims, and stale POSIX archive links are ignored.
- Byte budgets above float's exact integer range retain their precision. Overflowing size
  and duration literals return validation errors rather than tracebacks or infinite ages.

## [1.0.3] - 2026-09-02

### Changed

- Documentation only, no code change. The README's examples and screenshots were captured on a
  Windows scratch directory, so every path in them read like a test rig. They are now taken on
  Linux at the documented default cache location, which is where most of the reports in
  astral-sh/uv#5731 come from, and they show the `st_blocks*512` sizing and `relatime`
  access-time branches rather than the NTFS ones.

## [1.0.2] - 2026-09-02

### Changed

- Documentation only, no code change. Dropped a "Distribution" section from the README that was
  build-planning notes rather than anything a user of the tool needs, and replaced `PHASE0.md`
  with [`docs/upstream-notes.md`](docs/upstream-notes.md), which keeps the verbatim uv sources
  the byte accounting depends on and drops the surrounding project chatter.

## [1.0.1] - 2026-09-02

### Fixed

- `uvx uv-cache-warden` now works. uvx runs the executable named after the package, and 1.0.0
  only shipped `uvcw`, so the one-line install in the README failed with "an executable named
  `uv-cache-warden` is not provided". Both names now resolve to the same entry point.
- The publish workflow only runs for release tags (`v1.2.3`), so pushing the floating `v1` tag
  the Action is used through no longer produces a failed run.

## [1.0.0] - 2026-09-02

First release.

### Added

- `uvcw report`: per-package breakdown of the uv cache with sizes and last-access times,
  `--top N` and `--json`. Totals reconcile with `uv cache size --output-format machine`.
- `uvcw gc --max-size SIZE`: least-recently-used eviction down to a byte budget, with
  `--min-age`, `--keep`, `--dry-run`, `--json` and `--fail-over`. Every deletion goes through
  `uv cache clean <package>` followed by a single `uv cache prune`; nothing is unlinked
  directly and `--force` is never passed to uv.
- `uvcw doctor`: cache location and how it was found, uv version, bucket inventory with
  sizes, reconciliation against `uv cache size`, hardlink statistics and whether access times
  are tracked on this filesystem.
- `--json-file PATH` on every command, so a run can print a human summary and emit machine
  data in one pass.
- `uvcw gc --min-free SIZE`: budget against free space on the cache's filesystem rather than
  against the cache. Combined with `--max-size`, the tighter constraint wins and the header
  names which one is binding.
- `uvcw report --sort {size,age,name}` and `--all`. On a terminal the table stops at 20 rows so
  the header stays on screen; piped and JSON output are never truncated.
- A `SHARE` column giving each package's percentage of the cache, and right-aligned sizes.
- Colour on terminals, honouring `NO_COLOR`, `FORCE_COLOR` and `--no-color`, never applied to
  JSON or to a redirected stream. Windows consoles get VT processing enabled explicitly.
- A `scanning cache... N entries` counter on stderr for scans that run longer than 1.5 seconds.
- Composite GitHub Action with `gc`, `dry-run` and `report` modes, a `min-free` input, outputs for
  `size-before`, `size-after`, `reclaimed`, `evicted`, `over-budget` and `json-path`, and a
  job summary table.
- `UVCW_CACHE_DIR`, `UVCW_UV`, `UVCW_TIMEOUT`, `UVCW_MAX_SIZE`, `UVCW_MIN_AGE` and
  `UVCW_KEEP` as defaults for the matching flags.

### Notes on accuracy

- Byte accounting reproduces `diskus 0.9.0`, which is what `uv cache size` uses:
  `st_blocks * 512` with `(dev, ino)` dedupe on Unix, `st_size` with no dedupe on Windows,
  directories counted on both. A physical total with inode dedupe on both platforms and uv's
  own reclaim estimate are reported alongside it.
- Archive links are resolved in both shapes uv writes them: a symlink on Unix, and on Windows
  a regular file containing `archive-v<n>/<id>`.
- Directory traversal stops at symlinks and at Windows junctions. `S_ISLNK` is false for a
  junction, so a walk that only checks for symlinks would follow one straight out of the cache.
- A package's last-used time ignores the `simple-*` bucket. `uv lock` rewrites that metadata for
  every package it resolves, which would otherwise make an entire lockfile look freshly used.
- The cache root's own directory entry is counted. `uv cache size` counts the path it is given,
  and on NTFS a directory reports zero until it outgrows its resident index, so omitting it was
  invisible on a small cache and 8 KiB short on a larger one.
- Recency comes from regular files only; directories and symlinks contribute their mtime. On a
  `relatime` mount (the Linux default) listing a directory or reading a symlink bumps its atime,
  and the scan does both to every entry, so the tool was marking every package as used by its
  own visit. Found by running the suite on ext4 under WSL before the first CI run finished.
- A dry run that cannot reach the budget says so, and says which rule held the bytes back. It
  previously printed the projection and stopped, which read as success even while `--fail-over`
  was exiting 2.

[2.1.0]: https://github.com/Booyaka101/uv-cache-warden/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/Booyaka101/uv-cache-warden/compare/v1.2.0...v2.0.0
[1.2.0]: https://github.com/Booyaka101/uv-cache-warden/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/Booyaka101/uv-cache-warden/compare/v1.0.3...v1.1.0
[1.0.3]: https://github.com/Booyaka101/uv-cache-warden/releases/tag/v1.0.3
[1.0.2]: https://github.com/Booyaka101/uv-cache-warden/releases/tag/v1.0.2
[1.0.1]: https://github.com/Booyaka101/uv-cache-warden/releases/tag/v1.0.1
[1.0.0]: https://github.com/Booyaka101/uv-cache-warden/releases/tag/v1.0.0
