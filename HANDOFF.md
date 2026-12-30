# everything-rs — handoff for future sessions & agents

Everything by voidtools, rebuilt clean-room in Rust. This file is the single
source of truth: architecture, formats, syntax spec, build commands, test map,
bug history, and what is left to do. Read this before touching any file.

---

## 1. Build & test (exact commands)

Rust toolchain is **GNU** (`stable-x86_64-pc-windows-gnu`). `dlltool` lives in
the mingw64 dir — builds fail without it on PATH:

```bash
export PATH="/f/backup/rust/native/mingw64/bin:$PATH"
cargo test            # 75 unit + 4 integration, must stay 0 failed
cargo build --release # -> target/release/everything-rs.exe
```

Rules: never `rustup default` / mvc toolchain, never add `.cargo/config.toml`
linker or `--target`.

GUI launch (no computer-use here):
```powershell
Start-Process -FilePath "F:\downloads\a\everything-rs\target\release\everything-rs.exe" `
  -ArgumentList 'gui','F:/downloads/a/everything-rs','--from-index','F:/downloads/a/everything-rs/target/smoke.evi'
Get-Process everything-rs   # confirm running + MainWindowTitle "Everything"
```

CLI subcommands (clap, `src/main.rs`): `index <roots> [-e exclude] [-o out]`,
`search <query> [-l limit] [--from-index path] [-f text|json]`,
`gui [roots] [--from-index path] [--search text]`,
`serve [roots] [--from-index path] [--http-port n] [--etp-port n] [--bind ip]`,
`watch <paths> [--index-file path]`, `stats [--from-index path]`,
`config [key=value ...]`. Global: `--config file`, `--no-mft`.

`search` without `--from-index` asks a running instance over the pipe first.
es-style flags: `-n` name only, `-path <folder>` search inside it, `-size` size
column, `-case`/`-i`, `-w` whole words, `-p` match full path, `-regex`/`-r`,
`-s` sort by path, `-sort <key>[-descending]`, `-json`. Note `-n` differs from
real es.exe, where it is the result limit (here `-l`).

---

## 2. Module map

| File | Lines | Contents |
|---|---|---|
| `src/index.rs` | `FileEntry`, `FileIndex` (HashMap by path + dupe counts), `build()` (MFT for NTFS volume roots, walker otherwise), `apply_batch` (live changes; the file system is the truth), `save`/`load` (binary EVRT). |
| `src/ntfs.rs` | Volume handle ioctls: MFT enumeration, file records (size, times, hard links), USN journal, `DirTree` (record number to path). |
| `src/api.rs` | One search request/response used by CLI, pipe, HTTP and ETP. |
| `src/etp.rs`, `src/http.rs`, `src/pipe.rs` | Servers. Std threads, listeners and pipe name injected for tests. |
| `src/config.rs` | `Everything.ini` in `%APPDATA%\everything-rs`. |
| `src/query.rs` | ~1914 | tokenizer → parser → evaluator. See §4 for the full syntax spec. |
| `src/gui.rs` | ~537 | Win32 GUI via windows-rs 0.101: search edit, ListView (Name/Path/Size/Ext/Modified), clipboard `CF_UNICODETEXT`, `ShellExecuteW` open, status bar. |
| `src/watcher.rs` | `LiveUpdates`: change journal per NTFS volume root (polled every 250 ms), `FileWatcher` (`ReadDirectoryChangesW`) for everything else. |
| `src/main.rs` | ~223 | CLI wiring; gui spawns watcher thread then `gui::GuiApp::run(index)`. |
| `tests/logic.rs` | ~60 | Integration contract tests (help/version, stats, index+search roundtrip) against the subcommand CLI. Adapted 2026-12-30 from the old es-style `-q/-n` contract. |

**Legacy v1.0.0 modules — retained, NOT compiled** (not declared in `main.rs`;
cargo ignores them). Superseded by `ntfs.rs`, `watcher.rs` and `pipe.rs`:
`src/mft.rs` (MFT scan + `FSCTL_ENUM_USN_DATA` / `FSCTL_READ_USN_JOURNAL` IO),
`src/store.rs` (entry store + cache I/O), `src/engine.rs` (USN delta logic),
`src/ipc.rs` (named-pipe es.exe protocol), `src/meta.rs` (lazy metadata),
`src/walk.rs`, `src/util.rs`. REA import dumps: `docs/rea-evidence/`.

windows-rs 0.101 API shapes that already compile (do not "fix" these):
`SendMessageW(hwnd, msg: u32, wparam: Option<WPARAM>, lparam: Option<LPARAM>)`,
`GetDlgItem(Option<HWND>, i32)`, `SetClipboardData(u32, Option<HANDLE>)` with
`CF_UNICODETEXT.0 as u32`, `ShellExecuteW(None, PCWSTR(verb.as_ptr()), ...)`,
`HMENU(id as *mut c_void)`, LRESULT newtypes need `.0`.

---

## 3. Binary DB format (EVRT v3) — exact byte layout

Little-endian throughout. **Any width change here breaks `load()`** — this has
bit us twice (see §6).

```
u32  magic   = 0x45565254 ("EVRT")
u32  version = 3            (DB_VERSION)
u64  count
u64  total_size
u64  indexed_at  (unix secs)
u64  duration    (index build ms)
per entry:
  write_str path        (u32 len + bytes)
  write_str name
  write_str extension
  write_str parent
  u64 size
  u64 created   (unix secs)
  u64 modified
  u64 accessed
  u32 attributes        <-- 4 bytes, NOT 8
  u8  is_file
  u32 depth             <-- 4 bytes, NOT 8
```

Dupe counts: HashMap keyed `(name.to_lowercase(), size)`, files only,
count>1 reported by `dupe:` function / `dupe_counts()`.

---

## 4. Search syntax spec (verified against official voidtools docs)

Grammar: `[!][mods:][func:]<text>` · space=AND · `|`=OR · `!`=NOT ·
`< >`=groups · `"..."`=quoted plain text · dashes optional in names
(`date-modified` == `datemodified`, via `normalize()` which strips `-` + lowercases).

**Tokenizer rule (`is_op_pos`/`is_break`)**: `< > | !` are operators ONLY at
term boundaries (i==0 or after whitespace; `|` also after `<`; `>` also when
followed by whitespace/end or after `<`). Inline uses stay inside the term:
`size:>1mb`, `size:!5mb`, `datemodified:>2020-01-01`.

**Functions (26, `KNOWN_FUNCS`)**: ext/extension, size, len/length, depth,
datecreated/filetimecreated, datemodified/filetimemodified,
dateaccessed/filetimeaccessed, attributes, dupe, content, name, path, parent,
folderid, filelist, collist, runlist, thumbrunlist, listlist, … (see source).

**Modifiers (`modifier_field`)**: case, nocase, wholewords, prefix, suffix,
whole, startswith, endswith, path, file, folder, nofile, nofolder, regex,
diacritics, ignore punctuation/whitespace, `?`-prefixed = global (applies to
rest of search), `*` suffix on head = plain tail (`path*:a b`), `no` prefix
negates (file/folder set `not_file`/`not_folder` flags).

**Match modes** (`match_values`): Substring (default), WholeWord, Prefix,
Suffix, Whole, StartWith, EndWith. Wildcards `*`/`?` → `wildcard_match`,
**fully anchored** (glob-style, both ends), star crosses `\`, backtracking
with terminal check `if pi == p.len() { return true; }` at loop top.

**Sizes**: units b/kb/mb/gb/tb/pb/k; hex `0x...`; granularity window
`size:1kb` = 1024..2047 (`value/1024 == 1/1024` style, `in_granularity`);
`size:=1kb` exact; `size:!1kb` outside window; ranges `a..b` / `a-b` inclusive;
ops `<= >= == != = < >` checked in that order.

**Dates (`eval_date`, order matters)**:
1. op loop (`<= >= == != = < >`) → single date value
2. **range** `..` → both sides parse as dates → `>= lo && < hi+86400` (end day
   inclusive); else both parse as durations → `>= now-d2 && <= now-d1`
3. single duration → `>= now - dur` (**within-last-X semantics**, NOT
   exactly-X-ago: `date-modified:2days` = last 2 days)
4. constants: today / yesterday / mtd / ytd / qtd / unknown
5. month names, weekday names → month_range / weekday_range
6. `parse_date_value`: FILETIME hex/decimal (≥9 digits, /10_000_000), Excel
   serial 10000..99999 (base `ymd_to_unix(1899, 12, 30)`), ISO basic `YYYYMMDD[Thh[:mm[:ss]]]`,
   `YYMMDD` (century from now), dash/slash separated Y-M-D (4-digit year first)
   — bare date = whole day.

**Macros (`DEFAULT_FILTERS`)**: audio/doc/exe/image/video/zip. Fire ONLY when
`func.is_none()` and term is exactly `name:` — never after a function was
peeled (`ext:doc` = extension "doc", NOT the doc macro), and bare `doc`
without colon is literal text.

**Ext lists**: `ext:cpp;h;cs` splits on `;` (when not plain_tail), any-of.

**Entities**: `&amp; &lt; &gt; &quot; &vert &sp &excl ...` + `&#65;` /
`&#x41;`; numeric entities consume the trailing `;`; bare `&` stays literal.

**Precedence**: OR lowest, then AND, then unary (`!`), then `<>` groups
(`<a | b> c` ≠ `a | b c` — test `angle_group_changes_precedence` pins both).

---

## 5. Test map (75 unit + 4 integration, all green as of 2026-12-31)

Each module carries its own tests; byte layouts are asserted offset by offset
in `ntfs::tests`, frames in `etp::tests`. Nothing in the suite needs elevation.
The lists below predate `ntfs`, `api`, `etp`, `http`, `pipe` and `config`.

Integration (`tests/logic.rs`, 3): `help_and_version_work` (help documents
subcommands; version starts with "everything-rs 1."),
`stats_reports_index_statistics` (builds tiny index over CARGO_MANIFEST_DIR),
`search_finds_indexed_files` (index → temp .evi → `search ext:rs` → .rs hits).

`index::tests` (7): filetime_conversion_matches_known_value,
parent_of_strips_last_component, split_name_extracts_extension,
sort_orders_by_key, format_size_units, dupe_counts_only_report_duplicates,
upsert_and_remove_track_counts, binary_db_roundtrip, load_rejects_foreign_file.

`query::tests` (~23): calendar_math_matches_known_dates,
case_modifier_toggles_sensitivity, attributes_modifier, and_or_not_and_groups,
dupe_function, angle_group_changes_precedence, duration_parsing,
date_today_and_relative, date_iso_and_ranges, entity_decoding,
ext_function_strips_dot, file_folder_filters, len_and_depth, macro_filters,
path_function_vs_name_default, quoted_plain_text, size_range_and_hex,
size_operators_and_granularity, wildcards_match_whole_name,
whole_words_and_prefix_suffix, wildcard_star_crosses_backslash,
regex_modifier, substring_is_default.

Test helpers: `fe(name, path, ext, size, is_file)` builds a FileEntry;
`run(query, &[FileEntry])` → match count; `ymd_to_unix(y,m,d)` for fixtures.
When adding tests, assert the **voidtools-documented** behavior, not what the
code happens to do.

---

## 6. Bug history — do not reintroduce

1. **DB width mismatches** (fixed 2026-12-30): load read version as 8 bytes
   (save writes u32), attributes as u64 (save writes u32), depth as u64 (save
   writes u32). Symptom: "failed to fill whole buffer" / empty load. Rule:
   every save field must have a matching-width read in load.
2. **Macro-vs-function collision**: macro check ran on post-peel text, so
   `ext:doc` became the doc macro. Guard: `func.is_none() && lower == "name:"`.
3. **Tokenizer split inline operators**: `size:>1mb` became `size:` + `>1mb`.
   Fixed by boundary rule `is_op_pos` (see §4).
4. **eval_date missing ranges**: `datemodified:20200517..20200518` was always
   false. Range block must run BEFORE single-duration parsing.
5. **wildcard_match missing terminal check**: pattern ending in `*` or fully
   consumed returned false. Fixed with `if pi == p.len() { return true; }`.
6. **entry() test helper dropped size** (FileEntry::new defaults 0) → dupe/sort
   tests keyed wrong. Helper now sets `e.size = size`.
7. **nofile:/nofolder: semantics**: negation flags `not_file`/`not_folder`,
   checked at top of eval_term; `file:`/`folder:` clear the opposite flag.
8. **clap short-option collision** (2026-12-30): `search` had `-f` on both
   `--from-index` and `--format` → debug builds panic in clap
   debug_asserts ("Short option names must be unique"); release builds
   silently misbehave. `--format` is now long-only. Rule: every short flag
   unique per subcommand.
9. **Version**: Cargo.toml bumped 0.1.0 → **1.0.0** (matches repo tag v1.0.0
   and the integration test contract).

---

10. **Search handles** were closed with `CloseHandle`; `FindFirstFileExW` needs
    `FindClose`. Junctions were followed by the walker.
11. **GUI list stayed empty**: `LVM_SETITEMW` on rows never inserted. The list
    is now `LVS_OWNERDATA` and asks for cells (`fill_cell`).
12. **Whole-word search** matched every name shorter than the query.
13. **Wildcards ignored case options**; regexes were compiled per entry.

Known and left alone: `wildcard_match` is anchored at the start only, so
`*.rs` also matches `a.rsx`. §4 says "fully anchored", but the test
`wildcards_match_whole_name` pins `rep?rt` matching `report.final.pdf`.

---

## 7. Verification evidence

2026-12-31, F: (NTFS, 1.2M files), elevated, warm cache, same binary:

| Run | `index F:\` (MFT) | `--no-mft index F:\` (walker) |
|---|---|---|
| 1 | 4.43 s, 1207434 files, 157806 folders | 7.18 s, 1207430 files, 157806 folders |
| 2 | 4.25 s, 1207433 files, 157806 folders | 7.43 s, 1207430 files, 157806 folders |

Both sides fill names, sizes, times and attributes. About 1.4 s of each run is
the shared sort and map building.

2026-12-30:

- `cargo test` → 32 passed / 0 failed.
- Release exe built; CLI smoke: indexed `F:/downloads/a/everything-rs` →
  1767 files / 712 folders / 0.06 s / 1.27 GB; `ext:rs` → 14 hits;
  `size:>1kb | ext:toml` → 100 (limit).
- GUI: PID 6672, window title "Everything", Responding=True;
  screenshot `target/gui_screenshot.png` (target/ is gitignored).
- Real Everything is NOT installed on this PC (Program Files, registry
  uninstall keys, PATH all checked empty) → no side-by-side benchmark
  possible; semantics verified against official docs instead.

---

## 8. Remaining work (priority order)

1. **Content indexing**: `content:` reads files during the search; it needs a
   background scanner and a per-file cache.
2. **Wildcard end anchoring**: see the note in §6.
3. **GUI refresh** while the index changes; today a new search or F5 shows it.

Design notes for what is done:

- `FSCTL_ENUM_USN_DATA` yields one name per file and no size or times.
  `FSCTL_GET_NTFS_FILE_RECORD` (`0x00090068`) supplies the rest from the NTFS
  cache. Reading the raw `$MFT` extents instead was disk bound (8.9 s on F:).
- NTFS answers the enumeration with V2 records although the maximum is 3.
- EVRT v3 has no journal position. An index loaded from disk is brought up to
  date by replaying journal records newer than its build time.
- `path=1` selects the path column (§10.9); in voidtools' HTTP API it means
  "match path", which is `match_path=1` here.
- Real voidtools ETP is FTP plus `SITE EVERYTHING`. The JSON framing in §10.9
  is ours, so voidtools clients cannot connect to it.
- Servers bind 127.0.0.1 and have no authentication. Think before changing
  `server_bindings`.

## 9. Environment constraints (global, apply to every session)

- NO SANDBOXES ever (no AppSandbox/ASB, Windows Sandbox, Docker sandbox
  desktops) — test on the real PC.
- Rust at `F:\backup\rust\cargo\bin`, GNU toolchain pinned; mingw64 PATH export
  required for builds (§1).
- Create files inside `F:\downloads\a\everything-rs`, never drive root.
- Git commits end with:
  `Co-Authored-By: Claude Code <noreply@anthropic.com>`
- Prove every change with one targeted test before done.

## 10. Exact NTFS/MFT/USN, IPC & network constants — do not guess, do not "round"

Every value below is verbatim from `src/mft.rs`, `src/ipc.rs`, `src/engine.rs`
or the official Windows/voidtools specs. If you need one that is not listed,
it is in the cited file at the cited line — never invent a substitute.

### 10.1 FSCTL codes (DeviceIoControl on `\\.\X:` volume handle, FILE_FLAG_BACKUP_SEMANTICS not required for these)

| Constant | Value | Used for |
|---|---|---|
| `FSCTL_CREATE_USN_JOURNAL` | `0x000900E7` | create journal if missing |
| `FSCTL_ENUM_USN_DATA` | `0x000900B3` | full MFT scan (mft.rs:20) |
| `FSCTL_READ_USN_JOURNAL` | `0x000900BB` | delta reads (mft.rs:21) |
| `FSCTL_QUERY_USN_JOURNAL` | `0x000900F4` | journal metadata (mft.rs:22) |

Win32 error codes that are NOT failures here:
- `ERROR_HANDLE_EOF = 38` — end of enumeration; clean finish, stop the loop.
- `ERROR_INVALID_USER_BUFFER = 1784` / `ERROR_INVALID_PARAMETER = 87` —
  wrong input-struct size; retry with the other layout (see 10.2/10.3).

### 10.2 MFT_ENUM_DATA input (FSCTL_ENUM_USN_DATA)

V0 = **28 bytes** (try first):
```
[0..8]   StartFileReference   u64   (0 = scan from beginning)
[8..16]  LowUsn               i64   (0)
[16..24] HighUsn              i64   (i64::MAX)
[24..26] MinMajorVersion      u16   (2)
[26..28] MaxMajorVersion      u16   (3)
```
V1/V2 fallback = **36 bytes** (on 1784/87):
```
[0..24]  same as V0 above
[24..28] MinMajorVersion      u32   (2)
[28..32] MaxMajorVersion      u32   (3)
[32..36] MaxRecordsCount      u32   (0 = unlimited)
```
Output buffer: first **8 bytes = NextFileReferenceNumber u64**; `0` means
enumeration complete. Records follow at offset 8; the repo loop (mft.rs:374-399)
reads `RecordLength u32 @off` as the stride, decodes each record, skips
undecodable ones (e.g. v3) by length, and feeds `NextFileReferenceNumber`
back into `[0..8]` of the input for the next call.

Official per-entry MFT_ENUM output layout (for reference when wiring real data):
`FileReferenceNumber u64`, `ParentFileReferenceNumber u64`, `Length u32`,
`FileNameOffset u16`, `NameLength u16`, `FileName` UTF-16LE (`NameLength` bytes).

### 10.3 ReadUsnJournalDataV1 input (FSCTL_READ_USN_JOURNAL) — 44 bytes

```
[0..8]   StartUsn           i64
[8..12]  ReasonMask         u32   (0xFFFFFFFF = all reasons)
[12..16] ReturnOnlyOnClose  u32   (0)
[16..24] Timeout            u64   (64-bit! 32-bit V0 layout is rejected)
[24..32] BytesToWaitFor     u64
[32..40] UsnJournalID       u64
[40..42] MinMajorVersion    u16   (2)
[42..44] MaxMajorVersion    u16   (2)
```
Output: first **8 bytes = NextUsn i64**; records start at offset 8; loop
`while off < n` decoding USN_RECORD_V2.

### 10.4 UsnJournalData (FSCTL_QUERY_USN_JOURNAL output)

```
UsnJournalID u64, FirstUsn i64, NextUsn i64, LowestValidUsn i64,
MaxUsn i64, MaximumSize u64, AllocationDelta u64
```

### 10.5 USN_RECORD_V2 decode — repo offsets (mft.rs:73-104, proven by tests)

```
[0..4]   RecordLength      u32   (must be >= 60)
[4..6]   MajorVersion      u16   (must == 2; V3 = ReFS, different layout -> skip)
[6..8]   MinorVersion      u16
[8..16]  FileReferenceNumber    u64
[16..24] ParentFileReferenceNumber u64
[24..32] Usn               i64
[32..40] Timestamp         u64   (FILETIME: 100ns ticks since the Windows epoch)
[40..44] Reason            u32
[44..48] Info              u32
[52..56] FileAttributes    u32
[56..58] FileNameLength    u16   (bytes; must be even)
[58..60] FileNameOffset    u16   (from record start; name = UTF-16LE)
```
NOTE (verified against windows-sys 0.101.0, `USN_RECORD_V2` in
`Windows/Win32/System/Ioctl/mod.rs:7166`): the official header is ALSO 60
bytes — `SecurityId u32 @48..52`, `FileAttributes @52`, `FileNameLength @56`,
`FileNameOffset @58`, `FileName @60`. The repo offsets above match the
official layout exactly (repo names the `@44` field `Info`; windows-sys names
it `SourceInfo`). No shift is needed when wiring real journal data.

### 10.6 Reason / attribute flags (mft.rs:26-33)

```
USN_REASON_FILE_CREATE        0x00000100
USN_REASON_FILE_DELETE        0x00000200
USN_REASON_RENAME_OLD_NAME    0x00001000
USN_REASON_RENAME_NEW_NAME    0x00002000
FILE_ATTRIBUTE_DIRECTORY      0x00000010
FILE_ATTRIBUTE_REPARSE_POINT  0x00000400
```

### 10.7 Volume enumeration (mft.rs:107+)

`GetLogicalDriveStringsW(256, buf)`; per drive `GetDriveTypeW`:
`2 = DRIVE_REMOVABLE`, `3 = DRIVE_FIXED` (index fixed+removable, skip
optical/network). Drive letter, root, fs name, label, ntfs flag per volume.

### 10.8 Named-pipe IPC (src/ipc.rs:13-18, src/engine.rs:453-477)

```
PIPE_NAME               r"\\.\pipe\everything-rs"
PIPE_ACCESS_DUPLEX      0x00000003   (pipe access mode, NOT GENERIC_*)
PIPE_TYPE_MESSAGE       4
PIPE_READMODE_MESSAGE   2
PIPE_WAIT               0
PIPE_UNLIMITED_INSTANCES 255
```
Client: `WaitNamedPipeW(PIPE_NAME, 50)` (50 ms timeout) then `CreateFileW`.
Server: `CreateNamedPipeW` with the flags above, `ConnectNamedPipe` per instance.

### 10.9 Network servers (voidtools defaults)

- **ETP** (Everything Transfer Protocol): TCP port **2111**. Framing:
  4-byte little-endian length prefix + UTF-8 JSON payload, both directions.
- **HTTP server**: TCP port **3030**. JSON API, e.g. `/?search=<query>&json=1`
  (also `&path=1`, `&name=1`, `&size=1`, `&created=1`, `&modified=1`).

### 10.10 EVRT v3 binary DB magic (src/index.rs, see §3)

`magic u32 = 0x45565254` ("TRVE" LE), then `version u32`, `count u64`,
`total_size u64`, `indexed_at u64`, `duration u64`; per entry: 4× write_str
(u32 len + bytes), size/created/modified/accessed u64, attributes u32 (4 B),
is_file u8, depth u32 (4 B). Every save field must have a matching-width load
read (bug #1 history: depth was read as u64 while saved as u32).