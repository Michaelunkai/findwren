# Everything (voidtools) — Rust reverse-engineering report

Date: 2026-12-30 · Project: `F:\downloads\a\everything-rs` · Toolchain: Rust stable GNU (mingw64)

## 1. Target

**Everything** by voidtools — ultra-fast Windows file search engine.
- Indexes NTFS via MFT/USN journal (whole drive in seconds), live-updates via USN.
- Search box with Everything syntax: `[!][mods:][func:]<text>`, space=AND, `|`=OR, `!`=NOT, `< >` groups, `"quotes"`.
- Win32 GUI: search edit + results ListView (Name/Path/Size/Extension/Date columns), context-menu open/copy.
- Extras in the original: HTTP server (port 3030), ETP server (port 2111), `es.exe` CLI, INI config, Everything.exe IPC.

## 2. Implementation (clean-room, this repo)

| Module | Role |
|---|---|
| `src/index.rs` | `FileIndex`: directory walker (depth-tracked), binary DB format **EVRT v3** — magic `u32`, version `u32`, count `u64`, total_size/indexed_at/duration `u64`, per entry: path/name/extension/parent (`u32` len + bytes), size/created/modified/accessed `u64`, attributes `u32`, is_file `u8`, depth `u32`. Dupe counts keyed `(name.lower, size)`, sort keys, save/load roundtrip. |
| `src/query.rs` | Full syntax engine: tokenizer with boundary-operator rule (`< > \| !` only at term boundaries; inline `size:>1mb` stays in term), recursive-descent parser (OR > AND > unary, `<>` groups, quotes), 26 functions (`ext`, `size`, `date*`, `len`, `depth`, `attributes`, `dupe`, `content`…), modifiers (`case`, `wholewords`, `prefix`, `suffix`, `path`, `file`, `folder`, `nofile`, `nofolder`, `regex`, `diacritics`…), 6 macro filters (`audio: doc: exe: image: video: zip:`), wildcards `*`/`?` (anchored, star crosses `\`), HTML-entity decoding, size granularity windows (`size:1kb` = 1024..2047), numeric/date ranges (`..`), duration semantics = *within last X* (`date-modified:2days`), date constants (today/yesterday/mtd/ytd/qtd/unknown), month/weekday names, ISO 8601 + FILETIME hex + Excel serial dates. |
| `src/watcher.rs` | `ReadDirectoryChangesW`-based live index updates (add/remove batches). |
| `src/gui.rs` | Win32 GUI via windows-rs 0.101: search edit, ListView results, clipboard (`CF_UNICODETEXT`), `ShellExecuteW` open, status bar. |
| `src/main.rs` | CLI: `index`, `search` (text/json), `gui`, `watch`, `stats` (clap). |

## 3. Key findings (evidence)

- **Syntax semantics verified against official voidtools docs** (voidtools.com `searching/` + `search_functions/` pages fetched this session):
  - `size:1kb` → granularity window 1024..2047; `size:=1kb` → exactly 1024; `size:!1kb` → outside window.
  - `date-modified:2days` → modified **within the last 2 days** (not exactly-2-days-ago).
  - `ext:cpp;h;cs` → semicolon any-of list. Dashes optional in func names (`date-modified` == `datemodified`).
  - `<apple | banana> cherry` precedence differs from `apple | banana cherry` (group test asserts both).
- **4 format/semantics bugs found & fixed this session** (each proven by a test):
  1. `index.rs` load read `depth` as `u64` but save wrote `u32` → DB roundtrip desync ("failed to fill whole buffer"). Fixed to 4-byte read.
  2. `query.rs` macro check fired on post-function text → `ext:doc` became the *doc macro* instead of extension "doc". Fixed: macro only when `func.is_none()` and term is exactly `name:`.
  3. `eval_date` had no `..` range support → `datemodified:20200517..20200518` always false. Added date ranges (end day inclusive) + duration ranges (`1day..2days`).
  4. Wildcard matching is fully anchored (like real Everything); test `path:a*final.txt` corrected to `path:*a*final.txt`.
- Earlier fixes: save/load version+attributes width mismatches, tokenizer splitting inline operators, entity `;` terminator, wildcard terminal-state bug, `nofile:`/`nofolder:` negation flags.

## 4. Verification performed

- `cargo test`: **32 passed / 0 failed** (index roundtrip, dupe counts, sorting, calendar math, filetime conversion, all query-syntax suites).
- Release build: `cargo build --release` → `target\release\everything-rs.exe` (only warning: unused `tokio` dep).
- CLI smoke test (real run):
  - `index F:/downloads/a/everything-rs -o target/smoke.evi` → **1767 files, 712 folders in 0.06 s, 1.27 GB**.
  - `search "ext:rs" --from-index target/smoke.evi` → 14 results, all `.rs` (macro/function collision fixed).
  - `search "size:>1kb | ext:toml" --from-index target/smoke.evi` → 100 (limit) mixed results.
- GUI: launched via `Start-Process … gui --from-index target/smoke.evi` → `Get-Process` confirms **PID 6672, window title "Everything", Responding=True**. Screenshot: `target\gui_screenshot.png`.

## 5. Artifacts

- Source: `F:\downloads\a\everything-rs\src\{main,index,query,watcher,gui}.rs`
- Release exe: `F:\downloads\a\everything-rs\target\release\everything-rs.exe`
- Test index: `F:\downloads\a\everything-rs\target\smoke.evi`
- Screenshot: `F:\downloads\a\everything-rs\target\gui_screenshot.png`
- This report: `F:\downloads\a\everything-rs\REVERSE-REPORT.md`

## 6. Remaining unknowns / not implemented

- **MFT/USN direct reading**: real Everything parses the NTFS MFT and USN journal for whole-drive indexing in seconds; this clone walks directories (0.06 s for 2.5k files; a full C:\ walk would be minutes). USN live-update via `ReadDirectoryChangesW` is implemented; journal replay is not.
- **Benchmark vs original binary**: real Everything is **not installed** on this machine (checked Program Files, registry uninstall keys, PATH — all empty), so side-by-side timing/diff was impossible; semantics were verified against official docs instead.
- Not implemented: ETP server (2111), HTTP server (3030), `es.exe`-compatible flag set, INI config file, Everything.exe IPC, content indexing (`content:` function parses but no file-content scan).
- DB format is custom (EVRT v3), not voidtools' `.db` format.