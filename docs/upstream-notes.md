# Upstream notes

uv-cache-warden reproduces several pieces of uv's internal behaviour exactly: how it names cache
buckets, how it links unpacked wheels, and how `uv cache size` counts bytes. None of that is
public API, so this file records where each fact came from, verbatim, with a link. When uv
changes and the numbers stop agreeing, start here.

Checked 2026-09-02 against `uv 0.12.9 (9f9286029 2026-09-01 x86_64-pc-windows-msvc)`.

Prune-first upgrade rechecked 2026-10-17 against real uv 0.13.1 on Windows and Linux.
Re-verified 2026-12-10 against `uv 0.13.13` (released 2026-12-04) and `release/0.14.0` (PR #23560).
The older excerpts below retain their original version context.

## 2026-12-10 verification (`uv 0.13.13`, `release/0.14.0`, `setup-uv v10.4.2`)

- **Bucket versions (`crates/uv-cache/src/lib.rs`, `CacheBucket::to_str`)**: bumped since `0.13.1` to
  `wheels-v8` (from `v7`), `sdists-v11` (from `v10`), `simple-v28` (from `v26`),
  `interpreter-v6` (from `v4`), `flat-index-v7` (from `v6`), and `git-v2` (from `v1`).
  Unchanged buckets: `archive-v0` (`ARCHIVE_VERSION = 0`), `files-v0`, `builds-v0`,
  `environments-v2`, `python-v1`, `binaries-v0`, and `osv-v1`. Prefix matching in
  `discovery.py` handles version bumps without breaking discovery, while `report.scan()`
  matches the active versioned directory name so obsolete generations remain unattributed.
- **`release/0.14.0` `CACHEDIR.TAG` requirement (`astral-sh/uv#23609`, merged 2026-12-08)**:
  `uv cache prune` and `uv cache clean` now call `into_cleanup(force)`, which requires a valid
  regular `CACHEDIR.TAG` (`Signature: 8a477f597d28d172789f06886806bc55`) in nonempty cache
  directories unless `--force` is passed. Because `uvcw` never passes `--force`, nonempty
  caches lacking a valid `CACHEDIR.TAG` fail both prune and clean on `uv >= 0.14.0`.
  `uvcw doctor` checks `CACHEDIR.TAG` directly and `gc` surfaces a targeted hint on tag errors.
- **`files-v0` / `content-addressed-cache` (`#19693`, `#21327`)**: `content-addressed-cache`,
  `cache-size`, and `cache-physical-space` remain opt-in preview features in
  `crates/uv-preview/src/lib.rs`. `uv cache clean <pkg>` removes `archive-v0` entries but defers
  `files-v0` object deletion to `Cache::prune_archive_files` inside `uv cache prune`.
  On Windows, `diskus` counts both `archive-v0` and `files-v0` without hardlink deduplication,
  so `disk_bytes` sits above `physical_bytes`, and `gc --no-prune` cannot sweep orphaned
  `files-v0` objects.
- **CLI and sizing (`crates/uv-cli/src/lib.rs`, `cache_size.rs`, `removal.rs`)**: `uv cache
  prune|clean|size|dir` still expose no size or age budget flags. `cache_size.rs` still calls
  `diskus 0.9.0`, `removal.rs` now models fine-grained estimates as
  `PhysicalBytes::{Unavailable, Measured, LowerBound}`, and `create_link` / `resolve_link`
  archive links are unchanged.
- **`astral-sh/setup-uv@v10.4.2` (2026-12-03)**: `src/save-cache.ts` `pruneCache()` still invokes
  `uv cache prune --ci` (adding `--force` on `uv >= 0.8.24`) when `prune-cache` is enabled
  (still `false` by default).
- **Upstream issue and PR status (2026-12-10)**:
  - [`#5731`](https://github.com/astral-sh/uv/issues/5731) ("uv cache size limit"): open, 34 comments, 63 thumbs-up (last updated 2026-10-12).
  - [`#20116`](https://github.com/astral-sh/uv/pull/20116) ("Add automatic pruning of unreferenced cache archives"): open and unmerged (updated 2026-10-22), preview-gated, and does not evict referenced old wheels.
  - [`#23290`](https://github.com/astral-sh/uv/pull/23290) (opened 2026-11-19): open draft PR proposing mark-and-sweep cache pruning via recorded environments.

## Prune-first sequencing in 1.1.0

[uv 0.12.24](https://github.com/astral-sh/uv/releases/tag/0.12.24), released 2026-10-08,
added removal of orphaned temporary build environments. The
[0.13.1 implementation](https://raw.githubusercontent.com/astral-sh/uv/0.13.1/crates/uv-cache/src/lib.rs)
includes these comments:

> Second, remove all cached environments.
> Third, remove all temporary build environments.
> Fifth, remove any unused archives (by searching for archives that are not symlinked).

It also removes obsolete top-level buckets. That is why GC now prunes before projecting
package cleans, re-measures even on a nonzero returned exit, and reloads the bucket layout
before rescanning. A final prune is useful after successful cleans, but is unnecessary after
a prune-only result. No format-writing or direct file removal was added to warden.

[Cache safety](https://docs.astral.sh/uv/concepts/cache/) still forbids direct modification.
Cached environments are recreated as needed. `--keep` cannot constrain native prune removals.
The [setup-uv v10.3.0 save step](https://raw.githubusercontent.com/astral-sh/setup-uv/v10.3.0/src/save-cache.ts)
instead uses `cache prune --ci` and may add `--force`; warden uses neither flag.

The required demand references were re-fetched: [#5731](https://api.github.com/repos/astral-sh/uv/issues/5731)
was open with 34 comments and 56 thumbs-up, not 56 verified affected users. The
[weekly-upgrade](https://api.github.com/repos/astral-sh/uv/issues/comments/2564832422) and
[NVIDIA](https://api.github.com/repos/astral-sh/uv/issues/comments/4995906061) comments support cache
pressure, not measured warden performance. [#20116](https://api.github.com/repos/astral-sh/uv/pulls/20116)
was open and unmerged, and explicitly does not evict referenced old wheel versions.

## 1. `uv` has no size or age flag, https://docs.astral.sh/uv/reference/cli/

`uv cache clean`, `uv cache prune`, `uv cache size` and `uv cache dir` each accept only the
global option set (`--cache-dir`, `--color`, `--config-file`, `--directory`, `--offline`,
`--project`, `--quiet`, `--verbose`, `--no-cache`, `--no-config`, `--no-progress`,
`--managed-python`, `--no-managed-python`, `--no-python-downloads`, `--allow-insecure-host`,
`--system-certs`, `--help`). **No size limit and no age argument on any of them.** The gap is real.

Cache directory default, quoted:

> Defaults to `$XDG_CACHE_HOME/uv` or `$HOME/.cache/uv` on macOS and Linux, and
> `%LOCALAPPDATA%\uv\cache` on Windows.

## 2. Argument definitions, crates/uv-cli/src/lib.rs

```rust
pub struct CleanArgs {
    /// The packages to remove from the cache.
    pub package: Vec<PackageName>,
    /// Force removal of the cache, ignoring in-use checks.
    /// By default, `uv cache clean` will block until no process is reading the cache.
    pub force: bool,
}

pub struct PruneArgs { pub ci: bool, pub force: bool }

pub enum CacheSizeOutputFormat {
    Auto,     // Display a human-readable size in terminals and raw bytes otherwise.
    Human,    // Display the cache size in a human-readable format.
    Machine,  // Display the cache size in raw bytes.
}

pub struct SizeArgs {
    pub output_format: CacheSizeOutputFormat,  // --output-format
    pub human: bool,                           // --human / -H
}
```

Confirmed live: `uv cache clean --help` shows `[PACKAGE]...` and `--force`.
`uv cache size --output-format machine` prints a bare integer on stdout.

## 3. Bucket names, crates/uv-cache/src/lib.rs `CacheBucket::to_str`

```rust
Self::SourceDistributions => "sdists-v9",
Self::FlatIndex           => "flat-index-v4",
Self::Git                 => "git-v0",
Self::Interpreter         => "interpreter-v4",
Self::Simple              => "simple-v24",
Self::Wheels              => "wheels-v6",
Self::Archive             => "archive-v0",
Self::Files               => "files-v0",
Self::Builds              => "builds-v0",
Self::Environments        => "environments-v2",
Self::Python              => "python-v0",
Self::Binaries            => "binaries-v0",
Self::Osv                 => "osv-v0",
```

`pub const ARCHIVE_VERSION: u8 = 0;` (line 36).

Package indexing, quoted from `CacheBucket::remove`:

> For `pypi` wheels, we expect a directory per package (indexed by name).
> For alternate indices, we expect a directory for every index (under an `index` subdirectory),
> followed by a directory per package (indexed by name).
> For direct URLs, we expect a directory for every URL, followed by a directory per package.

`WheelCacheKind` serialises to `pypi`, `index`, `url`, `path`, `editable`, `git`
(crates/uv-cache/src/wheel.rs).

Prune, line 809: `// Fourth, remove any unused archives (by searching for archives that are not symlinked).`

## 4. The archive link is NOT a symlink on Windows

This is the detail most external tools get wrong, and the source settles it
(crates/uv-cache/src/lib.rs, `create_link` / `resolve_link`):

```rust
/// On Windows, we write structured data ([`Link`]) to a file containing the archive ID and
/// version. On Unix, we create a symlink to the target directory.
```

```rust
impl Display for Link {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "archive-v{}/{}", self.version, self.id)
    }
}
```

Confirmed on disk here, `wheels-v6/pypi/rich/13.7.1-py3-none-any` is a 27-byte **regular file**
(`os.readlink` raises `WinError 4390: not a reparse point`) whose entire content is:

```
archive-v0/NoF3pkNqtljOzBKI
```

`attribute.py` therefore resolves both shapes.

## 5. Sizing rule, crates/uv-cache/src/removal.rs

```rust
/// Estimate the storage reclaimed by removing a non-directory entry.
#[cfg(unix)]
fn file_size(metadata: &Metadata) -> u64 {
    if metadata.nlink() == 1 { metadata.blocks().saturating_mul(512) } else { 0 }
}

#[cfg(not(unix))]
fn file_size(metadata: &Metadata) -> u64 { metadata.len() }
```

`add_file` additionally calls `uv_fs::physical_space(path, metadata)` for the fine-grained
count, enabled by the `cache-physical-space` preview feature.

## 6. What `uv cache size` actually measures

Our totals reconcile with `uv cache size` byte for byte, which is only possible once you know
how that number is produced. `crates/uv/src/commands/cache_size.rs` delegates to `diskus 0.9.0`:

```rust
let disk_usage = DiskUsage::new(vec![cache.root().to_path_buf()]);
let total_bytes = disk_usage.count_ignoring_errors();
```

diskus defaults (`CountType::DiskUsage`, `Directories::Auto`) mean:

| | file bytes | directories | hardlink dedupe |
|---|---|---|---|
| Unix | `st_blocks * 512` | counted (`st_blocks * 512`) | yes, by `(dev, ino)`, only when `nlink > 1` |
| Windows | `metadata.len()` | counted, at their NTFS index allocation | **none** ([diskus#32](https://github.com/sharkdp/diskus/issues/32)) |

Measured, not assumed: excluding Windows directories from the total left us 139,264 bytes short
of `uv cache size` on a 7 MiB cache, because NTFS reports a directory's index allocation through
`st_size` once the index stops being resident. Including them made the two totals identical at
7,344,134 bytes.

`sizing.py` reproduces this exactly as `disk_bytes`, which is the metric `uvcw gc` budgets
against. It separately reports `physical_bytes` (inode dedupe on *both* platforms) and
`reclaim_bytes` (uv's own `file_size` above).

## 7. Safety contract, https://docs.astral.sh/uv/concepts/cache/

> It's never safe to modify the cache directly (e.g., by removing a file or directory).
> `uv cache prune` removes all unused cache entries and all centralized project environments.
> `uv cache clean ruff` removes all cache entries for the `ruff` package.
> Enable the `cache-physical-space` preview feature for a more accurate estimate that accounts
> for hardlinks and copy-on-write clones.

uv-cache-warden never unlinks anything. Every deletion is a `uv cache clean <pkg>` or a single
`uv cache prune`, and `--force` is never passed.

## 8. Demand, astral-sh/uv#5731

`gh api repos/astral-sh/uv/issues/5731`:

```json
{"state":"open","created_at":"2024-08-02T16:53:19Z","comments":31,"reactions":53,
 "labels":["enhancement","help wanted","cache","needs-design"],"title":"uv cache size limit"}
```

@charlesnicholson:

> We have a script in our project root that runs the git-sandboxed uv for us, so I'm just going
> to throw in a bit that looks at the cache size and prunes it if it's over 800MB or whatever.

> Being able to say "The cache has a maximum size of 4GB" and an LRU scheme that evicted cold
> entries would work very well for us.

@jroesch:

> we are using `uv` across many projects at NVIDIA. For one of projects with Python + native
> bits, we often use `uv sync` and one my colleagues has encountered the cache now routinely
> exceeding 1TB+.

## 9. Prune alone cannot reclaim orphaned tool deps, astral-sh/uv#16551

`gh api repos/astral-sh/uv/issues/16551`: `state: closed`, `state_reason: not_planned`,
opened 2025-11-02. Body:

> `uv tool install openai-whisper` [...] brings in several GBs of CUDA even on non-nvidia
> hardware. Once done with it, I uninstalled the tool. However there seems to be no way to get
> rid of the nvidia stuff from the cache with `uv cache prune`. The detection logic says that
> there is nothing "unused".
