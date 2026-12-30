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