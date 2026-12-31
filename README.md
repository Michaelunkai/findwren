# Findwren

Instant file search for Windows. Findwren reads the NTFS file table directly, so a drive with 900,000 files is indexed in about 4 seconds, and results appear while you type.

![Findwren window](docs/screenshot.png)

It works like [Everything](https://www.voidtools.com) by voidtools: same window, shortcuts and search syntax. It is a separate program written in Rust and is not made by or affiliated with voidtools.

## Use

Run `findwren.exe`. The first start takes over the settings of an installed Everything (volumes, sort order, columns, window), or indexes `C:\`. Windows only lets administrators read the file table, so Findwren asks for those rights once per start and uses them for a moment in a helper process. The window itself runs without them. If you refuse, it walks the folders instead.

Closing the window leaves Findwren in the notification area. Starting it again brings the window back. File > Exit (`Ctrl+Q`) ends it.

| Search | Finds |
|---|---|
| `abc 123` | both words |
| `abc \| 123`, `!abc`, `"a b"`, `<a \| b> c` | either, without, exact text, grouping |
| `*.pdf`, `ext:pdf;docx` | by extension |
| `C:\Windows\ notepad` | inside a folder |
| `size:>1gb`, `size:10mb..20mb`, `size:huge` | by size |
| `dm:today`, `dm:lastweek`, `dm:>2026-12-01` | by date modified (`dc:` created, `da:` accessed) |
| `file:`, `folder:`, `audio:`, `doc:`, `exe:`, `pic:`, `video:`, `zip:` | by type |
| `dupe:`, `empty:`, `parent:C:\Windows`, `len:>100`, `regex:^a.*z$` | duplicates, empty folders and more |

`Ctrl+Enter` opens the containing folder, `F2` renames, `Del` recycles, `Ctrl+Shift+C` copies the full name, `Ctrl+1` to `Ctrl+8` sort, `F1` lists the syntax.

## Command line

```text
fw search <query> [-n] [-size] [-path DIR] [-sort size-descending] [-json] [-l N]
fw count <query>                 number of results
fw top [N] [--path DIR]          copy the N largest files to the clipboard, open the window
fw show [text]                   open the window with a search
fw index <roots> -o file.db      build an index file
fw serve [roots]                 HTTP (3030) and ETP-style JSON (2111) servers on 127.0.0.1
fw watch <folders>               follow changes
fw stats | fw config [key=value ...]
```

`fw` asks the running Findwren, so answers are immediate. `findwren.exe` also accepts `-s <text>`, `-path <dir>`, `-startup`, `-newwindow` and `-exit`.

## Build

Rust (`x86_64-pc-windows-gnu`) and a mingw64 `bin` folder on `PATH` for `dlltool` and `windres`:

```bash
cargo test
cargo build --release    # target/release/findwren.exe and fw.exe
```

[HANDOFF.md](HANDOFF.md) describes the internals. MIT license.
