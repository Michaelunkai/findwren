//! Integration contract tests for the current subcommand CLI
//! (index / search / gui / watch / stats). Adapted 2026-12-30 from the
//! v1.0.0 es-style flag contract (-q/-n/--stats) to the clap subcommands.

use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_everything-rs")
}

#[test]
fn help_and_version_work() {
    let out = Command::new(exe()).arg("--help").output().expect("spawn");
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    // Subcommand CLI: help must document the commands.
    assert!(s.contains("search") && s.contains("index") && s.contains("stats"), "help must document subcommands: {s}");

    let out = Command::new(exe())
        .arg("--version")
        .output()
        .expect("spawn");
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.starts_with("everything-rs 1."), "version output: {s}");
}

#[test]
fn stats_reports_index_statistics() {
    // Build a tiny index over the project dir and print stats.
    let manifest = env!("CARGO_MANIFEST_DIR");
    let out = Command::new(exe())
        .args(["stats", manifest])
        .output()
        .expect("spawn");
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("Index Statistics"), "stats header missing: {s}");
    assert!(s.contains("Total files:"), "stats body missing: {s}");
}

#[test]
fn search_finds_indexed_files() {
    // Build an index of the project dir into a temp file, then search it.
    let manifest = env!("CARGO_MANIFEST_DIR");
    let idx = std::env::temp_dir().join("everything-rs-logic-test.evi");
    let build = Command::new(exe())
        .args(["index", manifest, "-o"])
        .arg(&idx)
        .output()
        .expect("spawn index");
    assert!(build.status.success(), "index build failed");

    let out = Command::new(exe())
        .args(["search", "ext:rs", "--from-index"])
        .arg(&idx)
        .output()
        .expect("spawn search");
    assert!(out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("query.rs") || s.contains("main.rs"), "expected .rs results: {s}");

    let _ = std::fs::remove_file(&idx);
}
#[test]
fn es_flags_select_columns_and_order() {
    let dir = std::env::temp_dir().join(format!("evrs-flags-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    for (name, size) in [("zebra One.txt", 5), ("Zebra.txt", 9), ("sub\\zebras.txt", 7)] {
        std::fs::write(dir.join(name), vec![b'x'; size]).unwrap();
    }
    let idx = dir.join("i.evi");
    let ini = dir.join("Everything.ini");
    let run = |args: &[&str]| {
        let out = Command::new(exe()).arg("--config").arg(&ini).args(args).output().expect("spawn");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
    };
    run(&["index", dir.to_str().unwrap(), "-o", idx.to_str().unwrap()]);
    let search = |args: &[&str]| run(&[&["search", "--from-index", idx.to_str().unwrap()], args].concat());

    assert_eq!(search(&["zebra", "-n", "-sort", "size"]), "zebra One.txt\nzebras.txt\nZebra.txt\n");
    assert_eq!(search(&["zebra", "-n", "-w", "-sort", "size-descending"]), "Zebra.txt\nzebra One.txt\n");
    assert_eq!(search(&["Zebra", "-n", "-case"]), "Zebra.txt\n");
    assert_eq!(search(&["zebra", "-n", "-size", "-path", dir.join("sub").to_str().unwrap()]), format!("{:>15} zebras.txt\n", 7));
    let sorted = search(&["zebra", "-s"]);
    let paths: Vec<_> = sorted.lines().collect();
    assert!(paths[0].ends_with("sub\\zebras.txt") && paths[2].ends_with("Zebra.txt"), "{sorted}");
    let json: serde_json::Value = serde_json::from_str(&search(&["Zebra.txt", "-json", "-size", "-n"])).unwrap();
    assert_eq!(json, serde_json::json!([{ "name": "Zebra.txt", "size": 9 }]));

    // Settings persist and change later searches.
    run(&["config", "match_case=1", "max_results=1"]);
    assert!(std::fs::read_to_string(&ini).unwrap().contains("match_case=1\r\n"));
    assert_eq!(search(&["zebra", "-n"]).lines().count(), 1);
    assert_eq!(search(&["ZEBRA", "-n"]), "");
    std::fs::remove_dir_all(&dir).unwrap();
}
