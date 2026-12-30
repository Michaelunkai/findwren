mod index;
mod watcher;
mod gui;
mod query;

use crate::index::{FileIndex, stat_path};
use crate::query::{SearchContext, search};
use crate::watcher::{ChangeBatch, FileWatcher};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(Parser)]
#[command(name = "everything-rs")]
#[command(about = "Ultra-fast file search engine (Everything alternative)")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build file index from directories
    Index {
        /// Root directories to index
        #[arg(default_value = "C:\\")]
        roots: Vec<PathBuf>,

        /// Exclude paths (can be used multiple times)
        #[arg(short, long)]
        exclude: Vec<String>,

        /// Save index to file
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Search for files (Everything syntax)
    Search {
        /// Search query
        query: String,

        /// Maximum results to return
        #[arg(short, long, default_value = "100")]
        limit: usize,

        /// Load index from file instead of building
        #[arg(short, long)]
        from_index: Option<PathBuf>,

        /// Output format (text, json)
        #[arg(short, long, default_value = "text")]
        format: String,
    },

    /// Start GUI window
    Gui {
        /// Root directories to index
        #[arg(default_value = "C:\\")]
        roots: Vec<PathBuf>,

        /// Load index from file
        #[arg(short, long)]
        from_index: Option<PathBuf>,
    },

    /// Watch for file changes and auto-update index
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

        /// Root directories to index
        #[arg(default_value = "C:\\")]
        roots: Vec<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Index { roots, exclude, output } => {
            println!("Building index for {:?}...", roots);
            let start = Instant::now();

            let index = FileIndex::with_config(roots.clone(), exclude.clone());
            index.build(&roots, &exclude)?;

            let duration = start.elapsed();
            println!("Indexed {} files, {} folders in {:.2}s",
                index.stats().total_files, index.stats().total_folders, duration.as_secs_f64());
            println!("Total size: {:.2} GB", index.stats().total_size as f64 / 1_073_741_824.0);

            if let Some(path) = output {
                index.save(&path)?;
                println!("Index saved to {}", path.display());
            }
        }

        Commands::Search { query, limit, from_index, format } => {
            let index = if let Some(path) = from_index {
                FileIndex::load(&path)?
            } else {
                eprintln!("Building index (use --from-index to load existing)...");
                let idx = FileIndex::with_config(vec![PathBuf::from("C:/")], vec![]);
                idx.build(&[PathBuf::from("C:/")], &[])?;
                idx
            };

            let files = index.entries();
            let ctx = SearchContext::default();
            let indices = search(&query, &files, &ctx, limit)?;

            match format.as_str() {
                "json" => {
                    let results: Vec<_> = indices.iter().map(|&i| &files[i]).collect();
                    println!("{}", serde_json::to_string_pretty(&results)?);
                }
                _ => {
                    if indices.is_empty() {
                        println!("No results found.");
                    } else {
                        println!("Found {} results:", indices.len());
                        for i in indices {
                            println!("{}", files[i].path);
                        }
                    }
                }
            }
        }

        Commands::Gui { roots, from_index } => {
            let index = if let Some(path) = from_index {
                FileIndex::load(&path)?
            } else {
                println!("Building index for {:?}...", roots);
                let idx = FileIndex::with_config(roots.clone(), vec![]);
                idx.build(&roots, &[])?;
                idx
            };

            let index = Arc::new(index);

            // spawn watcher in background: apply removed/added straight into the index
            let idx_clone = Arc::clone(&index);
            std::thread::spawn(move || {
                let cb = Arc::new(move |batch: ChangeBatch| {
                    let added: Vec<_> = batch
                        .added
                        .iter()
                        .filter_map(|p| stat_path(p).ok())
                        .collect();
                    idx_clone.apply_changes(&batch.removed, added);
                });
                if let Ok(w) = FileWatcher::new(&roots, cb) {
                    // keep watcher alive
                    std::thread::park();
                    let _ = w;
                }
            });

            gui::GuiApp::run(index)?;
        }

        Commands::Watch { paths, index_file } => {
            println!("Watching for changes in {:?}...", paths);

            let index = Arc::new(FileIndex::new());
            let index_clone = Arc::clone(&index);

            let callback = Arc::new(move |batch: ChangeBatch| {
                let added: Vec<_> = batch
                    .added
                    .iter()
                    .filter_map(|p| stat_path(p).ok())
                    .collect();
                index_clone.apply_changes(&batch.removed, added);
                println!("Changes: {} removed, {} added", batch.removed.len(), batch.added.len());
                if let Some(ref path) = index_file {
                    let _ = index_clone.save(path);
                }
            });

            let _watcher = FileWatcher::new(&paths, callback)?;

            // keep running
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }

        Commands::Stats { from_index, roots } => {
            let index = if let Some(path) = from_index {
                FileIndex::load(&path)?
            } else {
                let idx = FileIndex::with_config(roots.clone(), vec![]);
                idx.build(&roots, &[])?;
                idx
            };

            println!("=== Index Statistics ===");
            println!("Total files: {}", index.stats().total_files);
            println!("Total folders: {}", index.stats().total_folders);
            println!("Total size: {:.2} GB", index.stats().total_size as f64 / 1_073_741_824.0);
            println!("Indexed at: {}", index.stats().indexed_at);
            println!("Index duration: {}ms", index.stats().index_duration_ms);
        }
    }

    Ok(())
}