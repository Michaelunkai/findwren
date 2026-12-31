//! `Findwren.ini`: settings and startup options. The first run takes over the
//! settings of an installed voidtools Everything (read only).

use crate::index::SortKey;
use anyhow::{Context, Result, anyhow};
use crate::api::sort_name;
use std::path::{Path, PathBuf};

const SECTION: &str = "[Findwren]";

/// A result list column. The order in `Config::columns` is the display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    pub key: SortKey,
    pub width: i32,
    pub visible: bool,
}

fn default_columns() -> Vec<Column> {
    let c = |key, width, visible| Column { key, width, visible };
    vec![
        c(SortKey::Name, 384, true),
        c(SortKey::Parent, 384, true),
        c(SortKey::Size, 144, true),
        c(SortKey::Modified, 229, true),
        c(SortKey::Extension, 144, false),
        c(SortKey::Created, 229, false),
        c(SortKey::Accessed, 229, false),
        c(SortKey::Attributes, 105, false),
    ]
}

/// `name:384:1|parent:384:1|...`; columns left out keep their defaults.
fn parse_columns(v: &str) -> Result<Vec<Column>> {
    let mut out: Vec<Column> = Vec::new();
    for c in list(v) {
        let mut f = c.split(':');
        let (Some(k), Some(w), Some(on)) = (f.next(), f.next(), f.next()) else {
            return Err(anyhow!("bad column `{c}`"));
        };
        let key = crate::api::parse_sort(k)?.0;
        if out.iter().all(|o| o.key != key) {
            out.push(Column { key, width: number::<i32>("columns", w)?.clamp(20, 4000), visible: flag("columns", on)? });
        }
    }
    let missing = default_columns().into_iter().filter(|d| out.iter().all(|o| o.key != d.key)).collect::<Vec<_>>();
    out.extend(missing.into_iter().map(|c| Column { visible: false, ..c }));
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Folders or volumes to index (`|` separated in the file).
    pub roots: Vec<PathBuf>,
    pub exclude: Vec<String>,
    /// Where the index is kept between runs.
    pub index_file: PathBuf,
    /// `folders` and `exclude_folders` the stored index was made for.
    pub indexed: String,
    /// Let an elevated helper open NTFS volumes for direct access.
    pub run_as_admin: bool,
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
    /// Position and size of the window; x = -1 lets Windows place it.
    pub window_x: i32,
    pub window_y: i32,
    pub window_wide: i32,
    pub window_high: i32,
    pub maximized: bool,
    pub ontop: bool,
    pub run_in_background: bool,
    pub show_tray_icon: bool,
    pub status_bar_visible: bool,
    pub show_highlighted_search_terms: bool,
    pub zoom: i32,
    pub sort: SortKey,
    pub sort_ascending: bool,
    pub columns: Vec<Column>,
    /// Name and search text.
    pub bookmarks: Vec<(String, String)>,
    /// Keys we do not know, kept when saving.
    unknown: Vec<(String, String)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: vec![PathBuf::from("C:\\")],
            exclude: Vec::new(),
            index_file: app_folder("LOCALAPPDATA").join("Findwren.db"),
            indexed: String::new(),
            run_as_admin: true,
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
            window_x: -1,
            window_y: -1,
            window_wide: 1189,
            window_high: 993,
            maximized: false,
            ontop: false,
            run_in_background: true,
            show_tray_icon: true,
            status_bar_visible: true,
            show_highlighted_search_terms: true,
            zoom: 0,
            sort: SortKey::Name,
            sort_ascending: true,
            columns: default_columns(),
            bookmarks: Vec::new(),
            unknown: Vec::new(),
        }
    }
}

/// `Findwren` inside a per-user folder given by an environment variable.
fn app_folder(var: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default().join("Findwren")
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
            ("indexed", self.indexed.clone()),
            ("run_as_admin", b(self.run_as_admin)),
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
            ("window_x", self.window_x.to_string()),
            ("window_y", self.window_y.to_string()),
            ("window_wide", self.window_wide.to_string()),
            ("window_high", self.window_high.to_string()),
            ("maximized", b(self.maximized)),
            ("ontop", b(self.ontop)),
            ("run_in_background", b(self.run_in_background)),
            ("show_tray_icon", b(self.show_tray_icon)),
            ("status_bar_visible", b(self.status_bar_visible)),
            ("show_highlighted_search_terms", b(self.show_highlighted_search_terms)),
            ("zoom", self.zoom.to_string()),
            ("sort", sort_name(self.sort).into()),
            ("sort_ascending", b(self.sort_ascending)),
            (
                "columns",
                self.columns
                    .iter()
                    .map(|c| format!("{}:{}:{}", sort_name(c.key), c.width, c.visible as u8))
                    .collect::<Vec<_>>()
                    .join("|"),
            ),
        ];
        out.extend(self.bookmarks.iter().map(|(n, s)| ("bookmark", format!("{n}\t{s}"))));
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
            "indexed" => self.indexed = v.to_string(),
            "run_as_admin" => self.run_as_admin = flag(key, v)?,
            "window_x" => self.window_x = number(key, v)?,
            "window_y" => self.window_y = number(key, v)?,
            "window_wide" => self.window_wide = number(key, v)?,
            "window_high" => self.window_high = number(key, v)?,
            "maximized" => self.maximized = flag(key, v)?,
            "ontop" => self.ontop = flag(key, v)?,
            "run_in_background" => self.run_in_background = flag(key, v)?,
            "show_tray_icon" => self.show_tray_icon = flag(key, v)?,
            "status_bar_visible" => self.status_bar_visible = flag(key, v)?,
            "show_highlighted_search_terms" => self.show_highlighted_search_terms = flag(key, v)?,
            "zoom" => self.zoom = number::<i32>(key, v)?.clamp(-6, 27),
            "sort" => self.sort = crate::api::parse_sort(v)?.0,
            "sort_ascending" => self.sort_ascending = flag(key, v)?,
            "columns" => self.columns = parse_columns(v)?,
            "bookmark" => {
                let (n, s) = v.split_once('\t').unwrap_or((v, v));
                self.bookmarks.push((n.into(), s.into()));
            }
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

    /// `%APPDATA%\Findwren\Findwren.ini`
    pub fn default_path() -> PathBuf {
        app_folder("APPDATA").join("Findwren.ini")
    }

    /// What an index must have been built for to be reusable.
    pub fn index_scope(&self) -> String {
        let roots: Vec<_> = self.roots.iter().map(|r| r.to_string_lossy()).collect();
        format!("{}>{}", roots.join("|"), self.exclude.join("|"))
    }

    /// The settings at the default path; a first run imports Everything's.
    pub fn load_or_import() -> Result<Self> {
        let path = Self::default_path();
        let theirs = std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Everything\\Everything.ini"));
        match theirs.filter(|_| !path.exists()).and_then(|t| std::fs::read(t).ok()) {
            Some(b) => Ok(Self::import_everything(&String::from_utf8_lossy(&b))),
            None => Self::load(&path),
        }
    }

    /// Volumes, folders, match options, sort, columns and window of an
    /// Everything 1.4 INI.
    pub fn import_everything(text: &str) -> Self {
        let get = |k: &str| {
            text.lines().find_map(|l| l.trim().split_once('=').filter(|(n, _)| *n == k).map(|(_, v)| v.trim()))
        };
        let quoted = |k: &str| -> Vec<String> {
            let v = get(k).unwrap_or("");
            v.split('"').skip(1).step_by(2).filter(|s| !s.is_empty()).map(|s| s.replace("\\\\", "\\")).collect()
        };
        let mut c = Self::default();
        let mut on = |keys: &[&str]| {
            for k in keys {
                if let Some(v) = get(k) {
                    let _ = c.set(k, v);
                }
            }
        };
        on(&["match_case", "match_whole_word", "match_path", "match_regex", "window_x", "window_y", "window_wide",
            "window_high", "maximized", "ontop", "run_in_background", "show_tray_icon", "status_bar_visible",
            "show_highlighted_search_terms", "sort_ascending"]);
        let sort = match get("sort").unwrap_or("Name") {
            "Path" => SortKey::Parent,
            "Size" => SortKey::Size,
            "Extension" => SortKey::Extension,
            "Date Modified" => SortKey::Modified,
            "Date Created" => SortKey::Created,
            "Date Accessed" => SortKey::Accessed,
            "Attributes" => SortKey::Attributes,
            _ => SortKey::Name,
        };
        c.sort = sort;

        let includes: Vec<&str> = get("ntfs_volume_includes").unwrap_or("").split(',').collect();
        let volumes = quoted("ntfs_volume_paths");
        let mut roots: Vec<PathBuf> = volumes
            .iter()
            .enumerate()
            .filter(|(i, v)| includes.get(*i).is_none_or(|n| *n != "0") && v.ends_with(':'))
            .map(|(_, v)| PathBuf::from(format!("{v}\\")))
            .collect();
        roots.extend(quoted("folders").into_iter().map(PathBuf::from));
        if !roots.is_empty() {
            c.roots = roots;
        }
        if get("exclude_list_enabled") != Some("0") {
            c.exclude = quoted("exclude_folders");
        }

        let names = [
            (SortKey::Name, "name"),
            (SortKey::Parent, "path"),
            (SortKey::Size, "size"),
            (SortKey::Extension, "extension"),
            (SortKey::Modified, "last_write_time"),
            (SortKey::Created, "creation_time"),
            (SortKey::Accessed, "date_accessed"),
            (SortKey::Attributes, "attribute"),
        ];
        let part = |n: &str, p: &str| get(&format!("{n}_column_{p}")).and_then(|v| v.parse::<i32>().ok());
        let mut columns: Vec<(i32, Column)> = Vec::new();
        for (key, n) in names {
            let d = default_columns().into_iter().find(|d| d.key == key).expect("every key has a default");
            let visible = part(n, "visible").map_or(d.visible, |v| v != 0);
            let width = part(n, "width").unwrap_or(d.width).clamp(20, 4000);
            // Hidden columns keep stale positions: put them last.
            let pos = part(n, "pos").unwrap_or(99) + if visible { 0 } else { 100 };
            columns.push((pos, Column { key, width, visible }));
        }
        columns.sort_by_key(|(p, _)| *p);
        c.columns = columns.into_iter().map(|(_, c)| c).collect();
        c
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
        let text = "\u{feff}; note\r\n[Findwren]\r\nfolders=C:\\|D:\\my files\r\nhttp_server_enabled=1\r\nhttp_server_port = 8080\r\nfuture_key=x=y\r\n";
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
        let dir = std::env::temp_dir().join(format!("findwren-ini-{}", std::process::id()));
        let path = dir.join("Findwren.ini");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let mut c = Config::default();
        for (k, v) in [("exclude_folders", "C:\\Windows|C:\\Temp"), ("match_case", "1"), ("max_results", "7"), ("index_file", "F:\\x.db"), ("sort", "size"), ("columns", "size:90:1|name:200:1")] {
            assert!(c.set(k, v).unwrap());
        }
        c.bookmarks = vec![("Big = files".into(), "size:>1gb".into())];
        assert_eq!((c.columns[0].key, c.columns.len()), (SortKey::Size, 8));
        assert!(!c.set("no_such_key", "1").unwrap());
        c.save(&path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().starts_with("[Findwren]\r\n"));
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn imports_an_everything_ini() {
        let c = Config::import_everything(
            "; note\r\n[Everything]\r\nwindow_wide=1000\r\nmatch_case=1\r\nrun_in_background=1\r\nsort=Size\r\nsort_ascending=0\r\n\
             ntfs_volume_paths=\"C:\",\"D:\"\r\nntfs_volume_includes=1,0\r\nfolders=\"E:\\\\data\"\r\nexclude_folders=\"C:\\\\Temp\"\r\n\
             name_column_pos=0\r\nsize_column_visible=1\r\nsize_column_pos=1\r\nsize_column_width=77\r\n\
             path_column_visible=1\r\npath_column_pos=2\r\nlast_write_time_column_visible=0\r\nhttp_server_port=80\r\n",
        );
        assert_eq!(c.roots, [PathBuf::from("C:\\"), PathBuf::from("E:\\data")]);
        assert_eq!(c.exclude, ["C:\\Temp"]);
        assert_eq!((c.sort, c.sort_ascending, c.window_wide, c.match_case), (SortKey::Size, false, 1000, true));
        let shown: Vec<_> = c.columns.iter().filter(|c| c.visible).map(|c| (c.key, c.width)).collect();
        assert_eq!(shown, [(SortKey::Name, 384), (SortKey::Size, 77), (SortKey::Parent, 384)]);
        assert_eq!(c.http_server_port, 3030, "their ports stay theirs");
    }
}
