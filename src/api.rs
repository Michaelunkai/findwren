//! One search request/response shared by the CLI, the pipe, HTTP and ETP.
//!
//! Option names follow the voidtools HTTP query string (`search`, `offset`,
//! `count`, `case`, `wholeword`, `regex`, `sort`, `ascending`, `*_column`).
//! Difference: `path=1` selects the path column here; full-path matching is
//! `match_path=1`.

use crate::index::{Delta, FILETIME_TO_UNIX_EPOCH, FileEntry, FileIndex, SortKey, key_value, sort_positions};
use std::collections::HashSet;
use crate::query::{SearchContext, needs_whole_index, search};
use anyhow::{Result, anyhow};
use std::sync::Arc;
use serde_json::{Map, Value, json};

/// Result count when a request names none (voidtools default).
pub const DEFAULT_COUNT: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub search: String,
    /// Only results inside this folder.
    pub within: String,
    pub offset: usize,
    pub count: usize,
    pub case: bool,
    pub whole_word: bool,
    pub match_path: bool,
    pub regex: bool,
    /// None keeps index order.
    pub sort: Option<SortKey>,
    pub ascending: bool,
    pub columns: Columns,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Columns {
    pub path: bool,
    pub size: bool,
    pub created: bool,
    pub modified: bool,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            search: String::new(),
            within: String::new(),
            offset: 0,
            count: DEFAULT_COUNT,
            case: false,
            whole_word: false,
            match_path: false,
            regex: false,
            sort: None,
            ascending: true,
            columns: Columns::default(),
        }
    }
}

const SORT_NAMES: [(&str, SortKey); 9] = [
    ("name", SortKey::Name),
    ("path", SortKey::FullPath),
    ("size", SortKey::Size),
    ("extension", SortKey::Extension),
    ("date_created", SortKey::Created),
    ("date_modified", SortKey::Modified),
    ("date_accessed", SortKey::Accessed),
    ("attributes", SortKey::Attributes),
    ("parent", SortKey::Parent),
];

pub fn sort_name(key: SortKey) -> &'static str {
    SORT_NAMES.iter().find(|(_, k)| *k == key).map_or("name", |(n, _)| n)
}

/// `size`, `date-modified`, `size-descending` -> key and direction.
pub fn parse_sort(s: &str) -> Result<(SortKey, bool)> {
    let s = s.trim().to_lowercase().replace('-', "_");
    let (name, ascending) = match (s.strip_suffix("_descending"), s.strip_suffix("_ascending")) {
        (Some(n), _) => (n, false),
        (_, Some(n)) => (n, true),
        _ => (s.as_str(), true),
    };
    SORT_NAMES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, k)| (*k, ascending))
        .ok_or_else(|| anyhow!("unknown sort `{name}`"))
}

impl Request {
    /// Set one named option. Unknown names are ignored, bad values are errors.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let number = || value.trim().parse::<usize>().map_err(|_| anyhow!("`{key}` needs a number, got `{value}`"));
        let on = || match value.trim() {
            "true" => Ok(true),
            "false" | "" => Ok(false),
            _ => number().map(|n| n != 0),
        };
        match key {
            "search" | "s" | "q" => self.search = value.to_string(),
            "within" => self.within = value.to_string(),
            "offset" | "o" => self.offset = number()?,
            "count" | "c" => self.count = number()?,
            "case" | "i" => self.case = on()?,
            "wholeword" | "w" => self.whole_word = on()?,
            "match_path" => self.match_path = on()?,
            "regex" | "r" => self.regex = on()?,
            "sort" => {
                let (k, ascending) = parse_sort(value)?;
                self.sort = Some(k);
                if !ascending {
                    self.ascending = false;
                }
            }
            "ascending" => self.ascending = on()?,
            "path" | "path_column" => self.columns.path = on()?,
            "size" | "size_column" => self.columns.size = on()?,
            "created" | "date_created_column" => self.columns.created = on()?,
            "modified" | "date_modified_column" => self.columns.modified = on()?,
            _ => {}
        }
        Ok(())
    }

    pub fn from_json(v: &Value) -> Result<Self> {
        let map = v.as_object().ok_or_else(|| anyhow!("request must be a JSON object"))?;
        let mut r = Self::default();
        for (k, v) in map {
            match v {
                Value::String(s) => r.set(k, s)?,
                Value::Bool(_) | Value::Number(_) => r.set(k, &v.to_string())?,
                Value::Null => {}
                _ => return Err(anyhow!("`{k}` must be a string, number or boolean")),
            }
        }
        Ok(r)
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "search": self.search, "within": self.within,
            "offset": self.offset, "count": self.count,
            "case": self.case, "wholeword": self.whole_word,
            "match_path": self.match_path, "regex": self.regex,
            "ascending": self.ascending,
            "path": self.columns.path, "size": self.columns.size,
            "created": self.columns.created, "modified": self.columns.modified,
        });
        if let Some(k) = self.sort {
            v["sort"] = json!(sort_name(k));
        }
        v
    }
}

/// `1234567` -> `1,234,567`
pub fn group_digits(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::with_capacity(d.len() + d.len() / 3);
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn prepare(r: &Request) -> (SearchContext, String, String) {
    let ctx = SearchContext {
        match_path_default: r.match_path,
        whole_words_default: r.whole_word,
        case_default: r.case,
        regex_default: r.regex,
        ..Default::default()
    };
    // In regex mode the whole text is one pattern, spaces and all.
    let text = if r.regex && !r.search.contains('"') { format!("\"{}\"", r.search) } else { r.search.clone() };
    let within = r.within.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    (ctx, text, within)
}

fn is_within(f: &FileEntry, folder: &str) -> bool {
    f.path.to_lowercase().strip_prefix(folder).is_some_and(|rest| rest.starts_with('\\'))
}

/// Carry index changes over to the complete, sorted result of `r`. None when
/// that needs a new search. Costs one pass over the rows, not over the index.
pub fn update(rows: &[Arc<FileEntry>], r: &Request, deltas: &[Arc<Delta>]) -> Option<Vec<Arc<FileEntry>>> {
    let (ctx, text, within) = prepare(r);
    let key = r.sort?;
    if deltas.iter().any(|d| d.rebuilt) || needs_whole_index(&text) {
        return None;
    }
    let mut gone: HashSet<*const FileEntry> = HashSet::new();
    let mut added: Vec<Arc<FileEntry>> = Vec::new();
    for d in deltas {
        added.retain(|a| !d.removed.iter().any(|r| Arc::ptr_eq(a, r)));
        gone.extend(d.removed.iter().map(Arc::as_ptr));
        added.extend(d.added.iter().cloned());
    }
    // A search that ran after the change has these already.
    gone.extend(added.iter().map(Arc::as_ptr));
    if !text.trim().is_empty() {
        let hits = search(&text, &added, &ctx, usize::MAX).ok()?;
        added = hits.into_iter().map(|i| Arc::clone(&added[i])).collect();
    }
    if !within.is_empty() {
        added.retain(|f| is_within(f, &within));
    }

    let mut out: Vec<_> = rows.iter().filter(|f| !gone.contains(&Arc::as_ptr(f))).cloned().collect();
    let before = |a: &FileEntry, k: &crate::index::KeyValue| {
        let a = key_value(a, key);
        if r.ascending { a <= *k } else { a >= *k }
    };
    let mut places: Vec<(usize, Arc<FileEntry>)> = added
        .into_iter()
        .map(|f| {
            let k = key_value(&f, key);
            (out.partition_point(|a| before(a, &k)), f)
        })
        .collect();
    places.sort_by(|a, b| {
        let by_key = key_value(&a.1, key).cmp(&key_value(&b.1, key));
        a.0.cmp(&b.0).then(if r.ascending { by_key } else { by_key.reverse() })
    });
    if !places.is_empty() {
        let mut merged = Vec::with_capacity(out.len() + places.len());
        let mut rest = out.into_iter();
        let mut taken = 0;
        for (at, f) in places {
            merged.extend(rest.by_ref().take(at - taken));
            taken = at;
            merged.push(f);
        }
        merged.extend(rest);
        out = merged;
    }
    Some(out)
}

/// Total number of matches, and the requested window of them.
pub fn find(index: &FileIndex, r: &Request) -> Result<(usize, Vec<Arc<FileEntry>>)> {
    let (ctx, search_text, within) = prepare(r);
    index.with_entries(|files| {
        let mut hits = if r.search.trim().is_empty() {
            (0..files.len()).collect()
        } else {
            search(&search_text, files, &ctx, usize::MAX)?
        };
        if !within.is_empty() {
            hits.retain(|&i| is_within(&files[i], &within));
        }
        if let Some(key) = r.sort {
            // Few hits: sort them. Many: pick them out of the cached full order.
            let mut p: Vec<u32> = hits.iter().map(|&i| i as u32).collect();
            if p.len() < 20_000 {
                sort_positions(&mut p, files, key);
            } else {
                let mut hit = vec![false; files.len()];
                p.iter().for_each(|&i| hit[i as usize] = true);
                p = index.order(key, files).iter().copied().filter(|&i| hit[i as usize]).collect();
            }
            hits = p.into_iter().map(|i| i as usize).collect();
            if !r.ascending {
                hits.reverse();
            }
        }
        let window = hits.iter().skip(r.offset).take(r.count).map(|&i| files[i].clone()).collect();
        Ok((hits.len(), window))
    })
}

/// voidtools JSON result object: sizes and FILETIME dates are strings, `path`
/// is the parent folder.
pub fn render(total: usize, entries: &[Arc<FileEntry>], c: Columns) -> Value {
    let filetime = |unix: u64| match unix {
        0 => String::new(),
        t => (t * 10_000_000 + FILETIME_TO_UNIX_EPOCH).to_string(),
    };
    let results: Vec<Value> = entries
        .iter()
        .map(|e| {
            let mut m = Map::new();
            m.insert("type".into(), json!(if e.is_file { "file" } else { "folder" }));
            m.insert("name".into(), json!(e.name()));
            if c.path {
                m.insert("path".into(), json!(e.parent()));
            }
            if c.size {
                m.insert("size".into(), json!(if e.is_file { e.size.to_string() } else { String::new() }));
            }
            if c.created {
                m.insert("date_created".into(), json!(filetime(e.created)));
            }
            if c.modified {
                m.insert("date_modified".into(), json!(filetime(e.modified)));
            }
            Value::Object(m)
        })
        .collect();
    json!({ "totalResults": total, "results": results })
}

/// Run a request and render it.
pub fn answer(index: &FileIndex, r: &Request) -> Result<Value> {
    let (total, entries) = find(index, r)?;
    Ok(render(total, &entries, r.columns))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn sample() -> FileIndex {
        let idx = FileIndex::new();
        for (path, size) in [("F:\\a\\Report.txt", 30), ("F:\\a\\report old.txt", 10), ("F:\\b\\reporter.md", 20)] {
            let mut e = FileEntry::new(path, true, 2);
            e.size = size;
            e.modified = 1_767_225_600;
            idx.upsert(e);
        }
        idx.upsert(FileEntry::new("F:\\a", false, 1));
        idx
    }

    fn names(r: &Request) -> Vec<String> {
        find(&sample(), r).unwrap().1.iter().map(|e| e.name().to_string()).collect()
    }

    fn req(pairs: &[(&str, &str)]) -> Request {
        let mut r = Request::default();
        for (k, v) in pairs {
            r.set(k, v).unwrap();
        }
        r
    }

    #[test]
    fn options_change_the_result() {
        assert_eq!(names(&req(&[("search", "report")])).len(), 3);
        assert_eq!(names(&req(&[("search", "Report"), ("case", "1")])), ["Report.txt"]);
        assert_eq!(names(&req(&[("search", "report"), ("wholeword", "1")])), ["Report.txt", "report old.txt"]);
        assert_eq!(names(&req(&[("search", "^rep.*md$"), ("regex", "1")])), ["reporter.md"]);
        assert_eq!(names(&req(&[("search", "f:\\b"), ("match_path", "1")])), ["reporter.md"]);
        assert_eq!(names(&req(&[("search", "report"), ("within", "f:/B/")])), ["reporter.md"]);
        assert_eq!(names(&req(&[("search", "")])).len(), 4, "empty search lists everything");
    }

    #[test]
    fn sort_and_window_keep_the_total() {
        let r = req(&[("search", "file:report"), ("sort", "size-descending"), ("offset", "1"), ("count", "1")]);
        let (total, hits) = find(&sample(), &r).unwrap();
        assert_eq!(total, 3);
        assert_eq!(hits[0].size, 20);
        assert!(parse_sort("bogus").is_err());
    }

    #[test]
    fn rendered_shape() {
        let r = req(&[("search", "Report.txt"), ("path", "1"), ("size", "1"), ("modified", "1")]);
        assert_eq!(
            answer(&sample(), &r).unwrap(),
            json!({"totalResults": 1, "results": [{
                "type": "file", "name": "Report.txt", "path": "F:\\a",
                "size": "30", "date_modified": "134116992000000000"
            }]})
        );
        let bare = answer(&sample(), &req(&[("search", "Report.txt")])).unwrap();
        assert_eq!(bare["results"][0], json!({"type": "file", "name": "Report.txt"}));
    }

    #[test]
    fn json_roundtrip_and_errors() {
        let r = req(&[("search", "x"), ("sort", "date-modified-descending"), ("count", "7"), ("case", "true"), ("size", "1")]);
        assert_eq!(Request::from_json(&r.to_json()).unwrap(), r);
        assert!(Request::from_json(&json!([1])).is_err());
        assert!(Request::from_json(&json!({"count": "many"})).is_err());
        assert!(Request::from_json(&json!({"search": {"a": 1}})).is_err());
    }

    #[test]
    fn updates_equal_a_new_search() {
        for (search, sort) in [("report", "size-descending"), ("report", "name"), ("", "date-modified"), ("ext:md", "path"), ("!old", "size")] {
            let idx = sample();
            let r = req(&[("search", search), ("sort", sort), ("count", "999")]);
            let rows = find(&idx, &r).unwrap().1;
            let new = |p: &str, size| {
                let mut e = FileEntry::new(p, true, 2);
                e.size = size;
                e
            };
            let one = idx.apply_changes(&["F:\\a\\Report.txt".into()], vec![new("F:\\b\\reporter.md", 5), new("F:\\c\\report2.md", 15)]);
            let two = idx.apply_changes(&["F:\\c\\report2.md".into()], vec![new("F:\\c\\report3.md", 25), new("F:\\c\\x.txt", 1)]);
            let names = |v: &[Arc<FileEntry>]| v.iter().map(|e| (e.path.to_string(), e.size)).collect::<Vec<_>>();
            let deltas = [Arc::new(one), Arc::new(two)];
            let mut updated = names(&update(&rows, &r, &deltas).unwrap());
            let fresh = find(&idx, &r).unwrap().1;
            // Applying changes the search already saw must not repeat rows.
            assert_eq!(update(&fresh, &r, &deltas).unwrap().len(), fresh.len(), "{search}");
            let mut fresh = names(&fresh);
            if sort == "date-modified" {
                (updated.sort(), fresh.sort()); // all but one share a date
            }
            assert_eq!(updated, fresh, "{search} {sort}");
        }
        let r = req(&[("search", "dupe:"), ("sort", "name")]);
        assert!(update(&[], &r, &[]).is_none(), "depends on all entries");
    }
}
