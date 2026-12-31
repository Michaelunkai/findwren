//! What the window and the command line share: opening the index, live
//! updates, servers and pipe answers.

use crate::api::{self, Request};
use crate::config::Config;
use crate::index::{Delta, FileIndex};
use crate::watcher::{ChangeBatch, LiveUpdates};
use crate::{etp, helper, http, pipe};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::net::{IpAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

/// Build a new index of `roots`, or of the configured folders.
pub fn build_index(roots: Vec<PathBuf>, cfg: &Config) -> Result<FileIndex> {
    let roots = if roots.is_empty() { cfg.roots.clone() } else { roots };
    let index = FileIndex::with_config(roots.clone(), cfg.exclude.clone());
    index.set_use_mft(cfg.use_mft);
    let mut wanted = cfg.clone();
    wanted.roots = roots.clone();
    borrow(&wanted);
    index.build(&roots, &cfg.exclude)?;
    Ok(index)
}

fn borrow(cfg: &Config) {
    if let Err(e) = helper::borrow_volumes(cfg) {
        eprintln!("reading folders instead of the NTFS index: {e:#}");
    }
}

/// Fill an empty index: from the stored file when it fits the settings, else
/// from the volumes. True when it came from the file.
pub fn fill_index(index: &FileIndex, cfg: &Config) -> Result<bool> {
    index.set_use_mft(cfg.use_mft);
    if cfg.indexed == cfg.index_scope() {
        if let Ok(stored) = FileIndex::load(&cfg.index_file) {
            index.adopt(stored, cfg.roots.clone(), cfg.exclude.clone());
            return Ok(true);
        }
    }
    borrow(cfg);
    index.build(&cfg.roots, &cfg.exclude)?;
    Ok(false)
}

/// Store the index and note what it covers.
pub fn store_index(index: &FileIndex, cfg: &mut Config) -> Result<()> {
    if let Some(dir) = cfg.index_file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write beside it first, so a crash cannot damage the stored index.
    let tmp = cfg.index_file.with_extension("tmp");
    index.save(&tmp)?;
    std::fs::rename(&tmp, &cfg.index_file)?;
    cfg.indexed = cfg.index_scope();
    Ok(())
}

/// Apply file system changes until the result is dropped; `changed` runs after
/// each batch that altered the index.
pub fn follow_changes(index: &Arc<FileIndex>, cfg: &Config, changed: impl Fn(Delta) + Send + Sync + 'static) -> Result<LiveUpdates> {
    borrow(cfg);
    let target = Arc::clone(index);
    // Our own files change whenever they are saved.
    let own: Vec<String> = [cfg.index_file.clone(), cfg.index_file.with_extension("tmp")]
        .iter()
        .map(|p| p.to_string_lossy().to_lowercase())
        .collect();
    let apply = move |mut b: ChangeBatch| {
        b.added.retain(|p| !own.contains(&p.to_lowercase()));
        let delta = target.apply_batch(&b);
        if !delta.is_empty() {
            changed(delta);
        }
    };
    LiveUpdates::start(index, cfg.use_mft, Arc::new(apply))
}

pub fn listen(bind: &str, port: u16) -> Result<TcpListener> {
    let ip: IpAddr = bind.parse().with_context(|| format!("`{bind}` is not an IP address"))?;
    TcpListener::bind((ip, port)).with_context(|| format!("cannot listen on {bind}:{port}"))
}

/// Start the servers enabled in the settings; returns what went wrong.
pub fn start_servers(index: &Arc<FileIndex>, cfg: &Config) -> Vec<String> {
    let mut problems = Vec::new();
    if cfg.http_server_enabled {
        let r = listen(&cfg.server_bindings, cfg.http_server_port).and_then(|l| Ok(http::serve(l, Arc::clone(index))?));
        problems.extend(r.err().map(|e| format!("HTTP server: {e:#}")));
    }
    if cfg.etp_server_enabled {
        let r = listen(&cfg.server_bindings, cfg.etp_server_port).map(|l| etp::serve(l, Arc::clone(index)));
        problems.extend(r.err().map(|e| format!("ETP server: {e:#}")));
    }
    problems
}

/// Answer pipe messages. `ready` is false while the index is loading; `window`
/// handles the commands meant for a window and returns None without one.
pub fn serve_pipe(
    index: &Arc<FileIndex>,
    ready: impl Fn() -> bool + Send + Sync + 'static,
    window: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
) -> Result<()> {
    let index = Arc::clone(index);
    pipe::serve(
        pipe::PIPE_NAME,
        Arc::new(move |m| match m["command"].as_str() {
            Some("search") if !ready() => json!({ "loading": true }),
            Some("search") => answer_search(&index, m),
            _ => window(m).unwrap_or_else(|| json!({ "ok": false })),
        }),
    )
}

pub fn answer_search(index: &FileIndex, message: &Value) -> Value {
    match Request::from_json(message).and_then(|r| api::find(index, &r)) {
        Ok((total, entries)) => json!({ "total": total, "entries": entries }),
        Err(e) => json!({ "error": e.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::FileEntry;

    #[test]
    fn search_answers_hold_full_entries() {
        let r = answer_search(&api::tests::sample(), &json!({"command": "search", "search": "reporter"}));
        assert_eq!(r["total"], 1);
        let e: Vec<FileEntry> = serde_json::from_value(r["entries"].clone()).unwrap();
        assert_eq!(&*e[0].path, "F:\\b\\reporter.md");
    }

    #[test]
    fn stored_index_is_reused_only_for_the_same_scope() {
        let dir = std::env::temp_dir().join(format!("findwren-app-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data\\one.txt"), b"1").unwrap();
        let mut cfg = Config::default();
        cfg.roots = vec![dir.join("data")];
        cfg.index_file = dir.join("db\\i.db");
        let index = FileIndex::new();
        assert!(!fill_index(&index, &cfg).unwrap(), "nothing stored yet");
        store_index(&index, &mut cfg).unwrap();

        let again = FileIndex::new();
        assert!(fill_index(&again, &cfg).unwrap());
        assert_eq!((again.len(), again.roots()), (1, cfg.roots.clone()));
        cfg.exclude = vec!["x".into()];
        assert!(!fill_index(&FileIndex::new(), &cfg).unwrap(), "other settings need a new index");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
