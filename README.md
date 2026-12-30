# 🔎 everything-rs

**Every file on every drive, before you finish typing.** An open-source, single-binary reimagining of voidtools **Everything** — reverse-engineered from the original (`everything.exe` 1.4.1.1032 + `es.exe`, import tables in [`docs/rea-evidence/`](docs/rea-evidence/)) and rebuilt in Rust.

![everything-rs screenshot](docs/screenshot.png)

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Language: Rust](https://img.shields.io/language-Rust-DEA584.svg)](https://www.rust-lang.org)
[![Platform: Windows](https://img.shields.io/badge/platform-Windows%2010%2F11-0078D6.svg)](https://github.com/Michaelunkai/everything-rs)

> **📘 Continuation guide:** [`HANDOFF.md`](HANDOFF.md) is the single source of truth for future sessions and agents — exact build commands, binary DB byte layout, full search-syntax spec, test map, bug history, and remaining work. Read it before touching any file. [`REVERSE-REPORT.md`](REVERSE-REPORT.md) holds the verification evidence.

## What is implemented (active build)

| Module | Role |
|---|---|
| `src/ntfs.rs` | Direct MFT enumeration, file records and USN journal (needs elevation; falls back to the walker) |
| `src/api.rs`, `src/etp.rs`, `src/http.rs`, `src/pipe.rs` | Shared search request, ETP-style JSON server (2111), HTTP server (3030), named-pipe IPC |
| `src/config.rs` | `Everything.ini` settings |
| `src/index.rs` | MFT or walker index + **EVRT v3** binary DB (save/load roundtrip, dupe counts, sort keys) |
| `src/query.rs` | Full Everything search syntax: tokenizer, parser, 26 functions, modifiers, macros, wildcards, regex, size/date ranges, granularity windows |
| `src/watcher.rs` | Live updates from the NTFS change journal, else `ReadDirectoryChangesW` |
| `src/gui.rs` | Native Win32 GUI (windows-rs): search edit, results ListView, clipboard, shell-open |
| `src/main.rs` | CLI: `index` / `search` / `gui` / `serve` / `watch` / `stats` / `config` (clap subcommands) |

Legacy v1.0.0 modules are **retained but not compiled** (not declared in `main.rs`) for reference: `src/mft.rs` (MFT scan + USN journal IO), `src/store.rs`, `src/engine.rs`, `src/ipc.rs` (named-pipe es.exe protocol), `src/meta.rs`, `src/walk.rs`, `src/util.rs`.

## Search language (verified against official voidtools docs)

```text
invoice 2024            all terms must match (case-insensitive by default)
<apple | banana> cherry groups; space=AND, | =OR, ! =NOT, "quoted" = plain text
*.pdf  rep?rt           wildcards * ? (anchored, star crosses \)
ext:cpp;h;cs            semicolon extension lists
path:windows\system32   path substring / wildcards
size:>10mb  size:1kb..2kb  size units b/kb/mb/gb/tb/pb, hex 0x..., granularity (size:1kb = 1024..2047)
dm:today|yesterday|mtd|ytd|qtd|2days|20200517..20200518   dates: within-last-X durations, ISO, ranges
file:  folder:  nofile:  nofolder:   kind filters
case:  wholewords:  prefix:  suffix:  regex:   match modifiers
audio: doc: exe: image: video: zip:  built-in type macros
```

## Usage

```text
everything-rs index <roots> [-e exclude] [-o index.evi]   build + save index
everything-rs search <query> [--from-index f.evi] [-l N] [--format json]
everything-rs gui [roots] [--from-index f.evi]            Win32 window
everything-rs serve [roots] [--bind ip]                  HTTP :3030, ETP :2111, named pipe
everything-rs config [key=value ...]                     show or change Everything.ini
everything-rs watch <paths> [--index-file f.evi]          live updates
everything-rs stats [roots]                               index statistics
```

## Build & test

```bash
# Rust GNU toolchain — dlltool must be on PATH:
export PATH="/f/backup/rust/native/mingw64/bin:$PATH"
cargo test            # 74 unit + 4 integration tests
cargo build --release # -> target/release/everything-rs.exe
```

## Reverse-engineering evidence

`docs/rea-evidence/` keeps the import dumps of the original binaries
(`everything-1.4.1.1032-imports.json`, `es-1.1.0.26-imports.json`) and the
changelog used to derive the architecture: MFT via `FSCTL_ENUM_USN_DATA`
(28-byte `MFT_ENUM_DATA_V0`, end-of-enumeration = `ERROR_HANDLE_EOF` 38),
USN reads via `READ_USN_JOURNAL_DATA_V1` (64-bit `Timeout`/`BytesToWaitFor`/
`UsnJournalID`), es.exe IPC via named pipes. Details in HANDOFF §8.

## License

[MIT](LICENSE). Windows is a trademark of Microsoft; Everything is a product of voidtools. This project is affiliated with neither — it stands on the same filesystem APIs your own machine provides.