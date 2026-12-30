//! Everything search syntax: tokenizer, parser, evaluator.
//!
//! Grammar (Everything 1.5):
//!   query   := or_expr
//!   or_expr := and_expr ( '|' and_expr )*     // OR binds tighter than AND by default
//!   and_expr := unary+                        // whitespace = AND
//!   unary   := '!' unary | '<' or_expr '>' | term
//!   term    := [mods] [function ':'] value
//!
//! Modifiers may be negated with `no-`, hyphens are optional, and a `*` suffix
//! (`regex*:`, `content*:`) makes the rest of the term plain text.
//! Functions accept comparison operators, ranges, lists (`;`), sub-expressions
//! (`content:<a b>`) and `$property:` substitution.

use crate::index::FileEntry;
use anyhow::{Result, anyhow};
use regex::Regex;
use std::collections::HashMap;

// ------------------------------------------------------------------ tokenizer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    LAngle,
    RAngle,
    Or,
    Not,
    Term(String),
}

fn tokenize(q: &str) -> Result<Vec<Tok>> {
    let chars: Vec<char> = q.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            ' ' | '\t' | '\r' | '\n' => i += 1,
            '<' | '>' | '|' | '!' if is_op_pos(&chars, i) => {
                toks.push(match chars[i] {
                    '<' => Tok::LAngle,
                    '>' => Tok::RAngle,
                    '|' => Tok::Or,
                    _ => Tok::Not,
                });
                i += 1;
            }
            '"' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '"' {
                        closed = true;
                        i += 1;
                        break;
                    }
                    s.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(anyhow!("Unbalanced quote in search"));
                }
                // Quoted text is plain: no entity decoding, no operator parsing.
                toks.push(Tok::Term(s));
            }
            _ => {
                let mut s = String::new();
                while i < chars.len() && !is_break(&chars, i) {
                    s.push(chars[i]);
                    i += 1;
                }
                toks.push(Tok::Term(decode_entities(&s)?));
            }
        }
    }
    Ok(toks)
}

/// Operator chars only act as operators at term boundaries: start of input,
/// after whitespace, or (for `>`) before whitespace/end. Inline uses like
/// `size:>1mb`, `size:<1mb` or `size:!5mb` stay part of the term.
fn is_op_pos(chars: &[char], i: usize) -> bool {
    match chars[i] {
        '<' => i == 0 || chars[i - 1].is_whitespace(),
        '|' => i == 0 || chars[i - 1].is_whitespace() || chars[i - 1] == '<',
        '!' => i == 0 || chars[i - 1].is_whitespace(),
        '>' => {
            i == 0
                || chars[i - 1].is_whitespace()
                || chars[i - 1] == '<'
                || i + 1 >= chars.len()
                || chars[i + 1].is_whitespace()
        }
        _ => false,
    }
}

/// The term scanner stops at whitespace, quotes, and operator chars that are
/// acting as operators (same rule as `is_op_pos`).
fn is_break(chars: &[char], i: usize) -> bool {
    matches!(chars[i], ' ' | '\t' | '\r' | '\n' | '"') || is_op_pos(chars, i)
}

/// Decode `&sp &vert &excl &lt &gt &quot &#n &#xN`. A bare `&` stays literal.
fn decode_entities(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];

        // Entity name runs up to ':', ';' or whitespace.
        let end = rest
            .find(|c: char| c == ':' || c == ';' || c == ' ' || c == '\t')
            .unwrap_or(rest.len());
        let (name, tail) = rest.split_at(end);

        let decoded = match name {
            "sp" => Some(" ".to_string()),
            "vert" => Some("|".to_string()),
            "excl" => Some("!".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            _ if name.starts_with('#') => {
                let digits = &name[1..];
                let (num, hex) = match digits.strip_prefix(['x', 'X']) {
                    Some(n) => (n, true),
                    None => (digits, false),
                };
                if num.is_empty() {
                    return Err(anyhow!("Bad character entity: &{}", name));
                }
                let cp = if hex {
                    u32::from_str_radix(num, 16).map_err(|_| anyhow!("Bad hex entity: &{}", name))?
                } else {
                    num.parse::<u32>().map_err(|_| anyhow!("Bad numeric entity: &{}", name))?
                };
                match char::from_u32(cp) {
                    Some(c) => Some(c.to_string()),
                    None => return Err(anyhow!("Invalid codepoint in entity: &{}", name)),
                }
            }
            _ => None,
        };

        match decoded {
            Some(d) => {
                out.push_str(&d);
                // Numeric/named entities may carry a trailing ';' terminator.
                rest = tail.strip_prefix(';').unwrap_or(tail);
            }
            None => {
                // Not an entity: emit the '&' and keep scanning after it.
                out.push('&');
                rest = name;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

// ------------------------------------------------------------------ AST

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    Substring,
    WholeWord,
    Prefix,
    Suffix,
    Whole,
    StartWith,
    EndWith,
}

#[derive(Debug, Clone, Default)]
struct TermMods {
    case: Option<bool>,
    diacritics: bool,
    ignore_punctuation: bool,
    ignore_whitespace: bool,
    whole_words: Option<bool>,
    prefix: Option<bool>,
    suffix: Option<bool>,
    match_path: Option<bool>,
    file_only: bool,
    folder_only: bool,
    /// `nofile:` / `nofolder:` — exclude matching files/folders.
    not_file: bool,
    not_folder: bool,
    regex: Option<bool>,
    wildcards: Option<bool>,
    whole: Option<bool>,
    start_with: Option<bool>,
    end_with: Option<bool>,
    multi_string: bool,
    all_strings: bool,
    /// `regex*:` / `content*:` — stop parsing the value.
    plain_tail: bool,
    /// `?case:` — apply to the rest of the whole search.
    global: bool,
    /// Set when the term came from a `<...>` group so the group inherits modifiers.
    from_group: bool,
}

#[derive(Debug, Clone)]
struct TermSpec {
    text: String,
    func: Option<String>,
    mods: TermMods,
    /// True when the term was wrapped in quotes (plain text, no operators).
    quoted: bool,
}

#[derive(Debug, Clone)]
enum Node {
    Or(Vec<Node>),
    And(Vec<Node>),
    Not(Box<Node>),
    Term(TermSpec),
}

// ------------------------------------------------------------------ parser

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    or_precedence: bool,
    /// `?modifier:` state carried across terms.
    global: TermMods,
}

impl Parser {
    fn parse(&mut self) -> Result<Node> {
        if self.or_precedence {
            self.or_expr()
        } else {
            self.and_expr()
        }
    }

    fn or_expr(&mut self) -> Result<Node> {
        let first = self.and_expr()?;
        if !self.peek_is(Tok::Or) {
            return Ok(first);
        }
        let mut alts = vec![first];
        while self.peek_is(Tok::Or) {
            self.pos += 1;
            alts.push(self.and_expr()?);
        }
        Ok(Node::Or(alts))
    }

    fn and_expr(&mut self) -> Result<Node> {
        let mut terms = Vec::new();
        loop {
            if self.at_end() || self.peek_is(Tok::Or) || self.peek_is(Tok::RAngle) {
                break;
            }
            terms.push(self.unary()?);
        }
        match terms.len() {
            0 => Err(anyhow!("Empty search term")),
            1 => Ok(terms.pop().unwrap()),
            _ => Ok(Node::And(terms)),
        }
    }

    fn unary(&mut self) -> Result<Node> {
        if self.peek_is(Tok::Not) {
            self.pos += 1;
            return Ok(Node::Not(Box::new(self.unary()?)));
        }

        // A bare modifier term followed by `<` applies to the whole group:
        // `case:<foo bar>`, `?regex:<...>`.
        if let Some(Tok::Term(t)) = self.toks.get(self.pos).cloned() {
            if let Some(mods) = pure_modifier_mods(&t) {
                let global = mods.global;
                self.pos += 1;
                if self.peek_is(Tok::LAngle) {
                    self.pos += 1;
                    let inner = self.or_expr()?;
                    if !self.peek_is(Tok::RAngle) {
                        return Err(anyhow!("Missing closing '>'"));
                    }
                    self.pos += 1;
                    if global {
                        merge_mods(&mut self.global, &mods);
                    }
                    return Ok(apply_group_mods(inner, &mods));
                }
                // Modifier with no group: no-op term; keep parsing.
                if global {
                    merge_mods(&mut self.global, &mods);
                }
                return self.unary();
            }
        }

        if self.peek_is(Tok::LAngle) {
            self.pos += 1;
            let inner = self.or_expr()?;
            if !self.peek_is(Tok::RAngle) {
                return Err(anyhow!("Missing closing '>'"));
            }
            self.pos += 1;
            return Ok(inner);
        }

        match self.next()? {
            Tok::Term(t) => {
                let node = parse_term(&t, &self.global)?;
                // `?modifier:` enables the modifier for the rest of the search.
                if let Node::Term(spec) = &node {
                    if spec.mods.global {
                        let mut g = spec.mods.clone();
                        g.global = false;
                        merge_mods(&mut self.global, &g);
                    }
                }
                Ok(node)
            }
            other => Err(anyhow!("Unexpected token {:?}", other)),
        }
    }

    fn peek_is(&self, t: Tok) -> bool {
        self.toks.get(self.pos) == Some(&t)
    }
    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }
    fn next(&mut self) -> Result<Tok> {
        if self.at_end() {
            Err(anyhow!("Unexpected end of search"))
        } else {
            let t = self.toks[self.pos].clone();
            self.pos += 1;
            Ok(t)
        }
    }

}

/// Push a group's modifiers down into every term it contains.
fn apply_group_mods(node: Node, mods: &TermMods) -> Node {
    if mods.case.is_none()
        && mods.whole_words.is_none()
        && mods.prefix.is_none()
        && !mods.match_path.unwrap_or(false)
        && !mods.regex.unwrap_or(false)
    {
        return node;
    }
    match node {
        Node::Term(mut t) => {
            merge_mods(&mut t.mods, mods);
            Node::Term(t)
        }
        Node::Or(v) => Node::Or(v.into_iter().map(|n| apply_group_mods(n, mods)).collect()),
        Node::And(v) => Node::And(v.into_iter().map(|n| apply_group_mods(n, mods)).collect()),
        Node::Not(b) => Node::Not(Box::new(apply_group_mods(*b, mods))),
    }
}

/// True when the term is nothing but modifiers (e.g. `case:`, `?regex:`,
/// `file:folder:`), returning the accumulated modifiers.
fn pure_modifier_mods(t: &str) -> Option<TermMods> {
    let mut mods = TermMods::default();
    let mut rest = t;
    let mut found = false;
    loop {
        let colon = rest.find(':')?;
        let head = &rest[..colon];
        if head.is_empty() || !head.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
            break;
        }
        let (head_name, plain_tail) = match head.strip_suffix('*') {
            Some(h) => (h, true),
            None => (head, false),
        };
        let norm = normalize(head_name);
        let global = norm.starts_with('?');
        let norm = norm.trim_start_matches('?').to_string();
        let negated = norm.starts_with("no");
        let bare = norm.strip_prefix("no").unwrap_or(&norm).to_string();
        if let Some(field) = modifier_field(&bare) {
            set_modifier(&mut mods, field, !negated);
            mods.global |= global;
            found = true;
            if plain_tail {
                // `regex*:` with nothing after it: still a pure modifier term.
                rest = &rest[colon + 1..];
                break;
            }
            rest = &rest[colon + 1..];
            continue;
        }
        break;
    }
    if found && rest.is_empty() {
        Some(mods)
    } else {
        None
    }
}

fn merge_mods(dst: &mut TermMods, src: &TermMods) {
    if dst.case.is_none() {
        dst.case = src.case;
    }
    if dst.whole_words.is_none() {
        dst.whole_words = src.whole_words;
    }
    if dst.prefix.is_none() {
        dst.prefix = src.prefix;
    }
    if dst.suffix.is_none() {
        dst.suffix = src.suffix;
    }
    if dst.match_path.is_none() {
        dst.match_path = src.match_path;
    }
    if dst.regex.is_none() {
        dst.regex = src.regex;
    }
    dst.diacritics |= src.diacritics;
    dst.ignore_punctuation |= src.ignore_punctuation;
    dst.ignore_whitespace |= src.ignore_whitespace;
}

// ------------------------------------------------------------------ term parsing

/// Hyphens are optional in modifier and function names.
fn normalize(s: &str) -> String {
    s.chars().filter(|c| *c != '-').collect::<String>().to_lowercase()
}

fn parse_term(raw: &str, global: &TermMods) -> Result<Node> {
    let mut mods = TermMods::default();
    let mut func: Option<String> = None;
    let mut text = raw;
    let quoted = raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2;

    // Peel leading modifiers and the function name.
    loop {
        let Some(colon) = text.find(':') else { break };
        let head = &text[..colon];
        if head.is_empty() || !head.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
            break;
        }

        // `*` suffix on a modifier => rest of the term is plain text.
        let (head_name, plain_tail) = match head.strip_suffix('*') {
            Some(h) => (h, true),
            None => (head, false),
        };
        let norm = normalize(head_name);
        let global_flag = norm.starts_with('?');
        let norm = norm.trim_start_matches('?').to_string();
        let negated = norm.starts_with("no");
        let bare = norm.strip_prefix("no").unwrap_or(&norm).to_string();

        if let Some(field) = modifier_field(&bare) {
            let on = !negated;
            set_modifier(&mut mods, field, on);
            if global_flag {
                mods.global = true;
            }
            if plain_tail {
                mods.plain_tail = true;
                text = &text[colon + 1..];
                break;
            }
            text = &text[colon + 1..];
            continue;
        }

        if let Some(f) = KNOWN_FUNCS.iter().find(|k| normalize(k) == norm) {
            func = Some(normalize(f));
            if plain_tail {
                mods.plain_tail = true;
            }
            text = &text[colon + 1..];
            continue;
        }

        // Unknown prefix: the colon is literal text.
        break;
    }

    if mods.global {
        // `?case: FOO BAR` — the modifier applies to the remainder of the search.
        // Handled by the caller copying `mods` into the parser global.
    }

    // Macro filters: audio: doc: exe: image: video: zip:
    let lower = text.to_lowercase();
    for (macro_name, exts) in DEFAULT_FILTERS {
        // Macro only fires as the whole term with a colon, never after a
        // function was peeled (`ext:doc` = extension "doc", not the doc macro).
        if func.is_none() && lower == format!("{}:", macro_name) {
            let mut m = TermMods::default();
            m.whole = Some(true);
            return Ok(Node::Term(TermSpec {
                text: (*exts).to_string(),
                func: Some("ext".into()),
                mods: m,
                quoted: false,
            }));
        }
    }

    // A bare drive letter (`c:`) means "on that drive".
    if text.len() == 2 && text.ends_with(':') && text.as_bytes()[0].is_ascii_alphabetic() {
        return Ok(Node::Term(TermSpec {
            text: format!("{}:", text.to_lowercase()),
            func: Some("path".into()),
            mods: TermMods::default(),
            quoted: false,
        }));
    }

    if text.is_empty() && func.is_none() {
        return Err(anyhow!("Empty search term"));
    }

    Ok(Node::Term(TermSpec {
        text: text.to_string(),
        func,
        mods,
        quoted,
    }))
}

#[derive(Clone, Copy)]
enum ModField {
    Case,
    Diacritics,
    IgnorePunctuation,
    IgnoreWhitespace,
    WholeWords,
    Prefix,
    Suffix,
    MatchPath,
    File,
    Folder,
    Regex,
    Wildcards,
    Whole,
    StartWith,
    EndWith,
    MultiString,
    AllStrings,
}

fn modifier_field(name: &str) -> Option<ModField> {
    Some(match name {
        "case" => ModField::Case,
        "diacritics" => ModField::Diacritics,
        "ignorepunctuation" => ModField::IgnorePunctuation,
        "ignorewhitespace" => ModField::IgnoreWhitespace,
        "wholewords" => ModField::WholeWords,
        "prefix" => ModField::Prefix,
        "suffix" => ModField::Suffix,
        "path" => ModField::MatchPath,
        "file" => ModField::File,
        "folder" => ModField::Folder,
        "regex" => ModField::Regex,
        "wildcards" => ModField::Wildcards,
        "whole" => ModField::Whole,
        "startwith" => ModField::StartWith,
        "endwith" => ModField::EndWith,
        "multistring" => ModField::MultiString,
        "allstrings" => ModField::AllStrings,
        _ => return None,
    })
}

fn set_modifier(m: &mut TermMods, field: ModField, on: bool) {
    match field {
        ModField::Case => m.case = Some(on),
        ModField::Diacritics => m.diacritics = on,
        ModField::IgnorePunctuation => m.ignore_punctuation = on,
        ModField::IgnoreWhitespace => m.ignore_whitespace = on,
        ModField::WholeWords => m.whole_words = Some(on),
        ModField::Prefix => m.prefix = Some(on),
        ModField::Suffix => m.suffix = Some(on),
        ModField::MatchPath => m.match_path = Some(on),
        ModField::File => {
            if on {
                m.file_only = true;
                m.not_file = false;
            } else {
                m.not_file = true;
                m.file_only = false;
            }
        }
        ModField::Folder => {
            if on {
                m.folder_only = true;
                m.not_folder = false;
            } else {
                m.not_folder = true;
                m.folder_only = false;
            }
        }
        ModField::Regex => m.regex = Some(on),
        ModField::Wildcards => m.wildcards = Some(on),
        ModField::Whole => m.whole = Some(on),
        ModField::StartWith => m.start_with = Some(on),
        ModField::EndWith => m.end_with = Some(on),
        ModField::MultiString => m.multi_string = on,
        ModField::AllStrings => m.all_strings = on,
    }
}

/// Everything's built-in type filters.
const DEFAULT_FILTERS: [(&str, &str); 6] = [
    ("audio", "mp3;flac;wav;ogg;oga;m4a;aac;wma;opus;mid;midi;ape;alac;ac3;amr;it;xm;s3m;mod;mp2;aiff;au;vox;gsm;wv;mmf;rf64"),
    ("doc", "doc;docx;xls;xlsx;ppt;pptx;odt;ods;odp;pdf;txt;rtf;mobi;epub;djv;djvu;md;tex;html;xhtml;xml;json;csv;log;ini;cfg;yaml;yml;toml;py;rs;cpp;c;h;hpp;java;js;ts;css;sql;php;ipynb"),
    ("exe", "exe;dll;sys;msi;com;scr;bat;cmd;ps1;vbs;jar;apk;app;deb;rpm;lnk;nt;efi;ocx;drv;cpl;gadget;msu;msp"),
    ("image", "jpg;jpeg;png;gif;bmp;tif;tiff;webp;ico;cur;svg;psd;raw;cr2;nef;dng;orf;rw2;arw;heic;heif;avif;jxl;pcx;tga;exif;ppm;pgm;pbm;hdr"),
    ("video", "mp4;avi;mkv;mov;wmv;flv;f4v;webm;mpg;mpeg;m4v;vob;ogv;3gp;3g2;ts;mts;m2ts;divx;rm;rmvb;asf;dv;h264;hevc;mpv"),
    ("zip", "zip;rar;7z;tar;gz;tgz;bz2;xz;zst;lz;lzh;cab;iso;ace;arj;jar;war;ear;apk;deb;rpm;dmg;vhd;vhdx;wim;esd;alz;cpi;ha;pak"),
];

const KNOWN_FUNCS: [&str; 26] = [
    "name", "path", "parent", "ext", "extension", "size", "fileindex", "folderindex",
    "filetime-created", "filetime-modified", "filetime-accessed",
    "date-created", "date-modified", "date-accessed",
    "attributes", "len", "depth", "content", "dupe", "child",
    "rigid", "any", "all", "empty", "type", "hash",
];

// ------------------------------------------------------------------ context

pub struct SearchContext {
    pub match_path_default: bool,
    pub whole_words_default: bool,
    pub case_default: bool,
    pub regex_default: bool,
    pub wildcards_default: bool,
    pub match_whole_filename_when_wildcards: bool,
    pub index: Option<crate::index::FileIndex>,
    pub limit: usize,
}

impl Default for SearchContext {
    fn default() -> Self {
        Self {
            match_path_default: false,
            whole_words_default: false,
            case_default: false,
            regex_default: false,
            wildcards_default: false,
            match_whole_filename_when_wildcards: true,
            index: None,
            limit: 1_000_000,
        }
    }
}

// ------------------------------------------------------------------ search

pub fn search(query: &str, files: &[FileEntry], ctx: &SearchContext, limit: usize) -> Result<Vec<usize>> {
    let toks = tokenize(query)?;
    if toks.is_empty() {
        return Ok(Vec::new());
    }
    let mut parser = Parser {
        toks,
        pos: 0,
        or_precedence: true,
        global: TermMods::default(),
    };
    let ast = parser.parse()?;
    if !parser.at_end() {
        return Err(anyhow!("Unexpected trailing token in search"));
    }

    let dupe_counts = if ast_uses_dupe(&ast) {
        Some(build_dupe_counts(files))
    } else {
        None
    };

    let mut out = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if eval(&ast, f, ctx, &dupe_counts) {
            out.push(i);
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

fn build_dupe_counts(files: &[FileEntry]) -> HashMap<(String, u64), u32> {
    let mut counts: HashMap<(String, u64), u32> = HashMap::new();
    for f in files {
        if f.is_file {
            *counts.entry((f.name.to_lowercase(), f.size)).or_insert(0) += 1;
        }
    }
    counts
}

fn ast_uses_dupe(n: &Node) -> bool {
    match n {
        Node::Term(t) => t.func.as_deref() == Some("dupe"),
        Node::Or(v) | Node::And(v) => v.iter().any(ast_uses_dupe),
        Node::Not(b) => ast_uses_dupe(b),
    }
}

fn eval(n: &Node, f: &FileEntry, ctx: &SearchContext, dupes: &Option<HashMap<(String, u64), u32>>) -> bool {
    match n {
        Node::Or(v) => v.iter().any(|c| eval(c, f, ctx, dupes)),
        Node::And(v) => v.iter().all(|c| eval(c, f, ctx, dupes)),
        Node::Not(b) => !eval(b, f, ctx, dupes),
        Node::Term(t) => eval_term(t, f, ctx, dupes),
    }
}

// ------------------------------------------------------------------ evaluation

fn eval_term(
    t: &TermSpec,
    f: &FileEntry,
    ctx: &SearchContext,
    dupes: &Option<HashMap<(String, u64), u32>>,
) -> bool {
    if t.mods.file_only && !f.is_file {
        return false;
    }
    if t.mods.folder_only && f.is_file {
        return false;
    }
    if t.mods.not_file && f.is_file {
        return false;
    }
    if t.mods.not_folder && !f.is_file {
        return false;
    }

    // Empty value matches "any non-empty text / any non-zero number".
    let empty_value = t.text.is_empty();

    match t.func.as_deref() {
        Some("size") => return eval_numeric(&t.text, f.size, Granularity::Size),
        Some("len") => return eval_numeric(&t.text, f.name.chars().count() as u64, Granularity::Count),
        Some("depth") => return eval_numeric(&t.text, f.depth as u64, Granularity::Count),
        Some("dupe") => {
            if empty_value {
                return dupes
                    .as_ref()
                    .map(|d| d.get(&(f.name.to_lowercase(), f.size)).copied().unwrap_or(0) > 1)
                    .unwrap_or(false);
            }
            return eval_numeric(&t.text, dupes.as_ref().map(|d| d.get(&(f.name.to_lowercase(), f.size)).copied().unwrap_or(0) as u64).unwrap_or(0), Granularity::Count);
        }
        Some("fileindex") => return f.is_file,
        Some("folderindex") => return !f.is_file,
        Some("ext") | Some("extension") => {
            let target = strip_leading_dot(&t.text);
            // `ext:mp3;flac` and the audio:/doc:/... macros are `;` lists.
            if target.contains(';') && !t.mods.plain_tail {
                return target.split(';').any(|part| {
                    let p = strip_leading_dot(part.trim());
                    !p.is_empty() && match_values(&f.extension, p, &t.mods, ctx, MatchMode::Whole)
                });
            }
            return match_values(&f.extension, target, &t.mods, ctx, MatchMode::Whole);
        }
        Some("name") => {
            return match_values(&f.name, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("path") => {
            return match_values(&f.path, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("parent") => {
            return match_values(&f.parent, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("attributes") => return eval_attributes(&t.text, f.attributes),
        // parse_term stores normalized (hyphen-stripped) function names.
        Some("filetimecreated") | Some("datecreated") => return eval_date(&t.text, f.created),
        Some("filetimemodified") | Some("datemodified") => return eval_date(&t.text, f.modified),
        Some("filetimeaccessed") | Some("dateaccessed") => return eval_date(&t.text, f.accessed),
        Some("content") => return eval_content(&t.text, f, &t.mods),
        Some("child") => return eval_child(&t.text, f, ctx),
        Some("empty") => return empty_value_or(f),
        _ => {}
    }

    // Literal text: name by default, full path when `path:` or the default says so.
    let match_path = t.mods.match_path.unwrap_or(ctx.match_path_default);
    let hay = if match_path { &f.path } else { &f.name };
    match_values(hay, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx))
}

fn empty_value_or(f: &FileEntry) -> bool {
    if f.is_file {
        f.size != 0
    } else {
        !f.name.is_empty()
    }
}

fn default_mode(m: &TermMods, ctx: &SearchContext) -> MatchMode {
    if m.whole.unwrap_or(false) {
        MatchMode::Whole
    } else if m.whole_words.unwrap_or(false) {
        MatchMode::WholeWord
    } else if m.prefix.unwrap_or(false) {
        MatchMode::Prefix
    } else if m.suffix.unwrap_or(false) {
        MatchMode::Suffix
    } else if m.start_with.unwrap_or(false) {
        MatchMode::StartWith
    } else if m.end_with.unwrap_or(false) {
        MatchMode::EndWith
    } else if ctx.whole_words_default && m.whole_words.is_none() {
        MatchMode::WholeWord
    } else {
        MatchMode::Substring
    }
}

fn strip_leading_dot(s: &str) -> &str {
    s.strip_prefix('.').unwrap_or(s)
}

/// Apply text-normalization modifiers then match.
fn match_values(
    hay: &str,
    needle: &str,
    mods: &TermMods,
    ctx: &SearchContext,
    mode: MatchMode,
) -> bool {
    if needle.is_empty() {
        return true;
    }

    let case_sensitive = mods.case.unwrap_or(ctx.case_default);
    let use_regex = mods.regex.unwrap_or(ctx.regex_default);
    let use_wildcards = mods.wildcards.unwrap_or(ctx.wildcards_default);

    // Wildcards in the text force a whole-name match unless disabled.
    let has_wild = needle.contains('*') || needle.contains('?');
    let effective = if has_wild && ctx.match_whole_filename_when_wildcards && !mods.whole.unwrap_or(false) {
        MatchMode::Whole
    } else {
        mode
    };

    if use_regex && !mods.plain_tail {
        let pat = if case_sensitive { needle } else { &needle.to_lowercase() };
        let subject = if case_sensitive { hay } else { &hay.to_lowercase() };
        return regex_match(pat, subject);
    }

    if has_wild && !mods.plain_tail {
        return if case_sensitive {
            wildcard_match(hay, needle)
        } else {
            wildcard_match(&hay.to_lowercase(), &needle.to_lowercase())
        };
    }

    let h = normalize_text(hay, mods);
    let n = normalize_text(needle, mods);
    let (h, n) = if case_sensitive { (h, n) } else { (h.to_lowercase(), n.to_lowercase()) };

    match effective {
        MatchMode::Substring => h.contains(&n),
        MatchMode::Whole => h == n,
        MatchMode::Prefix => h.starts_with(&n),
        MatchMode::Suffix => h.ends_with(&n),
        MatchMode::StartWith => h.starts_with(&n),
        MatchMode::EndWith => h.ends_with(&n),
        MatchMode::WholeWord => whole_word_contains(&h, &n),
    }
}

/// Compiling is far slower than matching, and one search tests every entry.
fn regex_match(pattern: &str, subject: &str) -> bool {
    thread_local! {
        static LAST: std::cell::RefCell<(String, Option<Regex>)> = const { std::cell::RefCell::new((String::new(), None)) };
    }
    LAST.with_borrow_mut(|(text, re)| {
        if re.is_none() || text != pattern {
            *re = Regex::new(pattern).ok();
            *text = pattern.to_string();
        }
        re.as_ref().is_some_and(|r| r.is_match(subject))
    })
}

fn normalize_text(s: &str, mods: &TermMods) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if mods.ignore_punctuation && c.is_ascii_punctuation() && !c.is_alphanumeric() {
            continue;
        }
        if mods.ignore_whitespace && c.is_whitespace() {
            continue;
        }
        if mods.diacritics {
            for d in strip_diacritics(c) {
                out.push(d);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Fold accented Latin characters to their ASCII base.
fn strip_diacritics(c: char) -> [char; 2] {
    const FOLD: &[(char, char)] = &[
        ('á', 'a'), ('à', 'a'), ('â', 'a'), ('ä', 'a'), ('ã', 'a'), ('å', 'a'),
        ('é', 'e'), ('è', 'e'), ('ê', 'e'), ('ë', 'e'),
        ('í', 'i'), ('ì', 'i'), ('î', 'i'), ('ï', 'i'),
        ('ó', 'o'), ('ò', 'o'), ('ô', 'o'), ('ö', 'o'), ('õ', 'o'),
        ('ú', 'u'), ('ù', 'u'), ('û', 'u'), ('ü', 'u'),
        ('ñ', 'n'), ('ç', 'c'), ('ý', 'y'), ('ÿ', 'y'),
    ];
    match FOLD.iter().find(|(a, _)| *a == c) {
        Some((_, b)) => [*b, c],
        None => [c, '\0'],
    }
}

fn whole_word_contains(hay: &str, needle: &str) -> bool {
    let h: Vec<char> = hay.chars().collect();
    let n: Vec<char> = needle.chars().collect();
    if n.is_empty() || n.len() > h.len() {
        return n.is_empty();
    }
    'outer: for start in 0..=(h.len() - n.len()) {
        let before_ok = start == 0 || !h[start - 1].is_alphanumeric();
        if !before_ok {
            continue;
        }
        let end = start + n.len();
        let after_ok = end >= h.len() || !h[end].is_alphanumeric();
        if !after_ok {
            continue;
        }
        for (k, &nc) in n.iter().enumerate() {
            if h[start + k] != nc {
                continue 'outer;
            }
        }
        return true;
    }
    false
}

/// Everything wildcards: `*` = zero or more chars (including `\`),
/// `?` = exactly one char (not `\`).
fn wildcard_match(hay: &str, pat: &str) -> bool {
    let h: Vec<char> = hay.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    let mut hi = 0usize;
    let mut pi = 0usize;
    let mut star: Option<usize> = None;
    let mut star_h = 0usize;

    loop {
        if pi == p.len() && (hi == h.len() || p.last() == Some(&'*')) {
            return true;
        }
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            star_h = hi;
            pi += 1;
            continue;
        }
        if pi < p.len() && hi < h.len() {
            let pc = p[pi];
            let hc = h[hi];
            if pc == '?' {
                if hc != '\\' {
                    hi += 1;
                    pi += 1;
                    continue;
                }
            } else if pc == hc {
                hi += 1;
                pi += 1;
                continue;
            }
        }
        if let Some(s) = star {
            if star_h >= h.len() {
                return false;
            }
            star_h += 1;
            hi = star_h;
            pi = s + 1;
            continue;
        }
        return false;
    }
}

// ------------------------------------------------------------------ numbers

#[derive(Clone, Copy, PartialEq)]
enum Granularity {
    /// `size:1kb` means 1024..2047 (round down to the unit).
    Size,
    /// `len:5` / `depth:3` mean exact.
    Count,
}

fn eval_numeric(spec: &str, value: u64, gran: Granularity) -> bool {
    let s = spec.trim();
    if s.is_empty() {
        return value != 0;
    }

    // Range: `a..b` or `a-b`.
    if let Some((a, b)) = split_range(s) {
        if let (Some(lo), Some(hi)) = (parse_number(&a), parse_number(&b)) {
            return value >= lo && value <= hi;
        }
        return false;
    }

    // Comparison operators, longest first so `<=` beats `<`.
    for op in ["<=", ">=", "==", "!=", "=", "<", ">"] {
        if let Some(rest) = s.strip_prefix(op) {
            if let Some(v) = parse_number(rest) {
                return match op {
                    "<=" => value <= v,
                    ">=" => value >= v,
                    "==" | "=" => value == v,
                    "!=" => value != v,
                    "<" => value < v,
                    ">" => value > v,
                    _ => false,
                };
            }
        }
    }

    // `!value` — not equal with granularity.
    if let Some(rest) = s.strip_prefix('!') {
        if let Some((v, mult)) = parse_number_with_unit(rest) {
            return !in_granularity(value, v, mult, gran);
        }
    }

    // Plain value: granularity window (size:1kb => 1024..2047).
    if let Some((v, mult)) = parse_number_with_unit(s) {
        return in_granularity(value, v, mult, gran);
    }

    false
}

fn in_granularity(value: u64, v: u64, mult: u64, gran: Granularity) -> bool {
    match gran {
        Granularity::Count => value == v,
        Granularity::Size => {
            if mult > 1 {
                // Everything rounds down to the unit: size:1kb == 1024..2047.
                value / mult == v / mult
            } else {
                value == v
            }
        }
    }
}

fn split_range(s: &str) -> Option<(String, String)> {
    if let Some(i) = s.find("..") {
        return Some((s[..i].to_string(), s[i + 2..].to_string()));
    }
    if let Some(i) = s.rfind('-') {
        let (a, b) = (&s[..i], &s[i + 1..]);
        if !a.is_empty()
            && !b.is_empty()
            && !a.starts_with('<')
            && !a.starts_with('>')
            && !a.starts_with('!')
            && !a.starts_with('=')
        {
            return Some((a.to_string(), b.to_string()));
        }
    }
    None
}

/// Parse `1kb`, `1.5mb`, `0x10`, `1024`. Returns (value, unit_multiplier).
fn parse_number_with_unit(s: &str) -> Option<(u64, u64)> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x") {
        return u64::from_str_radix(hex, 16).ok().map(|v| (v, 1));
    }
    const SUFFIXES: [(&str, u64); 6] = [
        ("kb", 1024),
        ("mb", 1024 * 1024),
        ("gb", 1024 * 1024 * 1024),
        ("tb", 1024u64.pow(4)),
        ("pb", 1024u64.pow(5)),
        ("k", 1024),
    ];
    for (suf, mult) in SUFFIXES {
        if let Some(num) = s.strip_suffix(suf) {
            if num.is_empty() {
                continue;
            }
            if let Ok(f) = num.trim().parse::<f64>() {
                return Some(((f * mult as f64) as u64, mult));
            }
        }
    }
    s.parse::<u64>().ok().map(|v| (v, 1))
}

fn parse_number(s: &str) -> Option<u64> {
    parse_number_with_unit(s).map(|(v, _)| v)
}

// ------------------------------------------------------------------ attributes

const ATTR_BITS: &[(char, u32)] = &[
    ('A', 0x0000_0020), // Archive
    ('C', 0x0000_0800), // Compressed
    ('D', 0x0000_0010), // Directory
    ('E', 0x0000_4000), // Encrypted
    ('H', 0x0000_0002), // Hidden
    ('I', 0x0000_2000), // Not content indexed
    ('L', 0x0000_0400), // Reparse point
    ('N', 0x0000_0080), // Normal
    ('M', 0x0000_1000), // Recall on data access (offline-ish)
    ('O', 0x0000_1000), // Offline
    ('P', 0x0040_0000), // Pinned
    ('R', 0x0000_0001), // Read-only
    ('S', 0x0000_0004), // System
    ('T', 0x0000_0100), // Temporary
    ('U', 0x0020_0000), // Unpinned
    ('V', 0x0200_0000), // Integrity stream
    ('X', 0x0400_0000), // No scrub data
];

fn eval_attributes(spec: &str, attrs: u32) -> bool {
    let s = spec.trim();
    if s.is_empty() {
        return attrs != 0;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return match u32::from_str_radix(hex, 16) {
            Ok(v) => attrs & v == v,
            Err(_) => false,
        };
    }
    if let Ok(v) = s.parse::<u32>() {
        return attrs & v == v;
    }
    // Letters: every listed attribute must be present.
    for c in s.chars() {
        let up = c.to_ascii_uppercase();
        match ATTR_BITS.iter().find(|(l, _)| *l == up) {
            Some((_, bit)) => {
                if attrs & *bit != *bit {
                    return false;
                }
            }
            None => return false,
        }
    }
    true
}

// ------------------------------------------------------------------ dates

fn eval_date(spec: &str, filetime_secs: u64) -> bool {
    let s = spec.trim();
    if s.is_empty() {
        return filetime_secs != 0;
    }
    let now = now_unix();

    for op in ["<=", ">=", "==", "!=", "=", "<", ">"] {
        if let Some(rest) = s.strip_prefix(op) {
            if let Some(ts) = parse_date_value(rest, now) {
                return match op {
                    "<=" => filetime_secs <= ts,
                    ">=" => filetime_secs >= ts,
                    "==" | "=" => filetime_secs == ts,
                    "!=" => filetime_secs != ts,
                    "<" => filetime_secs < ts,
                    ">" => filetime_secs > ts,
                    _ => false,
                };
            }
        }
    }

    // Date range: `20200517..20200518` — inclusive of the whole end day.
    if let Some((a, b)) = split_range(s) {
        if let (Some(lo), Some(hi)) = (parse_date_value(&a, now), parse_date_value(&b, now)) {
            return filetime_secs >= lo && filetime_secs < hi + 86400;
        }
        // Duration range: `1day..2days` = modified between 1 and 2 days ago.
        if let (Some(d1), Some(d2)) = (parse_duration(&a), parse_duration(&b)) {
            return filetime_secs >= now.saturating_sub(d2)
                && filetime_secs <= now.saturating_sub(d1);
        }
    }

    if let Some(dur) = parse_duration(s) {
        return filetime_secs >= now.saturating_sub(dur);
    }

    match s.to_lowercase().as_str() {
        "today" => return filetime_secs >= day_start(now),
        "yesterday" => {
            let t = day_start(now);
            return filetime_secs >= t - 86400 && filetime_secs < t;
        }
        "mtd" => return filetime_secs >= month_start(now),
        "ytd" => return filetime_secs >= year_start(now),
        "qtd" => return filetime_secs >= quarter_start(now),
        "unknown" => return filetime_secs == 0,
        _ => {}
    }

    let lower = s.to_lowercase();
    if let Some(range) = month_range(&lower, now) {
        return filetime_secs >= range.0 && filetime_secs < range.1;
    }
    if let Some(range) = weekday_range(&lower, now) {
        return filetime_secs >= range.0 && filetime_secs < range.1;
    }

    if let Some(ts) = parse_date_value(s, now) {
        // A bare date matches that whole day.
        return filetime_secs >= ts && filetime_secs < ts + 86400;
    }

    false
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn day_start(ts: u64) -> u64 {
    ts - (ts % 86400)
}

fn is_leap(y: u64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: u64, m: u64) -> u64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Days from 1970-01-01 to a given Y/M/D.
fn days_from_epoch(y: u64, m: u64, d: u64) -> Option<u64> {
    if m == 0 || m > 12 || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let mut days = 0i64;
    let mut yr = 1970i64;
    while yr < y as i64 {
        days += if is_leap(yr as u64) { 366 } else { 365 };
        yr += 1;
    }
    let mut mo = 1u64;
    while mo < m {
        days += days_in_month(y, mo) as i64;
        mo += 1;
    }
    days += (d - 1) as i64;
    if days < 0 {
        None
    } else {
        Some(days as u64)
    }
}

fn ymd_to_unix(y: u64, m: u64, d: u64) -> Option<u64> {
    days_from_epoch(y, m, d).map(|days| days * 86400)
}

fn year_start(now: u64) -> u64 {
    let (y, _, _) = civil_from_days((now / 86400) as i64);
    ymd_to_unix(y, 1, 1).unwrap_or(0)
}

fn month_start(now: u64) -> u64 {
    let (y, m, _) = civil_from_days((now / 86400) as i64);
    ymd_to_unix(y, m, 1).unwrap_or(0)
}

fn quarter_start(now: u64) -> u64 {
    let (y, m, _) = civil_from_days((now / 86400) as i64);
    let qm = ((m - 1) / 3) * 3 + 1;
    ymd_to_unix(y, qm, 1).unwrap_or(0)
}

/// Howard Hinnant's civil_from_days: days since 1970-01-01 -> (y, m, d).
fn civil_from_days(z: i64) -> (u64, u64, u64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { (y + 1) as u64 } else { y as u64 }, m, d)
}

/// Days since epoch -> weekday index (0 = Sunday).
fn weekday_from_days(z: i64) -> u64 {
    let z = z + 719_468;
    ((z + 79 * ((z >= 0) as i64)) % 7) as u64
}

const MONTHS: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august",
    "september", "october", "november", "december",
];

const WEEKDAYS: [&str; 7] = [
    "sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday",
];

fn month_range(lower: &str, now: u64) -> Option<(u64, u64)> {
    let (cy, _, _) = civil_from_days((now / 86400) as i64);
    for (i, name) in MONTHS.iter().enumerate() {
        if lower == *name || lower == &name[..3] {
            let start = ymd_to_unix(cy, (i + 1) as u64, 1)?;
            let end = ymd_to_unix(cy, (i + 1) as u64 + 1, 1)
                .or_else(|| ymd_to_unix(cy + 1, 1, 1))?;
            return Some((start, end));
        }
    }
    None
}

fn weekday_range(lower: &str, now: u64) -> Option<(u64, u64)> {
    for (i, name) in WEEKDAYS.iter().enumerate() {
        if lower == *name || lower == &name[..3] {
            let today_days = (now / 86400) as i64;
            let today_wd = weekday_from_days(today_days);
            // Most recent occurrence of that weekday (inclusive of today).
            let back = (today_wd as i64 - i as i64).rem_euclid(7);
            let start_days = today_days - back;
            let start = ymd_to_unix_from_days(start_days)?;
            return Some((start, start + 7 * 86400));
        }
    }
    None
}

fn ymd_to_unix_from_days(days: i64) -> Option<u64> {
    if days < 0 {
        None
    } else {
        Some(days as u64 * 86400)
    }
}

/// Relative duration: `2days`, `3months`, `4hours`, `1hour2mins5secs`.
fn parse_duration(s: &str) -> Option<u64> {
    let s = s.to_lowercase();
    if s.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut matched_any = false;
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            i += 1;
            continue;
        }
        if num.is_empty() {
            return None;
        }
        let rest: String = bytes[i..].iter().collect();
        let unit_secs = match unit_seconds(&rest) {
            Some(u) => u,
            None => return None,
        };
        let v: f64 = num.parse().ok()?;
        total += (v * unit_secs as f64) as u64;
        matched_any = true;
        num.clear();
        i += unit_len(&rest);
    }
    if !num.is_empty() {
        return None;
    }
    if matched_any {
        Some(total)
    } else {
        None
    }
}

fn unit_seconds(rest: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 14] = [
        ("years", 365 * 86400),
        ("year", 365 * 86400),
        ("months", 30 * 86400),
        ("month", 30 * 86400),
        ("weeks", 7 * 86400),
        ("week", 7 * 86400),
        ("days", 86400),
        ("day", 86400),
        ("hours", 3600),
        ("hour", 3600),
        ("h", 3600),
        ("minutes", 60),
        ("minute", 60),
        ("mins", 60),
    ];
    for (name, secs) in UNITS {
        if rest.starts_with(name) {
            return Some(secs);
        }
    }
    if rest.starts_with("min") {
        return Some(60);
    }
    if rest.starts_with("seconds") || rest.starts_with("second") || rest.starts_with("secs") || rest.starts_with("sec") || rest.starts_with('s') {
        return Some(1);
    }
    None
}

fn unit_len(rest: &str) -> usize {
    const UNITS: [&str; 14] = [
        "years", "year", "months", "month", "weeks", "week", "days", "day",
        "hours", "hour", "h", "minutes", "minute", "mins",
    ];
    for u in UNITS {
        if rest.starts_with(u) {
            return u.len();
        }
    }
    if rest.starts_with("min") {
        return 3;
    }
    if rest.starts_with("seconds") {
        return 7;
    }
    if rest.starts_with("second") {
        return 6;
    }
    if rest.starts_with("secs") {
        return 4;
    }
    if rest.starts_with("sec") {
        return 3;
    }
    1
}

/// Parse Everything's date syntax into unix seconds.
fn parse_date_value(s: &str, now: u64) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }

    // FILETIME hex or decimal (9+ digits).
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).ok().map(|ft| ft / 10_000_000);
    }
    if s.len() >= 9 && s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<u64>().ok().map(|ft| ft / 10_000_000);
    }

    // Excel serial date 10000..99999.
    if let Ok(n) = s.parse::<f64>() {
        if (10_000.0..=99_999.0).contains(&n) {
            let days = n as u64;
            let base = ymd_to_unix(1899, 12, 30)?;
            return Some(base + days * 86400);
        }
    }

    // ISO 8601 basic: YYYYMMDD[Thh[mm[ss]]]
    let (date_part, time_part) = match s.find(['T', 't']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };

    if date_part.len() == 8 && date_part.chars().all(|c| c.is_ascii_digit()) {
        let y: u64 = date_part[..4].parse().ok()?;
        let m: u64 = date_part[4..6].parse().ok()?;
        let d: u64 = date_part[6..8].parse().ok()?;
        let mut ts = ymd_to_unix(y, m, d)?;
        if let Some(t) = time_part {
            ts += parse_time(t)?;
        }
        return Some(ts);
    }

    // YYMMDD
    if date_part.len() == 6 && date_part.chars().all(|c| c.is_ascii_digit()) {
        let cy = civil_from_days((now / 86400) as i64).0;
        let century = (cy / 100) * 100;
        let y: u64 = date_part[..2].parse().ok()?;
        let m: u64 = date_part[2..4].parse().ok()?;
        let d: u64 = date_part[4..6].parse().ok()?;
        let year = if y <= (cy % 100) { century + y } else { century - 100 + y };
        return ymd_to_unix(year, m, d);
    }

    // Slash or dash separated.
    let parts: Vec<&str> = date_part.split(['-', '/']).collect();
    match parts.len() {
        3 => {
            let (y, m, d) = if parts[0].len() == 4 {
                (parts[0], parts[1], parts[2])
            } else {
                // Regional: DD/MM/YYYY or MM/DD/YYYY. Default to DD/MM/YYYY.
                (parts[2], parts[1], parts[0])
            };
            if y.len() != 4 || m.is_empty() || d.is_empty() {
                return None;
            }
            let y: u64 = y.parse().ok()?;
            let m: u64 = m.parse().ok()?;
            let d: u64 = d.parse().ok()?;
            let mut ts = ymd_to_unix(y, m, d)?;
            if let Some(t) = time_part {
                ts += parse_time(t)?;
            }
            Some(ts)
        }
        2 => {
            // MM/YYYY or YYYY/MM
            let (y, m) = if parts[0].len() == 4 {
                (parts[0], parts[1])
            } else {
                (parts[1], parts[0])
            };
            if y.len() != 4 || m.is_empty() {
                return None;
            }
            ymd_to_unix(y.parse().ok()?, m.parse().ok()?, 1)
        }
        1 => {
            // YYYY or YY
            if date_part.len() == 4 && date_part.chars().all(|c| c.is_ascii_digit()) {
                ymd_to_unix(date_part.parse().ok()?, 1, 1)
            } else if date_part.len() == 2 && date_part.chars().all(|c| c.is_ascii_digit()) {
                let cy = civil_from_days((now / 86400) as i64).0;
                let century = (cy / 100) * 100;
                let y: u64 = date_part.parse().ok()?;
                let year = if y <= (cy % 100) { century + y } else { century - 100 + y };
                ymd_to_unix(year, 1, 1)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_time(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.is_empty() {
        return None;
    }
    let h: u64 = parts[0].parse().ok()?;
    let m: u64 = if parts.len() > 1 { parts[1].parse().ok()? } else { 0 };
    let sec: u64 = if parts.len() > 2 { parts[2].parse().ok()? } else { 0 };
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

// ------------------------------------------------------------------ content

fn eval_content(spec: &str, f: &FileEntry, mods: &TermMods) -> bool {
    if !f.is_file {
        return false;
    }
    let Ok(data) = std::fs::read(&f.path) else {
        return false;
    };
    let case_sensitive = mods.case.unwrap_or(false);
    if case_sensitive {
        return data.windows(spec.len()).any(|w| w == spec.as_bytes());
    }
    let hay: Vec<u8> = data.iter().map(|b| b.to_ascii_lowercase()).collect();
    let needle = spec.to_lowercase();
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// `child:` looks at whether a folder contains a matching descendant.
fn eval_child(spec: &str, f: &FileEntry, ctx: &SearchContext) -> bool {
    if f.is_file {
        return false;
    }
    let prefix = format!("{}\\", f.path);
    let Ok(entries) = std::fs::read_dir(&f.path) else {
        return false;
    };
    let ctx2 = SearchContext {
        match_path_default: false,
        ..SearchContext::default()
    };
    let _ = ctx;
    for e in entries.flatten() {
        let p = e.path().to_string_lossy().to_lowercase();
        if !p.starts_with(&prefix.to_lowercase()) {
            continue;
        }
        if p.contains(&spec.to_lowercase()) {
            return true;
        }
    }
    let _ = ctx2;
    false
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::parent_of;

    fn fe(name: &str, path: &str, ext: &str, size: u64, is_file: bool) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            name: name.to_string(),
            extension: ext.to_string(),
            size,
            created: 0,
            modified: 0,
            accessed: 0,
            attributes: 0x20,
            is_file,
            depth: path.split('\\').count() as u32,
            parent: parent_of(path),
        }
    }

    fn run(q: &str, files: &[FileEntry]) -> usize {
        let ctx = SearchContext::default();
        search(q, files, &ctx, 1000).unwrap().len()
    }

    #[test]
    fn substring_is_default() {
        let f = fe("invoice.pdf", "C:\\docs\\invoice.pdf", "pdf", 100, true);
        assert_eq!(run("inv", &[f.clone()]), 1);
        assert_eq!(run("voice", &[f.clone()]), 1);
        assert_eq!(run("xyz", &[f.clone()]), 0);
    }

    #[test]
    fn case_modifier_toggles_sensitivity() {
        let f = fe("README.md", "C:\\README.md", "md", 10, true);
        assert_eq!(run("case:README", &[f.clone()]), 1);
        assert_eq!(run("case:readme", &[f.clone()]), 0);
        assert_eq!(run("readme", &[f.clone()]), 1);
    }

    #[test]
    fn and_or_not_and_groups() {
        let a = fe("apple.txt", "C:\\apple.txt", "txt", 1, true);
        let b = fe("banana.txt", "C:\\banana.txt", "txt", 1, true);
        // OR binds tighter than AND by default.
        assert_eq!(run("apple banana", &[a.clone(), b.clone()]), 0);
        assert_eq!(run("apple | banana", &[a.clone(), b.clone()]), 2);
        assert_eq!(run("!apple", &[a.clone(), b.clone()]), 1);
        assert_eq!(run("<apple banana> | txt", &[a, b]), 2);
    }

    #[test]
    fn angle_group_changes_precedence() {
        let a = fe("apple.txt", "C:\\apple.txt", "txt", 1, true);
        let b = fe("banana.txt", "C:\\banana.txt", "txt", 1, true);
        let c = fe("cherry.txt", "C:\\cherry.txt", "txt", 1, true);
        // Default: OR binds tighter than AND (space).
        // apple | banana cherry  ->  apple OR (banana AND cherry) = apple only
        assert_eq!(run("apple | banana cherry", &[a.clone(), b.clone(), c.clone()]), 1);
        // Group forces AND inside: (apple OR banana) AND cherry = nothing.
        assert_eq!(run("<apple | banana> cherry", &[a.clone(), b.clone(), c.clone()]), 0);
        // Inside a group, space is AND: <apple banana> needs both = nothing.
        assert_eq!(run("<apple banana> | cherry", &[a.clone(), b.clone(), c.clone()]), 1);
    }

    #[test]
    fn ext_function_strips_dot() {
        let f = fe("x.PDF", "C:\\x.PDF", "pdf", 1, true);
        assert_eq!(run("ext:pdf", &[f.clone()]), 1);
        assert_eq!(run("ext:.pdf", &[f.clone()]), 1);
        assert_eq!(run("ext:doc", &[f.clone()]), 0);
    }

    #[test]
    fn size_operators_and_granularity() {
        let f = fe("big.bin", "C:\\big.bin", "bin", 5 * 1024 * 1024, true);
        assert_eq!(run("size:>1mb", &[f.clone()]), 1);
        assert_eq!(run("size:<1mb", &[f.clone()]), 0);
        // size:1kb means 1024..2047
        let k = fe("k.bin", "C:\\k.bin", "bin", 1500, true);
        assert_eq!(run("size:1kb", &[k.clone()]), 1);
        assert_eq!(run("size:1kb", &[f.clone()]), 0);
        assert_eq!(run("size:=5mb", &[f.clone()]), 1);
        assert_eq!(run("size:4mb..6mb", &[f.clone()]), 1);
        assert_eq!(run("size:4mb-6mb", &[f.clone()]), 1);
        assert_eq!(run("size:>=5mb", &[f.clone()]), 1);
        assert_eq!(run("size:!=5mb", &[f.clone()]), 0);
        assert_eq!(run("size:!5mb", &[f.clone()]), 0);
    }

    #[test]
    fn wildcards_match_whole_name() {
        let f = fe("report.final.pdf", "C:\\report.final.pdf", "pdf", 1, true);
        assert_eq!(run("*.pdf", &[f.clone()]), 1);
        assert_eq!(run("report*", &[f.clone()]), 1);
        assert_eq!(run("rep?rt", &[f.clone()]), 0); // anchored at the end too
        assert_eq!(run("rep?rt*", &[f.clone()]), 1);
        assert_eq!(run("*.pd", &[f.clone()]), 0);
        assert_eq!(run("*.rs", &[fe("a.rs.rs", "C:\\a.rs.rs", "rs", 1, true)]), 1);
        assert_eq!(run("re?t", &[f.clone()]), 0); // r-e-?-t cannot match "report..."
        assert_eq!(run("*.doc", &[f.clone()]), 0);
        // ? must not match a backslash
        let p = fe("a\\b.txt", "C:\\a\\b.txt", "txt", 1, true);
        assert_eq!(run("a?b.txt", &[p.clone()]), 0);
    }

    #[test]
    fn path_function_vs_name_default() {
        let f = fe("media.txt", "C:\\windows\\media\\media.txt", "txt", 1, true);
        assert_eq!(run("windows", &[f.clone()]), 0); // name doesn't contain it
        assert_eq!(run("path:windows", &[f.clone()]), 1);
        assert_eq!(run("name:media", &[f.clone()]), 1);
        assert_eq!(run("parent:media", &[f.clone()]), 1);
    }

    #[test]
    fn file_folder_filters() {
        let d = fe("docs", "C:\\docs", "", 0, false);
        let f = fe("docs.txt", "C:\\docs.txt", "txt", 1, true);
        assert_eq!(run("file:docs", &[d.clone(), f.clone()]), 1);
        assert_eq!(run("folder:docs", &[d.clone(), f.clone()]), 1);
        assert_eq!(run("nofile:docs", &[d.clone(), f.clone()]), 1);
    }

    #[test]
    fn whole_words_and_prefix_suffix() {
        let f = fe("report2024.txt", "C:\\report2024.txt", "txt", 1, true);
        // "2024" is glued to "report" by a letter -> not a whole word.
        assert_eq!(run("wholewords:2024", &[f.clone()]), 0);
        // A hyphen-delimited number IS a whole word.
        let g = fe("report-2024.txt", "C:\\report-2024.txt", "txt", 1, true);
        assert_eq!(run("wholewords:2024", &[g.clone()]), 1);
        assert_eq!(run("report", &[f.clone()]), 1);
        assert_eq!(run("prefix:report", &[f.clone()]), 1);
        assert_eq!(run("suffix:txt", &[f.clone()]), 1);
        assert_eq!(run("whole:report2024.txt", &[f.clone()]), 1);
        assert_eq!(run("whole:report", &[f.clone()]), 0);
    }

    #[test]
    fn regex_modifier() {
        let f = fe("test123.txt", "C:\\test123.txt", "txt", 1, true);
        assert_eq!(run("regex:^test\\d+\\.txt$", &[f.clone()]), 1);
        assert_eq!(run("regex:^prod", &[f.clone()]), 0);
        // regex*: makes the rest plain text
        assert_eq!(run("regex*:^test", &[f.clone()]), 0);
    }

    #[test]
    fn attributes_modifier() {
        let mut f = fe("ro.txt", "C:\\ro.txt", "txt", 1, true);
        f.attributes = 0x21; // archive + readonly
        assert_eq!(run("attributes:r", &[f.clone()]), 1);
        assert_eq!(run("attributes:h", &[f.clone()]), 0);
        assert_eq!(run("attributes:0x21", &[f.clone()]), 1);
    }

    #[test]
    fn date_today_and_relative() {
        let now = now_unix();
        let mut f = fe("new.txt", "C:\\new.txt", "txt", 1, true);
        f.modified = now - 60; // 1 minute ago; never crosses midnight
        assert_eq!(run("datemodified:today", &[f.clone()]), 1);
        assert_eq!(run("datemodified:yesterday", &[f.clone()]), 0);
        assert_eq!(run("datemodified:1hours", &[f.clone()]), 1);
        // Duration = "within the last X": a 1-minute-old file is inside 2h.
        assert_eq!(run("datemodified:2hours", &[f.clone()]), 1);
        let mut g = fe("old.txt", "C:\\old.txt", "txt", 1, true);
        g.modified = now - 3 * 3600; // 3 hours old -> outside 2h
        assert_eq!(run("datemodified:2hours", &[g.clone()]), 0);
    }

    #[test]
    fn date_iso_and_ranges() {
        let mut f = fe("old.txt", "C:\\old.txt", "txt", 1, true);
        f.modified = ymd_to_unix(2020, 5, 17).unwrap();
        assert_eq!(run("datemodified:2020/05/17", &[f.clone()]), 1);
        assert_eq!(run("datemodified:20200517", &[f.clone()]), 1);
        assert_eq!(run("datemodified:20200517..20200518", &[f.clone()]), 1);
        assert_eq!(run("datemodified:>2020/01/01", &[f.clone()]), 1);
    }

    #[test]
    fn entity_decoding() {
        assert_eq!(decode_entities("a&sp b").unwrap(), "a  b");
        assert_eq!(decode_entities("&vert").unwrap(), "|");
        assert_eq!(decode_entities("&#65;").unwrap(), "A");
        assert_eq!(decode_entities("&#x41;").unwrap(), "A");
        assert_eq!(decode_entities("100&excl").unwrap(), "100!");
        assert!(decode_entities("&bogus").is_ok()); // bare & stays literal
    }

    #[test]
    fn quoted_plain_text() {
        let f = fe("a b.txt", "C:\\a b.txt", "txt", 1, true);
        // Quoted: single term, no AND splitting.
        assert_eq!(run("\"a b\"", &[f.clone()]), 1);
        assert_eq!(run("a b", &[f.clone()]), 1); // both match anyway
        let g = fe("x.txt", "C:\\x.txt", "txt", 1, true);
        assert_eq!(run("\"a b\"", &[g.clone()]), 0);
    }

    #[test]
    fn macro_filters() {
        let mp3 = fe("song.mp3", "C:\\song.mp3", "mp3", 1, true);
        let txt = fe("note.txt", "C:\\note.txt", "txt", 1, true);
        let ctx = SearchContext::default();
        let r = search("audio:", &[mp3.clone(), txt.clone()], &ctx, 100).unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn dupe_function() {
        let a = fe("same.txt", "C:\\1\\same.txt", "txt", 100, true);
        let b = fe("same.txt", "C:\\2\\same.txt", "txt", 100, true);
        let c = fe("lonely.txt", "C:\\3\\lonely.txt", "txt", 100, true);
        let ctx = SearchContext::default();
        let r = search("dupe:", &[a.clone(), b.clone(), c.clone()], &ctx, 100).unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn len_and_depth() {
        let f = fe("abc.txt", "C:\\abc.txt", "txt", 1, true);
        assert_eq!(run("len:7", &[f.clone()]), 1);
        assert_eq!(run("len:8", &[f.clone()]), 0);
        assert_eq!(run("depth:2", &[f.clone()]), 1);
    }

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_duration("1hour"), Some(3600));
        assert_eq!(parse_duration("2days"), Some(2 * 86400));
        assert_eq!(parse_duration("1hour30minutes"), Some(5400));
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration("5"), None); // no unit
    }

    #[test]
    fn calendar_math_matches_known_dates() {
        // 2024-02-29 exists (leap), 2023-02-29 does not.
        assert!(ymd_to_unix(2024, 2, 29).is_some());
        assert!(ymd_to_unix(2023, 2, 29).is_none());
        // 1970-01-01 -> epoch 0
        assert_eq!(ymd_to_unix(1970, 1, 1), Some(0));
        // 2026-01-01 -> 1767225600
        assert_eq!(ymd_to_unix(2026, 1, 1), Some(1_767_225_600));
        // round trip
        let (y, m, d) = civil_from_days(1767225600i64 / 86400);
        assert_eq!((y, m, d), (2026, 1, 1));
    }

    #[test]
    fn wildcard_star_crosses_backslash() {
        let f = fe("final.txt", "C:\\a\\b\\final.txt", "txt", 1, true);
        assert_eq!(run("*final.txt", &[f.clone()]), 1);
        // Plain search matches the name; the star must cross '\' in the path.
        assert_eq!(run("path:*a*final.txt", &[f.clone()]), 1);
        assert_eq!(run("a*final.txt", &[f.clone()]), 0); // name has no 'a'
    }

    #[test]
    fn size_range_and_hex() {
        let f = fe("f.bin", "C:\\f.bin", "bin", 4096, true);
        assert_eq!(run("size:0x1000", &[f.clone()]), 1);
        // 4096 rounds down to 4kb -> size:4kb matches (4096..5119).
        assert_eq!(run("size:4kb", &[f.clone()]), 1);
        // Range 1kb..2kb = 1024..2048: 4096 is outside, 1500 is inside.
        assert_eq!(run("size:1kb..2kb", &[f.clone()]), 0);
        let g = fe("g.bin", "C:\\g.bin", "bin", 1500, true);
        assert_eq!(run("size:1kb..2kb", &[g.clone()]), 1);
    }

    #[test]
    fn wildcards_follow_the_case_option() {
        let files = [fe("Read.TXT", "F:\\Read.TXT", "txt", 1, true)];
        assert_eq!(run("*.txt", &files), 1);
        let ctx = SearchContext { case_default: true, ..Default::default() };
        assert_eq!(search("*.txt", &files, &ctx, 10).unwrap().len(), 0);
        assert_eq!(search("*.TXT", &files, &ctx, 10).unwrap().len(), 1);
    }

    #[test]
    fn whole_word_default_skips_short_names() {
        let files = [fe("ab", "F:\\ab", "", 1, true), fe("long name", "F:\\long name", "", 1, true)];
        let ctx = SearchContext { whole_words_default: true, ..Default::default() };
        assert_eq!(search("name", &files, &ctx, 10).unwrap(), [1]);
        assert!(search("nam", &files, &ctx, 10).unwrap().is_empty());
    }
}
