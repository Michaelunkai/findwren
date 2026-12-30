mod api;
mod config;
mod etp;
mod gui;
mod http;
mod index;
mod ntfs;
mod pipe;
mod query;
mod watcher;

use crate::api::Request;
use crate::config::Config;
use crate::index::{FileEntry, FileIndex};
use crate::watcher::{ChangeBatch, LiveUpdates};
use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Write;
use std::net::{IpAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "everything-rs")]
#[command(about = "Ultra-fast file search engine (Everything alternative)")]
#[command(version)]
struct Cli {
    /// Settings file [default: %APPDATA%\everything-rs\Everything.ini]
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Walk folders even where the NTFS MFT could be read
    #[arg(long, global = true)]
    no_mft: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build file index (NTFS volume roots are read from the MFT when elevated)
    Index {
        /// Root directories to index [default: `folders` setting]
        roots: Vec<PathBuf>,

        /// Exclude paths (can be used multiple times)
        #[arg(short, long)]
        exclude: Vec<String>,

        /// Save index to file
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Search for files (Everything syntax)
    Search(SearchArgs),

    /// Start GUI window, or bring up the one already running
    Gui {
        /// Root directories to index [default: `folders` setting]
        roots: Vec<PathBuf>,

        /// Load index from file
        #[arg(short, long)]
        from_index: Option<PathBuf>,

        /// Text to put in the search box
        #[arg(short, long)]
        search: Option<String>,
    },

    /// Serve the index over HTTP, ETP and the local pipe
    Serve {
        /// Root directories to index [default: `folders` setting]
        roots: Vec<PathBuf>,

        /// Load index from file
        #[arg(short, long)]
        from_index: Option<PathBuf>,

        /// HTTP port [default: `http_server_port` setting, 3030]
        #[arg(long)]
        http_port: Option<u16>,

        /// ETP port [default: `etp_server_port` setting, 2111]
        #[arg(long)]
        etp_port: Option<u16>,

        /// Listen address [default: `server_bindings` setting, 127.0.0.1]
        #[arg(long)]
        bind: Option<String>,
    },

    /// Index directories, then keep the index current
    Watch {
        /// Directories to watch
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Index file to update
        #[arg(short, long)]
        index_file: Option<PathBuf>,
    },

    /// Show index statistics
    Stats {
        /// Load index from file
        #[arg(short, long)]
        from_index: Option<PathBuf>,

        /// Root directories to index [default: `folders` setting]
        roots: Vec<PathBuf>,
    },

    /// Show the settings, or change them: `config match_case=1`
    Config {
        /// Settings to store in the INI file
        #[arg(value_name = "KEY=VALUE")]
        set: Vec<String>,
    },
}

/// The multi-letter es.exe options may also be written with one dash.
#[derive(Args)]
struct SearchArgs {
    /// Search query
    query: String,

    /// Maximum results to return [default: `max_results` setting, 100]
    #[arg(short, long)]
    limit: Option<usize>,

    /// Load index from file instead of asking the running instance
    #[arg(short, long)]
    from_index: Option<PathBuf>,

    /// Output format (text, json); json prints every field
    #[arg(long, default_value = "text")]
    format: String,

    /// Print names only, not full paths
    #[arg(short = 'n', long)]
    name: bool,

    /// Search only inside this folder (-path)
    #[arg(long, value_name = "FOLDER")]
    path: Option<String>,

    /// Show the size column (-size)
    #[arg(long)]
    size: bool,

    /// Match case (-case)
    #[arg(short = 'i', long)]
    case: bool,

    /// Match whole words
    #[arg(short = 'w', long)]
    whole_word: bool,

    /// Match against the full path
    #[arg(short = 'p', long)]
    match_path: bool,

    /// Treat the query as a regular expression (-regex)
    #[arg(short = 'r', long)]
    regex: bool,

    /// Sort by full path
    #[arg(short = 's')]
    sort_path: bool,

    /// Sort by name, path, size, extension, date-created, date-modified,
    /// date-accessed or attributes, optionally with -descending (-sort)
    #[arg(long, value_name = "KEY")]
    sort: Option<String>,

    /// Print the selected columns as a JSON array (-json)
    #[arg(long)]
    json: bool,
}

/// es.exe spells long options with one dash; clap would read `-size` as `-s -i ...`.
fn es_style_args(args: impl Iterator<Item = OsString>) -> Vec<OsString> {
    const LONG: [&str; 6] = ["-path", "-size", "-case", "-regex", "-sort", "-json"];
    let mut searching = false;
    let mut raw = false;
    args.map(|a| {
        let s = a.to_str().unwrap_or("");
        raw |= s == "--";
        let long = searching && !raw && LONG.contains(&s);
        searching |= s == "search";
        if long { format!("-{s}").into() } else { a }
    })
    .collect()
}

/// The index from a file, else freshly built from `roots` or the settings.
fn open_index(from: Option<PathBuf>, roots: Vec<PathBuf>, cfg: &Config) -> Result<FileIndex> {
    let saved = (roots.is_empty() && cfg.index_file.is_file()).then(|| cfg.index_file.clone());
    if let Some(path) = from.or(saved) {
        return FileIndex::load(&path);
    }
    let roots = if roots.is_empty() { cfg.roots.clone() } else { roots };
    eprintln!("Building index for {roots:?}...");
    let idx = FileIndex::with_config(roots.clone(), cfg.exclude.clone());
    idx.set_use_mft(cfg.use_mft);
    idx.build(&roots, &cfg.exclude)?;
    Ok(idx)
}

fn answer_pipe(index: &FileIndex, message: &Value) -> Value {
    match message["command"].as_str() {
        Some("search") => match Request::from_json(message).and_then(|r| api::find(index, &r)) {
            Ok((total, entries)) => json!({ "total": total, "entries": entries }),
            Err(e) => json!({ "error": e.to_string() }),
        },
        Some("show") => json!({ "ok": gui::show(message["search"].as_str()) }),
        _ => json!({ "error": "unknown command" }),
    }
}

fn serve_pipe(index: &Arc<FileIndex>) {
    let index = Arc::clone(index);
    if let Err(e) = pipe::serve(pipe::PIPE_NAME, Arc::new(move |m| answer_pipe(&index, m))) {
        eprintln!("named pipe unavailable: {e:#}");
    }
}

fn listen(bind: &str, port: u16) -> Result<TcpListener> {
    let ip: IpAddr = bind.parse().with_context(|| format!("`{bind}` is not an IP address"))?;
    TcpListener::bind((ip, port)).with_context(|| format!("cannot listen on {bind}:{port}"))
}

/// Apply file system changes to the index until the result is dropped.
fn follow_changes(index: &Arc<FileIndex>, cfg: &Config) -> Option<LiveUpdates> {
    let target = Arc::clone(index);
    let apply = Arc::new(move |b: ChangeBatch| {
        target.apply_batch(&b);
    });
    match LiveUpdates::start(index, cfg.use_mft, apply) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("live updates unavailable: {e:#}");
            None
        }
    }
}

fn run_search(a: SearchArgs, cfg: &Config) -> Result<()> {
    let request = Request {
        search: a.query,
        within: a.path.unwrap_or_default(),
        count: a.limit.unwrap_or(cfg.max_results),
        case: a.case || cfg.match_case,
        whole_word: a.whole_word || cfg.match_whole_word,
        match_path: a.match_path || cfg.match_path,
        regex: a.regex || cfg.match_regex,
        ..Default::default()
    };
    let sort = if a.sort_path { Some("path") } else { a.sort.as_deref() };
    let request = match sort.map(api::parse_sort).transpose()? {
        Some((key, ascending)) => Request { sort: Some(key), ascending, ..request },
        None => request,
    };

    let entries: Vec<FileEntry> = {
        let mut message = request.to_json();
        message["command"] = json!("search");
        let running = if a.from_index.is_none() { pipe::ask(pipe::PIPE_NAME, &message)? } else { None };
        match running {
            Some(mut reply) => serde_json::from_value(reply["entries"].take())?,
            None => api::find(&open_index(a.from_index, vec![], cfg)?, &request)?.1,
        }
    };

    let label = |e: &FileEntry| if a.name { e.name.clone() } else { e.path.clone() };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if a.format == "json" {
        writeln!(out, "{}", serde_json::to_string_pretty(&entries)?)?;
    } else if a.json {
        let rows: Vec<Value> = entries
            .iter()
            .map(|e| {
                let mut row = json!({ if a.name { "name" } else { "filename" }: label(e) });
                if a.size && e.is_file {
                    row["size"] = json!(e.size);
                }
                row
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
    } else {
        if entries.is_empty() {
            eprintln!("No results found.");
        } else {
            eprintln!("Found {} results:", entries.len());
        }
        for e in &entries {
            if a.size {
                let size = if e.is_file { e.size.to_string() } else { String::new() };
                writeln!(out, "{size:>15} {}", label(e))?;
            } else {
                writeln!(out, "{}", label(e))?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

fn run_watch(paths: Vec<PathBuf>, index_file: Option<PathBuf>, cfg: &Config) -> Result<()> {
    let index = Arc::new(open_index(None, paths, cfg)?);
    let save = |path: &Path| index.save(path).map_err(|e| eprintln!("cannot save index: {e:#}"));
    if let Some(p) = &index_file {
        let _ = save(p);
    }
    // Saving changes the index file, which must not count as a change again.
    let own = match &index_file {
        Some(p) => std::path::absolute(p)?.to_string_lossy().to_lowercase(),
        None => String::new(),
    };
    let dirty = Arc::new(AtomicBool::new(false));
    let (target, flag) = (Arc::clone(&index), Arc::clone(&dirty));
    let live = LiveUpdates::start(
        &index,
        cfg.use_mft,
        Arc::new(move |mut batch: ChangeBatch| {
            batch.added.retain(|p| p.to_lowercase() != own);
            if target.apply_batch(&batch) {
                flag.store(true, Ordering::Relaxed);
                println!("Changes: {} removed, {} added", batch.removed.len(), batch.added.len());
            }
        }),
    )?;
    println!("Watching (change journal: {:?})", live.journaled);
    let mut pause = Duration::from_secs(1);
    loop {
        std::thread::sleep(pause);
        if let Some(p) = index_file.as_deref().filter(|_| dirty.swap(false, Ordering::Relaxed)) {
            let start = Instant::now();
            let _ = save(p);
            // A large index takes seconds to write: spend at most a tenth of the time on it.
            pause = (start.elapsed() * 10).max(Duration::from_secs(1));
        }
    }
}

fn run_config(set: Vec<String>, mut cfg: Config, path: &Path) -> Result<()> {
    for s in &set {
        let (k, v) = s.split_once('=').ok_or_else(|| anyhow!("expected KEY=VALUE, got `{s}`"))?;
        if !cfg.set(k.trim(), v)? {
            return Err(anyhow!("unknown setting `{k}`"));
        }
    }
    if !set.is_empty() {
        cfg.save(path)?;
    }
    println!("; {}", path.display());
    for (k, v) in cfg.pairs() {
        println!("{k}={v}");
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse_from(es_style_args(std::env::args_os()));
    let config_path = cli.config.unwrap_or_else(Config::default_path);
    let stored = Config::load(&config_path)?;
    let mut cfg = stored.clone();
    cfg.use_mft &= !cli.no_mft;

    match cli.command {
        Commands::Index { roots, exclude, output } => {
            let roots = if roots.is_empty() { cfg.roots.clone() } else { roots };
            let exclude = if exclude.is_empty() { cfg.exclude.clone() } else { exclude };
            println!("Building index for {:?}...", roots);
            let start = Instant::now();

            let index = FileIndex::with_config(roots.clone(), exclude.clone());
            index.set_use_mft(cfg.use_mft);
            index.build(&roots, &exclude)?;

            let duration = start.elapsed();
            let stats = index.stats();
            println!("Mode: {}", stats.method);
            println!("Indexed {} files, {} folders in {:.2}s",
                stats.total_files, stats.total_folders, duration.as_secs_f64());
            println!("Total size: {:.2} GB", stats.total_size as f64 / 1_073_741_824.0);

            if let Some(path) = output {
                index.save(&path)?;
                println!("Index saved to {}", path.display());
            }
        }

        Commands::Search(args) => run_search(args, &cfg)?,

        Commands::Gui { roots, from_index, search } => {
            let mut message = json!({ "command": "show" });
            if let Some(s) = &search {
                message["search"] = json!(s);
            }
            let running = pipe::ask(pipe::PIPE_NAME, &message).unwrap_or_else(|e| {
                eprintln!("{e:#}");
                None
            });
            if running.as_ref().is_some_and(|r| r["ok"] == true) {
                println!("Everything is already running; brought it to the front.");
                return Ok(());
            }
            let index = Arc::new(open_index(from_index, roots, &cfg)?);
            let _live = follow_changes(&index, &cfg);
            if running.is_none() {
                serve_pipe(&index);
            }
            if cfg.http_server_enabled {
                match listen(&cfg.server_bindings, cfg.http_server_port) {
                    Ok(l) => http::serve(l, Arc::clone(&index))?,
                    Err(e) => eprintln!("HTTP server: {e:#}"),
                }
            }
            if cfg.etp_server_enabled {
                match listen(&cfg.server_bindings, cfg.etp_server_port) {
                    Ok(l) => etp::serve(l, Arc::clone(&index)),
                    Err(e) => eprintln!("ETP server: {e:#}"),
                }
            }
            let (wide, high) = gui::GuiApp::run(index, (cfg.window_wide, cfg.window_high), search.as_deref())?;
            if (wide, high) != (stored.window_wide, stored.window_high) {
                // Re-read: the settings may have been changed meanwhile.
                let mut latest = Config::load(&config_path)?;
                (latest.window_wide, latest.window_high) = (wide, high);
                latest.save(&config_path)?;
            }
        }

        Commands::Serve { roots, from_index, http_port, etp_port, bind } => {
            let bind = bind.unwrap_or_else(|| cfg.server_bindings.clone());
            // Claim the ports before the index is built, to fail early.
            let http = listen(&bind, http_port.unwrap_or(cfg.http_server_port))?;
            let etp = listen(&bind, etp_port.unwrap_or(cfg.etp_server_port))?;
            let index = Arc::new(open_index(from_index, roots, &cfg)?);
            let live = follow_changes(&index, &cfg);
            serve_pipe(&index);
            println!("Entries: {}", index.len());
            println!("Change journal: {:?}", live.as_ref().map(|l| l.journaled.as_slice()).unwrap_or_default());
            println!("HTTP: http://{}/", http.local_addr()?);
            println!("ETP: {}", etp.local_addr()?);
            http::serve(http, Arc::clone(&index))?;
            etp::serve(etp, index);
            loop {
                std::thread::park();
            }
        }

        Commands::Watch { paths, index_file } => run_watch(paths, index_file, &cfg)?,

        Commands::Stats { from_index, roots } => {
            let index = open_index(from_index, roots, &cfg)?;
            let stats = index.stats();
            println!("=== Index Statistics ===");
            println!("Total files: {}", stats.total_files);
            println!("Total folders: {}", stats.total_folders);
            println!("Total size: {:.2} GB", stats.total_size as f64 / 1_073_741_824.0);
            println!("Indexed at: {}", stats.indexed_at);
            println!("Index duration: {}ms", stats.index_duration_ms);
        }

        Commands::Config { set } => run_config(set, stored, &config_path)?,
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn search_args(line: &[&str]) -> SearchArgs {
        let args = ["everything-rs", "search"].iter().chain(line).map(OsString::from);
        match Cli::try_parse_from(es_style_args(args)).unwrap_or_else(|e| panic!("{e}")).command {
            Commands::Search(a) => a,
            _ => unreachable!(),
        }
    }

    #[test]
    fn no_option_collisions() {
        Cli::command().debug_assert();
    }

    #[test]
    fn es_flags_parse_with_one_dash() {
        let a = search_args(&["foo", "-n", "-path", "F:\\x", "-size", "-case", "-w", "-s", "-json"]);
        assert!(a.name && a.size && a.case && a.whole_word && a.sort_path && a.json);
        assert_eq!((a.query.as_str(), a.path.as_deref()), ("foo", Some("F:\\x")));
        let a = search_args(&["-sort", "size-descending", "foo", "-l", "5"]);
        assert_eq!((a.sort.as_deref(), a.limit), (Some("size-descending"), Some(5)));
        assert_eq!(search_args(&["--", "-size"]).query, "-size");
    }

    #[test]
    fn pipe_answers_search_with_full_entries() {
        let idx = api::tests::sample();
        let r = answer_pipe(&idx, &json!({"command": "search", "search": "reporter"}));
        assert_eq!(r["total"], 1);
        let e: Vec<FileEntry> = serde_json::from_value(r["entries"].clone()).unwrap();
        assert_eq!(e[0].path, "F:\\b\\reporter.md");
        assert_eq!(answer_pipe(&idx, &json!({"command": "show"}))["ok"], false, "no window");
        assert!(answer_pipe(&idx, &json!({}))["error"].is_string());
    }
}
