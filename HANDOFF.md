# Findwren: notes for maintainers

## Build and test

Rust toolchain `stable-x86_64-pc-windows-gnu`. `dlltool` and `windres` must be on `PATH`:

```bash
export PATH="/f/backup/rust/native/mingw64/bin:$PATH"
cargo test
cargo build --release
```

Do not switch toolchains or add `.cargo/config.toml`. To keep this folder small, build with `CARGO_TARGET_DIR` set elsewhere and copy the two programs to `bin\` (ignored by git). Commits end with `Co-Authored-By: Claude Code <noreply@anthropic.com>`.

## Modules

| File | Contents |
|---|---|
| `src/main.rs` | `findwren.exe`: options, single instance |
| `src/helper.rs` | elevated helper (`findwren.exe -lend <letters> <pid>`): opens the volumes and duplicates the handles into the process that asked |
| `src/bin/fw.rs` | `fw.exe`: the command line |
| `src/app.rs` | shared by both: open and store the index, live updates, servers, pipe answers |
| `src/index.rs` | `FileEntry`, `FileIndex`, MFT and walker builds, database, sorting, `Delta` |
| `src/ntfs.rs` | volume ioctls: MFT enumeration, file records, USN journal, `DirTree` |
| `src/watcher.rs` | live changes: journal per NTFS volume, `ReadDirectoryChangesW` elsewhere |
| `src/query.rs`, `src/dates.rs` | search syntax; date spans in local time |
| `src/api.rs` | request and result, `find`, incremental `update` |
| `src/etp.rs`, `src/http.rs`, `src/pipe.rs` | servers and named pipe |
| `src/config.rs` | `Findwren.ini`, import of `Everything.ini` |
| `src/shell.rs` | open, context menu, clipboard, drag, delete, icons |
| `src/gui/` | `mod` (process, tray), `window`, `keys` (menus, shortcuts), `text`, `options` |

## Files on disk

- Settings: `%APPDATA%\Findwren\Findwren.ini`
- Index: `%LOCALAPPDATA%\Findwren\Findwren.db`

Database version 4, little endian: magic `FWRN`, version `u32`, count, the time (Unix seconds) up to which the index is current and the build duration (ms) as `u64`. Then per entry, sorted by path, as LEB128 numbers: length of the prefix shared with the path before, length of the rest, the rest (UTF-8), `size << 1 | is_file`, modified, created and accessed as zigzag differences to modified, attributes, depth.

The database holds no journal position. After loading, journal records newer than the stored time are replayed. When the oldest journal record is not older than that time, Windows has dropped changes and the drive is indexed again. Folders and drives without a journal are compared with the disk after loading.

## Constants

| Name | Value |
|---|---|
| `FSCTL_ENUM_USN_DATA` | `0x000900B3`; 28-byte input, 36 bytes after error 87 or 1784; error 38 ends |
| `FSCTL_READ_USN_JOURNAL` | `0x000900BB`; 44-byte input |
| `FSCTL_QUERY_USN_JOURNAL` | `0x000900F4` |
| `FSCTL_CREATE_USN_JOURNAL` | `0x000900E7` |
| `FSCTL_GET_NTFS_VOLUME_DATA` | `0x00090064` |
| `FSCTL_GET_NTFS_FILE_RECORD` | `0x00090068` |
| Pipe | `\\.\pipe\findwren`, message mode, client waits 50 ms |
| HTTP, ETP | ports 3030 and 2111 |

Byte offsets are asserted in `ntfs::tests`. NTFS answers the enumeration with V2 records although version 3 is allowed. Enumeration gives one name per file and neither size nor times; the file records supply those from the NTFS cache. Reading the raw `$MFT` instead was limited by the disk and slower.

## Search rules checked against Everything 1.4.1.1032

Result counts of 66 queries were compared on the same drive. Rules that are easy to get wrong:

- `|` binds tighter than the space: `a b | c` means `a` and one of `b`, `c`.
- A size with a unit means the kilobyte that ends there: `size:2kb` is 1025 to 2048 bytes, `size:1mb` is 1047553 to 1048576.
- `size:` never matches folders. Names: tiny to 10 KB, small to 100 KB, medium to 1 MB, large to 16 MB, huge to 128 MB, gigantic above.
- Wildcards must match the whole name. A term with `\` is matched against the full path.
- `ww:` counts `_` as a letter. `.gitignore` has the extension `gitignore`. `ext:` alone finds files without one.
- `dupe:` compares names only; files and folders are separate.
- Weekday names mean that day of the current week. Weeks start as the Windows region says.
- Junctions and the volume itself are results; what is behind a junction is not.
- `exclude_folders` hides the folder itself and its contents. An entry with `\` is a full path, any other a folder name anywhere; `*` and `?` work in both. `C:\a` does not hide `C:\a-b`.

Deliberate differences: `fw -n` prints names only (es.exe: result limit), `path=1` in HTTP selects the path column (match the path with `match_path=1`), `dm:2days` means the last two days, and the servers speak the JSON framing of this project, so voidtools ETP clients cannot connect.

## Pitfalls

- The window must not run elevated: Explorer refuses files dragged out of an elevated process. Hence the helper. Volume handles are pooled (`LENT`), as calls on one handle run one after the other.
- Program code is loaded on first use. On a drive that stalls (USB, virtual disks) the window froze for seconds in the first search, so `preload` reads the program at the start.
- Without elevation some folders cannot be looked into. `ChangeBatch::seen` keeps the file reference, so their changes are read from the MFT record.
- Journal records can be outdated. `apply_batch` checks deletions on disk too; otherwise replay after a start empties folders that were deleted and created again.
- Restoring a selection costs one call per row. Beyond `MAX_RESELECT` rows live updates wait, or select-all is used.
- Never send Everything a query on a column it does not index (`dc:`, `da:`, `attrib:`): it reads every file and hangs.
- `WM_TIMER` refreshes apply `Delta`s to the last result. Functions that depend on other entries (`needs_whole_index`) search again.
- `FileEntry`s are shared as `Arc`; the window keeps its rows while the index changes.
- Not there: thumbnails, preview pane, file lists, an ETP client, a content index (`content:` reads files while searching).
