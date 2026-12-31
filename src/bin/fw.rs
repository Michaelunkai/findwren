//! `fw`: the command line of Findwren.

use anyhow::{Result, anyhow};
use clap::{Args, Parser, Subcommand};
use findwren::api::{self, Request};
use findwren::config::Config;
use findwren::index::{FileEntry, FileIndex};
use findwren::watcher::{ChangeBatch, LiveUpdates};
use findwren::{app, etp, http, pipe, shell};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "fw")]
#[command(about = "Findwren command line: instant file search for Windows")]
#[command(version)]
struct Cli {
    /// Settings file [default: %APPDATA%\Findwren\Findwren.ini]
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

    /// Search for files
    Search(SearchArgs),

    /// Print only the number of results
    Count {
        query: String,
    },

    /// Open the Findwren window, or bring up the one already running
    Show {
        /// Text to put in the search box
        search: Option<String>,
    },

    /// Copy the largest files to the clipboard, biggest first, and open the window
    Top {
        /// How many files
        #[arg(default_value = "10000")]
        count: usize,

        /// Search only inside this folder
        #[arg(long, default_value = "C:\\")]
        path: String,

        /// Leave the window alone
        #[arg(long)]
        no_window: bool,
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

/// The given file, else the stored index if it exists, else a new one.
fn open_index(from: Option<PathBuf>, roots: Vec<PathBuf>, cfg: &Config) -> Result<FileIndex> {
    let stored = (roots.is_empty() && cfg.indexed == cfg.index_scope()).then(|| cfg.index_file.clone());
    if let Some(path) = from.or(stored.filter(|p| p.is_file())) {
        eprintln!("Using the index stored in {}", path.display());
        return FileIndex::load(&path);
    }
    eprintln!("Building index...");
    app::build_index(roots, cfg)
}

/// Ask the running instance, waiting while it is still loading its index.
fn ask_running(request: &Request) -> Result<Option<Vec<FileEntry>>> {
    let mut message = request.to_json();
    message["command"] = json!("search");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let Some(mut reply) = pipe::ask(pipe::PIPE_NAME, &message)? else { return Ok(None) };
        if reply["loading"] != true {
            return Ok(Some(serde_json::from_value(reply["entries"].take())?));
        }
        if Instant::now() > deadline {
            return Err(anyhow!("Findwren is still loading its index"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start findwren.exe, which finds a running instance by itself.
fn open_window(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?.with_file_name("findwren.exe");
    std::process::Command::new(&exe).args(args).spawn().map_err(|e| anyhow!("cannot start {}: {e}", exe.display()))?;
    Ok(())
}

/// `1,234,567` right-aligned to 14, a space, the path.
fn top_line(e: &FileEntry) -> String {
    format!("{:>14} {}", api::group_digits(e.size), e.path)
}

fn run_top(count: usize, path: String, no_window: bool, cfg: &Config) -> Result<()> {
    let request = Request {
        search: "file:".into(),
        within: path.clone(),
        count,
        sort: Some(findwren::index::SortKey::Size),
        ascending: false,
        ..Default::default()
    };
    // Start it either way: it then keeps the index for the next call.
    open_window(if no_window { &["-startup"] } else { &[] })?;
    let mut entries = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    while entries.is_none() && Instant::now() < deadline {
        entries = ask_running(&request)?;
        std::thread::sleep(Duration::from_millis(if entries.is_none() { 100 } else { 0 }));
    }
    let entries = match entries {
        Some(e) => e,
        None => api::find(&open_index(None, vec![], cfg)?, &request)?.1.iter().map(|e| (**e).clone()).collect(),
    };
    if entries.is_empty() {
        return Err(anyhow!("no files found in {path}; clipboard left unchanged"));
    }
    let lines: Vec<String> = entries.iter().map(top_line).collect();
    shell::copy_text(None, &lines.join("\r\n"))?;
    println!("{} largest files on {path} copied to clipboard.", api::group_digits(entries.len() as u64));
    Ok(())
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

    let running = if a.from_index.is_none() { ask_running(&request)? } else { None };
    let entries: Vec<FileEntry> = match running {
        Some(e) => e,
        None => api::find(&open_index(a.from_index, vec![], cfg)?, &request)?.1.iter().map(|e| (**e).clone()).collect(),
    };

    let label = |e: &FileEntry| if a.name { e.name().to_string() } else { e.path.to_string() };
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
            if !target.apply_batch(&batch).is_empty() {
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
    let stored = match &cli.config {
        Some(p) => Config::load(p)?,
        None => Config::load_or_import()?,
    };
    let config_path = cli.config.unwrap_or_else(Config::default_path);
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

        Commands::Count { query } => {
            let request = Request { search: query, count: 0, ..Default::default() };
            let mut message = request.to_json();
            message["command"] = json!("search");
            let total = match pipe::ask(pipe::PIPE_NAME, &message)? {
                Some(r) if r["loading"] == true => return Err(anyhow!("Findwren is still loading its index")),
                Some(r) => r["total"].as_u64().unwrap_or(0),
                None => api::find(&open_index(None, vec![], &cfg)?, &request)?.0 as u64,
            };
            println!("{total}");
        }

        Commands::Show { search } => match &search {
            Some(s) => open_window(&["-s", s])?,
            None => open_window(&[])?,
        },

        Commands::Top { count, path, no_window } => run_top(count, path, no_window, &cfg)?,

        Commands::Serve { roots, from_index, http_port, etp_port, bind } => {
            let bind = bind.unwrap_or_else(|| cfg.server_bindings.clone());
            // Claim the ports before the index is built, to fail early.
            let http = app::listen(&bind, http_port.unwrap_or(cfg.http_server_port))?;
            let etp = app::listen(&bind, etp_port.unwrap_or(cfg.etp_server_port))?;
            let index = Arc::new(open_index(from_index, roots, &cfg)?);
            let live = app::follow_changes(&index, &cfg, |_| ()).map_err(|e| eprintln!("live updates unavailable: {e:#}")).ok();
            if let Err(e) = app::serve_pipe(&index, || true, |_| None) {
                eprintln!("named pipe unavailable: {e:#}");
            }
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
        let args = ["fw", "search"].iter().chain(line).map(OsString::from);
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
    fn top_lines_match_the_fixed_layout() {
        let mut e = FileEntry::new("C:\\pagefile.sys", true, 1);
        e.size = 1_234_567;
        assert_eq!(top_line(&e), "     1,234,567 C:\\pagefile.sys");
    }
}
