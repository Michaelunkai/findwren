use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Debounced watcher: batches events, fires callback with removed/added paths.
pub struct FileWatcher {
    _watcher: RecommendedWatcher,
}

#[derive(Debug, Clone, Default)]
pub struct ChangeBatch {
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

impl FileWatcher {
    pub fn new<P: AsRef<Path>>(
        paths: &[P],
        callback: Arc<dyn Fn(ChangeBatch) + Send + Sync>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
        let tx2 = tx.clone();

        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let _ = tx2.send(res);
            },
            notify::Config::default().with_poll_interval(Duration::from_millis(500)),
        )?;

        for path in paths {
            watcher.watch(path.as_ref(), RecursiveMode::Recursive)?;
        }

        // drain thread with debounce
        std::thread::spawn(move || {
            let mut batch = ChangeBatch::default();
            let mut last = std::time::Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(Ok(event)) => {
                        for p in event.paths {
                            let s = p.to_string_lossy().to_string();
                            match event.kind {
                                EventKind::Remove(_) => {
                                    if !batch.removed.contains(&s) {
                                        batch.removed.push(s);
                                    }
                                }
                                EventKind::Create(_) | EventKind::Modify(_) => {
                                    if !batch.added.contains(&s) {
                                        batch.added.push(s);
                                    }
                                }
                                _ => {}
                            }
                        }
                        last = std::time::Instant::now();
                    }
                    Ok(Err(_)) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if last.elapsed() >= Duration::from_millis(500) && (!batch.removed.is_empty() || !batch.added.is_empty()) {
                            callback(std::mem::take(&mut batch));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        Ok(Self { _watcher: watcher })
    }
}