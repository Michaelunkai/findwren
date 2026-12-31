//! Search syntax, compatible with voidtools Everything: tokenizer, parser, evaluator.
//!
//! Grammar (Everything 1.5):
//!   query   := or_expr+                       // whitespace = AND
//!   or_expr := unary ( '|' unary )*           // binds tighter than AND
//!   unary   := '!' unary | '<' query '>' | term
//!   term    := [mods] [function ':'] value
//!
//! Modifiers may be negated with `no-`, hyphens are optional, and a `*` suffix
//! (`regex*:`, `content*:`) makes the rest of the term plain text.
//! Functions accept comparison operators, ranges, lists (`;`), sub-expressions
//! (`content:<a b>`) and `$property:` substitution.

use crate::dates::{self, Span};
use crate::index::FileEntry;
use anyhow::{Result, anyhow};
use regex::Regex;
use std::borrow::Borrow;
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

/// `|` always separates; `<` and `!` count where a term starts, `>` closes an
/// open group. After a colon they compare: `size:>1mb`, `<size:<1kb | foo>`.
fn is_op_pos(chars: &[char], i: usize) -> bool {
    let before = i.checked_sub(1).map(|i| chars[i]);
    let starts = before.is_none_or(|c| c.is_whitespace() || matches!(c, '<' | '|' | '!'));
    match chars[i] {
        '|' => true,
        '<' | '!' => starts && !after_colon(chars, i),
        '>' => {
            let ends = chars.get(i + 1).is_none_or(|c| c.is_whitespace() || matches!(c, '>' | '|'));
            starts && !after_colon(chars, i) || before != Some(':') && (ends || inside_group(chars, i))
        }
        _ => false,
    }
}

/// `size:<` and `size:!`: the operator belongs to the function before it.
fn after_colon(chars: &[char], i: usize) -> bool {
    chars[..i].iter().rev().find(|c| !matches!(c, '<' | '>' | '!' | '=')) == Some(&':') && !chars[..i].last().is_none_or(|c| c.is_whitespace())
}

fn inside_group(chars: &[char], i: usize) -> bool {
    let mut depth = 0i32;
    for k in 0..i {
        match chars[k] {
            '<' if k == 0 || (chars[k - 1] != ':' && !after_colon(chars, k)) => depth += 1,
            '>' if depth > 0 && chars[k - 1] != ':' => depth -= 1,
            _ => {}
        }
    }
    depth > 0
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
    /// `?modifier:` state carried across terms.
    global: TermMods,
}

impl Parser {
    /// Terms side by side must all match; `|` binds tighter than the space:
    /// `a b | c` means `a` and one of `b`, `c`.
    fn parse(&mut self) -> Result<Node> {
        let mut terms = Vec::new();
        while !self.at_end() && !self.peek_is(Tok::RAngle) {
            terms.push(self.or_expr()?);
        }
        match terms.len() {
            0 => Err(anyhow!("Empty search term")),
            1 => Ok(terms.pop().unwrap()),
            _ => Ok(Node::And(terms)),
        }
    }

    fn or_expr(&mut self) -> Result<Node> {
        let mut alts = vec![self.unary()?];
        while self.peek_is(Tok::Or) {
            self.pos += 1;
            alts.push(self.unary()?);
        }
        Ok(if alts.len() == 1 { alts.pop().unwrap() } else { Node::Or(alts) })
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
                    let inner = self.parse()?;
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
            let inner = self.parse()?;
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
        let norm = alias(norm.trim_start_matches('?')).to_string();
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
        let norm = alias(norm.trim_start_matches('?')).to_string();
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

    // `file:` or `folder:` alone means every file or folder.
    if text.is_empty() && func.is_none() && !(mods.file_only || mods.folder_only) {
        return Err(anyhow!("Empty search term"));
    }

    Ok(Node::Term(TermSpec {
        text: text.to_string(),
        func,
        mods,
        quoted,
    }))
}

/// Short and older names of functions and modifiers.
fn alias(name: &str) -> &str {
    match name {
        "dm" => "datemodified",
        "dc" => "datecreated",
        "da" => "dateaccessed",
        "attrib" => "attributes",
        "infolder" | "nosubfolders" => "parent",
        "parents" => "depth",
        "ww" | "wholeword" => "wholewords",
        "noww" | "nowholeword" => "nowholewords",
        "wfn" | "wholefilename" | "exact" => "whole",
        "nowfn" | "nowholefilename" => "nowhole",
        "startswith" => "startwith",
        "endswith" => "endwith",
        "files" => "file",
        "folders" => "folder",
        _ => name,
    }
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

/// The type filters of Everything 1.4.
const DEFAULT_FILTERS: [(&str, &str); 7] = [
    ("audio", "aac;ac3;aif;aifc;aiff;au;cda;dts;fla;flac;it;m1a;m2a;m3u;m4a;mid;midi;mka;mod;mp2;mp3;mpa;ogg;opus;ra;rmi;snd;spc;umx;voc;wav;wma;xm"),
    ("zip", "7z;ace;arj;bz2;cab;gz;gzip;jar;r00;r01;r02;r03;r04;r05;r06;r07;r08;r09;r10;r11;r12;r13;r14;r15;r16;r17;r18;r19;r20;r21;r22;r23;r24;r25;r26;r27;r28;r29;rar;tar;tgz;z;zip"),
    ("doc", "c;chm;cpp;csv;cxx;doc;docm;docx;dot;dotm;dotx;h;hpp;htm;html;hxx;ini;java;lua;mht;mhtml;odt;pdf;potm;potx;ppam;pps;ppsm;ppsx;ppt;pptm;pptx;rtf;sldm;sldx;thmx;txt;vsd;wpd;wps;wri;xlam;xls;xlsb;xlsm;xlsx;xltm;xltx;xml"),
    ("exe", "bat;cmd;exe;msi;msp;scr"),
    ("pic", PICTURES),
    ("image", PICTURES),
    ("video", "3g2;3gp;3gp2;3gpp;amr;amv;asf;avi;bdmv;bik;d2v;divx;drc;dsa;dsm;dss;dsv;evo;f4v;flc;fli;flic;flv;hdmov;ifo;ivf;m1v;m2p;m2t;m2ts;m2v;m4b;m4p;m4v;mkv;mov;mp2v;mp4;mp4v;mpe;mpeg;mpg;mpls;mpv2;mpv4;mts;ogm;ogv;pss;pva;qt;ram;ratdvd;rm;rmm;rmvb;roq;rpm;smil;smk;swf;tp;tpr;ts;vob;vp6;webm;wm;wmp;wmv"),
];
const PICTURES: &str = "ani;bmp;gif;ico;jpe;jpeg;jpg;pcx;png;psd;tga;tif;tiff;webp;wmf";

const KNOWN_FUNCS: [&str; 34] = [
    "name", "path", "parent", "ext", "extension", "size", "fileindex", "folderindex",
    "filetime-created", "filetime-modified", "filetime-accessed",
    "date-created", "date-modified", "date-accessed",
    "attributes", "len", "depth", "content", "dupe", "child",
    "rigid", "any", "all", "empty", "type", "hash",
    "sizedupe", "dmdupe", "namepartdupe", "childcount", "childfilecount", "childfoldercount",
    "count", "root",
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

pub fn search<T: Borrow<FileEntry> + Sync>(query: &str, files: &[T], ctx: &SearchContext, limit: usize) -> Result<Vec<usize>> {
    let toks = tokenize(query)?;
    if toks.is_empty() {
        return Ok(Vec::new());
    }
    let mut parser = Parser {
        toks,
        pos: 0,
        global: TermMods::default(),
    };
    let ast = parser.parse()?;
    if !parser.at_end() {
        return Err(anyhow!("Unexpected trailing token in search"));
    }

    let tables = build_tables(&ast, files);
    let limit = limit.min(count_limit(&ast).unwrap_or(limit));
    let scan = |base: usize, part: &[T]| {
        let hits = part.iter().enumerate().filter(|(_, f)| eval(&ast, (*f).borrow(), ctx, &tables));
        hits.map(|(i, _)| base + i).take(limit).collect::<Vec<usize>>()
    };
    if files.len() < 20_000 {
        return Ok(scan(0, files));
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let size = files.len().div_ceil(threads);
    let mut out = std::thread::scope(|s| {
        let scan = &scan;
        let parts: Vec<_> = files.chunks(size).enumerate().map(|(n, part)| s.spawn(move || scan(n * size, part))).collect();
        parts.into_iter().flat_map(|p| p.join().unwrap_or_default()).collect::<Vec<usize>>()
    });
    out.truncate(limit);
    Ok(out)
}



fn eval(n: &Node, f: &FileEntry, ctx: &SearchContext, tables: &Tables) -> bool {
    match n {
        Node::Or(v) => v.iter().any(|c| eval(c, f, ctx, tables)),
        Node::And(v) => v.iter().all(|c| eval(c, f, ctx, tables)),
        Node::Not(b) => !eval(b, f, ctx, tables),
        Node::Term(t) => eval_term(t, f, ctx, tables),
    }
}

// ------------------------------------------------------------------ evaluation

fn eval_term(
    t: &TermSpec,
    f: &FileEntry,
    ctx: &SearchContext,
    tables: &Tables,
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


    match t.func.as_deref() {
        Some("size") => return f.is_file && eval_size(&t.text, f.size),
        Some("len") => return eval_numeric(&t.text, f.name().chars().count() as u64, Granularity::Count),
        Some("depth") => return eval_numeric(&t.text, f.depth as u64, Granularity::Count),
        Some(kind @ ("dupe" | "sizedupe" | "dmdupe" | "namepartdupe")) => {
            return dupe_key(kind, f).is_some_and(|k| tables.dupes.get(kind).is_some_and(|m| m.get(&k).is_some_and(|n| *n > 1)));
        }
        Some("childcount" | "childfilecount" | "childfoldercount" | "empty") => {
            if f.is_file {
                return false;
            }
            let (files, folders) = tables.children.get(&*f.path).copied().unwrap_or((0, 0));
            return match t.func.as_deref() {
                Some("empty") => files + folders == 0,
                Some("childfilecount") => eval_count(&t.text, files),
                Some("childfoldercount") => eval_count(&t.text, folders),
                _ => eval_count(&t.text, files + folders),
            };
        }
        // Applied to the result list as a whole.
        Some("count") => return true,
        Some("root") => return f.parent().is_empty(),
        Some("fileindex") => return f.is_file,
        Some("folderindex") => return !f.is_file,
        Some("ext") | Some("extension") => {
            let target = strip_leading_dot(&t.text);
            if target.is_empty() {
                return f.is_file && f.extension().is_empty();
            }
            // `ext:mp3;flac` and the audio:/doc:/... macros are `;` lists.
            if target.contains(';') && !t.mods.plain_tail {
                return target.split(';').any(|part| {
                    let p = strip_leading_dot(part.trim());
                    !p.is_empty() && match_values(f.extension(), p, &t.mods, ctx, MatchMode::Whole)
                });
            }
            return match_values(f.extension(), target, &t.mods, ctx, MatchMode::Whole);
        }
        Some("name") => {
            return match_values(f.name(), &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("path") => {
            return match_values(&f.path, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("parent") => {
            // A full path means exactly that folder; text matches anywhere.
            if t.text.contains(':') {
                return f.parent().eq_ignore_ascii_case(t.text.trim_end_matches('\\'));
            }
            return match_values(f.parent(), &t.text, &t.mods, ctx, default_mode(&t.mods, ctx));
        }
        Some("attributes") => return eval_attributes(&t.text, f.attributes),
        // parse_term stores normalized (hyphen-stripped) function names.
        Some("filetimecreated") | Some("datecreated") => return eval_date(&t.text, f.created),
        Some("filetimemodified") | Some("datemodified") => return eval_date(&t.text, f.modified),
        Some("filetimeaccessed") | Some("dateaccessed") => return eval_date(&t.text, f.accessed),
        Some("content") => return eval_content(&t.text, f, &t.mods),
        Some("child") => return eval_child(&t.text, f, ctx),
        _ => {}
    }

    // Literal text: name by default, full path when `path:` or the default says so.
    let match_path = t.mods.match_path.unwrap_or(ctx.match_path_default || (t.text.contains('\\') && !t.mods.regex.unwrap_or(ctx.regex_default)));
    let hay = if match_path { &f.path } else { f.name() };
    match_values(hay, &t.text, &t.mods, ctx, default_mode(&t.mods, ctx))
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
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let before_ok = start == 0 || !word(h[start - 1]);
        if !before_ok {
            continue;
        }
        let end = start + n.len();
        let after_ok = end >= h.len() || !word(h[end]);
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
pub(crate) fn wildcard_match(hay: &str, pat: &str) -> bool {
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

/// Numbers match a window: a plain number only itself, a number with a unit
/// the kilobyte that ends there (`size:2kb` is 1025..=2048).
fn eval_numeric(spec: &str, value: u64, gran: Granularity) -> bool {
    let s = spec.trim();
    if s.is_empty() {
        return value != 0;
    }
    // (highest value below the window, highest value inside)
    let window = |t: &str| {
        let (v, unit) = parse_number_with_unit(t)?;
        if gran == Granularity::Count || unit == 1 {
            return Some((v as i128 - 1, v as i128));
        }
        let top = v.div_ceil(1024) as i128 * 1024;
        Some((top - 1024, top))
    };
    let value = value as i128;
    if let Some((a, b)) = split_range(s) {
        let low = if a.is_empty() { Some(-1) } else { window(&a).map(|w| w.0) };
        let high = if b.is_empty() { Some(i128::MAX) } else { window(&b).map(|w| w.1) };
        return matches!((low, high), (Some(l), Some(h)) if value > l && value <= h);
    }
    for op in ["<=", ">=", "==", "!=", "=", "<", ">", "!", ""] {
        if let Some((below, top)) = s.strip_prefix(op).and_then(|rest| window(rest)) {
            return match op {
                "<" => value <= below,
                "<=" => value <= top,
                ">" => value > top,
                ">=" => value > below,
                "!" | "!=" => value <= below || value > top,
                _ => value > below && value <= top,
            };
        }
    }
    false
}


pub(crate) fn split_range(s: &str) -> Option<(String, String)> {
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

/// Size names of Everything 1.4, each up to and including its limit.
fn eval_size(spec: &str, size: u64) -> bool {
    let (from, to) = match spec.trim().to_lowercase().as_str() {
        "empty" => (0, 0),
        "tiny" => (1, 10_240),
        "small" => (10_241, 102_400),
        "medium" => (102_401, 1_048_576),
        "large" => (1_048_577, 16_777_216),
        "huge" => (16_777_217, 134_217_728),
        "gigantic" => (134_217_729, u64::MAX),
        _ => return eval_numeric(spec, size, Granularity::Size),
    };
    (from..=to).contains(&size)
}

fn eval_count(spec: &str, n: u32) -> bool {
    eval_numeric(spec, n as u64, Granularity::Count)
}

/// Facts about the whole index that some functions need.
#[derive(Default)]
struct Tables {
    /// Per dupe function: how many entries share a key.
    dupes: HashMap<&'static str, HashMap<String, u32>>,
    /// Folder path -> number of files and folders directly inside.
    children: HashMap<String, (u32, u32)>,
}

fn dupe_key(kind: &str, f: &FileEntry) -> Option<String> {
    // Files and folders are never duplicates of each other.
    let name = f.name().to_lowercase();
    let mark = if f.is_file { "" } else { "\\" };
    match kind {
        "dupe" => Some(name + mark),
        "sizedupe" => f.is_file.then(|| f.size.to_string()),
        "dmdupe" => Some(f.modified.to_string()),
        _ if f.is_file => {
            let stem = name.rfind('.').map_or(&*name, |i| &name[..i]);
            (!stem.is_empty()).then(|| stem.to_string())
        }
        _ => Some(name + mark),
    }
}

fn build_tables<T: Borrow<FileEntry>>(ast: &Node, files: &[T]) -> Tables {
    let mut t = Tables::default();
    for kind in ["dupe", "sizedupe", "dmdupe", "namepartdupe"] {
        if uses(ast, &|f| f == kind) {
            let counts = t.dupes.entry(kind).or_default();
            for k in files.iter().filter_map(|f| dupe_key(kind, f.borrow())) {
                *counts.entry(k).or_insert(0) += 1;
            }
        }
    }
    if uses(ast, &|f| f == "empty" || f.starts_with("child") && f.ends_with("count")) {
        for f in files.iter().map(Borrow::borrow) {
            let n = match t.children.get_mut(f.parent()) {
                Some(n) => n,
                None => t.children.entry(f.parent().to_string()).or_default(),
            };
            if f.is_file { n.0 += 1 } else { n.1 += 1 }
        }
    }
    t
}

/// Does any term use a function the test accepts?
fn uses(n: &Node, test: &dyn Fn(&str) -> bool) -> bool {
    match n {
        Node::Term(t) => t.func.as_deref().is_some_and(test),
        Node::Or(v) | Node::And(v) => v.iter().any(|n| uses(n, test)),
        Node::Not(b) => uses(b, test),
    }
}

/// True when a change to one entry can alter the result for others.
pub fn needs_whole_index(query: &str) -> bool {
    let q = query.to_lowercase();
    ["dupe:", "empty:", "count:", "content:", "child:"].iter().any(|f| q.contains(f))
}

/// The smallest `count:n` in the search.
fn count_limit(n: &Node) -> Option<usize> {
    match n {
        Node::Term(t) if t.func.as_deref() == Some("count") => t.text.trim().parse().ok(),
        Node::Term(_) => None,
        Node::Or(v) | Node::And(v) => v.iter().filter_map(count_limit).min(),
        Node::Not(_) => None,
    }
}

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

fn eval_date(spec: &str, secs: u64) -> bool {
    thread_local! {
        static LAST: std::cell::RefCell<(String, Option<Span>)> = const { std::cell::RefCell::new((String::new(), None)) };
    }
    LAST.with_borrow_mut(|(text, span)| {
        if text != spec || span.is_none() {
            *span = dates::compile(spec, now_unix());
            *text = spec.to_string();
        }
        span.is_some_and(|s| s.contains(secs))
    })
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

pub(crate) fn ymd_to_unix(y: u64, m: u64, d: u64) -> Option<u64> {
    days_from_epoch(y, m, d).map(|days| days * 86400)
}




/// Howard Hinnant's civil_from_days: days since 1970-01-01 -> (y, m, d).
pub(crate) fn civil_from_days(z: i64) -> (u64, u64, u64) {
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


const MONTHS: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august",
    "september", "october", "november", "december",
];


pub(crate) fn month_range(lower: &str, now: u64) -> Option<(u64, u64)> {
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

/// That day of the current week.
pub(crate) fn weekday_range(lower: &str, now: u64, first: u64) -> Option<(u64, u64)> {
    const NAMES: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];
    let day = NAMES.iter().position(|n| lower == *n || lower == &n[..3])? as u64;
    // 1970-01-01 was a Thursday.
    let today = now / 86400;
    let week = today - (today + 4 + 7 - first) % 7;
    let start = (week + (day + 7 - first) % 7) * 86400;
    Some((start, start + 86400))
}


/// Relative duration: `2days`, `3months`, `4hours`, `1hour2mins5secs`.
pub(crate) fn parse_duration(s: &str) -> Option<u64> {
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
pub(crate) fn parse_date_value(s: &str, now: u64) -> Option<u64> {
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
    if !f.is_file || spec.is_empty() {
        return f.is_file;
    }
    let Ok(data) = std::fs::read(&*f.path) else {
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
    let Ok(entries) = std::fs::read_dir(&*f.path) else {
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

    fn fe(_name: &str, path: &str, _ext: &str, size: u64, is_file: bool) -> FileEntry {
        let mut e = FileEntry::new(path, is_file, path.split('\\').count() as u32);
        (e.size, e.attributes) = (size, 0x20);
        e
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
        // apple | banana cherry  ->  (apple OR banana) AND cherry = nothing
        assert_eq!(run("apple | banana cherry", &[a.clone(), b.clone(), c.clone()]), 0);
        assert_eq!(run("txt apple | banana", &[a.clone(), b.clone(), c.clone()]), 2);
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
        // Rounded up to whole units, as Everything 1.4 does.
        let k = fe("k.bin", "C:\\k.bin", "bin", 1500, true);
        for (q, n) in [("size:1kb", 0), ("size:2kb", 1), ("size:1.5kb", 1), ("size:>1kb", 1), ("size:>=2kb", 1), ("size:<2kb", 0), ("size:<=2kb", 1), ("size:!2kb", 0), ("size:1kb..", 1), ("size:..1kb", 0)] {
            assert_eq!(run(q, &[k.clone()]), n, "{q}");
        }
        assert_eq!(run("size:1kb", &[f.clone()]), 0);
        assert_eq!(run("size:>=1mb", &[k.clone()]), 0);
        assert_eq!(run("size:1mb", &[k.clone()]), 0);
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
        // 4kb is 3073..=4096.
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

    #[test]
    fn functions_of_everything_1_4() {
        let mut files = vec![
            fe("", "C:", "", 0, false),
            fe("", "C:\\full", "", 0, false),
            fe("", "C:\\bare", "", 0, false),
            fe("", "C:\\full\\a.txt", "", 0, true),
            fe("", "C:\\full\\A.TXT", "", 20 << 20, true),
            fe("", "C:\\full\\a.bmp", "", 500, true),
        ];
        files[3].modified = now_unix();
        for (q, n) in [
            ("root:", 1), ("empty:", 1), ("childcount:3", 1), ("childfoldercount:2", 1), ("childfilecount:>2", 1),
            ("dupe:", 2), ("namepartdupe:", 3), ("size:huge", 1), ("size:empty", 1), ("size:tiny", 1),
            ("parent:c:\\full", 3), ("infolder:C:\\full\\", 3), ("pic:", 1), ("dm:today", 1), ("dm:thisyear", 1),
            ("wfn:a.txt", 2), ("ww:txt", 2), ("file: count:2", 2), ("folder:", 3), ("attrib:a", 6),
        ] {
            assert_eq!(run(q, &files), n, "{q}");
        }
    }

    #[test]
    fn operators_without_spaces() {
        let files = ["C:\\kernel.exe", "C:\\kernel.txt", "C:\\a.dll"].map(|p| fe("", p, "", 2000, true));
        for (q, n) in [
            ("<exe|dll> kernel", 1), ("exe|dll", 2), ("kernel !<dll|exe>", 1), ("<<exe|dll> kernel>|txt", 2),
            ("<size:>1kb kernel>", 2), ("<size:>1kb|txt>", 3), ("<size:<1kb|txt>", 1), ("!!kernel", 2), ("!<a.dll>", 2),
        ] {
            assert_eq!(run(q, &files), n, "{q}");
        }
    }
}
