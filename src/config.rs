//! `Everything.ini`: settings and startup options.

use anyhow::{Context, Result, anyhow};
use std::path::{Path, PathBuf};

const SECTION: &str = "[Everything]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Folders or volumes to index (`|` separated in the file).
    pub roots: Vec<PathBuf>,
    pub exclude: Vec<String>,
    /// Index file to load at startup; empty builds a fresh index.
    pub index_file: PathBuf,
    pub use_mft: bool,
    pub http_server_enabled: bool,
    pub http_server_port: u16,
    pub etp_server_enabled: bool,
    pub etp_server_port: u16,
    /// Address both servers listen on.
    pub server_bindings: String,
    pub match_case: bool,
    pub match_whole_word: bool,
    pub match_path: bool,
    pub match_regex: bool,
    pub max_results: usize,
    pub window_wide: i32,
    pub window_high: i32,
    /// Keys we do not know, kept when saving.
    unknown: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: vec![PathBuf::from("C:\\")],
            exclude: Vec::new(),
            index_file: PathBuf::new(),
            use_mft: true,
            http_server_enabled: false,
            http_server_port: crate::http::DEFAULT_PORT,
            etp_server_enabled: false,
            etp_server_port: crate::etp::DEFAULT_PORT,
            server_bindings: "127.0.0.1".into(),
            match_case: false,
            match_whole_word: false,
            match_path: false,
            match_regex: false,
            max_results: 100,
            window_wide: 900,
            window_high: 500,
            unknown: Vec::new(),
        }
    }
}

fn number<T: std::str::FromStr>(key: &str, v: &str) -> Result<T> {
    v.parse().map_err(|_| anyhow!("`{key}` has an invalid number: `{v}`"))
}

fn flag(key: &str, v: &str) -> Result<bool> {
    match v {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(anyhow!("`{key}` must be 0 or 1, got `{v}`")),
    }
}

fn list(v: &str) -> impl Iterator<Item = &str> {
    v.split('|').map(str::trim).filter(|s| !s.is_empty())
}

impl Config {
    /// Known keys and their current values, in file order.
    pub fn pairs(&self) -> Vec<(&str, String)> {
        let b = |v: bool| (v as u8).to_string();
        let roots: Vec<_> = self.roots.iter().map(|r| r.to_string_lossy()).collect();
        let mut out = vec![
            ("folders", roots.join("|")),
            ("exclude_folders", self.exclude.join("|")),
            ("index_file", self.index_file.to_string_lossy().into_owned()),
            ("use_mft", b(self.use_mft)),
            ("http_server_enabled", b(self.http_server_enabled)),
            ("http_server_port", self.http_server_port.to_string()),
            ("etp_server_enabled", b(self.etp_server_enabled)),
            ("etp_server_port", self.etp_server_port.to_string()),
            ("server_bindings", self.server_bindings.clone()),
            ("match_case", b(self.match_case)),
            ("match_whole_word", b(self.match_whole_word)),
            ("match_path", b(self.match_path)),
            ("match_regex", b(self.match_regex)),
            ("max_results", self.max_results.to_string()),
            ("window_wide", self.window_wide.to_string()),
            ("window_high", self.window_high.to_string()),
        ];
        out.extend(self.unknown.iter().map(|(k, v)| (k.as_str(), v.clone())));
        out
    }

    /// Set a known key. `Ok(false)` when the key is unknown.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let v = value.trim();
        match key {
            "folders" => self.roots = list(v).map(PathBuf::from).collect(),
            "exclude_folders" => self.exclude = list(v).map(String::from).collect(),
            "index_file" => self.index_file = PathBuf::from(v),
            "use_mft" => self.use_mft = flag(key, v)?,
            "http_server_enabled" => self.http_server_enabled = flag(key, v)?,
            "http_server_port" => self.http_server_port = number(key, v)?,
            "etp_server_enabled" => self.etp_server_enabled = flag(key, v)?,
            "etp_server_port" => self.etp_server_port = number(key, v)?,
            "server_bindings" => self.server_bindings = v.to_string(),
            "match_case" => self.match_case = flag(key, v)?,
            "match_whole_word" => self.match_whole_word = flag(key, v)?,
            "match_path" => self.match_path = flag(key, v)?,
            "match_regex" => self.match_regex = flag(key, v)?,
            "max_results" => self.max_results = number(key, v)?,
            "window_wide" => self.window_wide = number(key, v)?,
            "window_high" => self.window_high = number(key, v)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Parse INI text. Bad values keep their default and are reported.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut problems = Vec::new();
        for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
            if line.is_empty() || line.starts_with([';', '#', '[']) {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                problems.push(format!("ignored line `{line}`"));
                continue;
            };
            match c.set(k.trim(), v) {
                Ok(true) => {}
                Ok(false) => c.unknown.push((k.trim().into(), v.trim().into())),
                Err(e) => problems.push(e.to_string()),
            }
        }
        (c, problems)
    }

    pub fn to_ini(&self) -> String {
        let mut s = format!("{SECTION}\r\n");
        for (k, v) in self.pairs() {
            s.push_str(&format!("{k}={v}\r\n"));
        }
        s
    }

    /// `%APPDATA%\everything-rs\Everything.ini`
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
        base.join("everything-rs").join("Everything.ini")
    }

    /// Defaults when the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(b) => {
                let (c, problems) = Self::parse(&String::from_utf8_lossy(&b));
                for p in problems {
                    eprintln!("{}: {p}", path.display());
                }
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Rename into place so a crash cannot leave half a file.
        let tmp = path.with_extension("ini.tmp");
        std::fs::write(&tmp, self.to_ini())?;
        std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!((c.http_server_port, c.etp_server_port), (3030, 2111));
        assert!(!c.http_server_enabled && !c.etp_server_enabled);
        assert_eq!(c.server_bindings, "127.0.0.1");
    }

    #[test]
    fn parses_and_keeps_unknown_keys() {
        let text = "\u{feff}; note\r\n[Everything]\r\nfolders=C:\\|D:\\my files\r\nhttp_server_enabled=1\r\nhttp_server_port = 8080\r\nfuture_key=x=y\r\n";
        let (c, problems) = Config::parse(text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(c.roots, [PathBuf::from("C:\\"), PathBuf::from("D:\\my files")]);
        assert!(c.http_server_enabled);
        assert_eq!(c.http_server_port, 8080);
        assert!(c.to_ini().contains("\r\nfuture_key=x=y\r\n"));
    }

    #[test]
    fn bad_values_keep_defaults() {
        let (c, problems) = Config::parse("http_server_port=99999\nmatch_case=maybe\nnonsense\n");
        assert_eq!(c, Config::default());
        assert_eq!(problems.len(), 3);
    }

    #[test]
    fn file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("evrs-ini-{}", std::process::id()));
        let path = dir.join("Everything.ini");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let mut c = Config::default();
        for (k, v) in [("exclude_folders", "C:\\Windows|C:\\Temp"), ("match_case", "1"), ("max_results", "7"), ("index_file", "F:\\x.evi")] {
            assert!(c.set(k, v).unwrap());
        }
        assert!(!c.set("no_such_key", "1").unwrap());
        c.save(&path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("[Everything]\r\n"));
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
