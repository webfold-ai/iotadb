//! code_edges — the producer for the code vocabulary `UNIVERSAL_ONTOLOGY.json` already declares.
//!
//! The vocabulary (`file`, `definition`, `imported_symbol`; `defines`, `defines_method`,
//! `imports`, `calls`, `extends`, `implements`) and the one-store bridge
//! ([`super::codebase_memory`]) exist. What did not exist is the thing that reads source and says
//! *which* file defines *which* definition and who calls whom. This module is that producer:
//!
//! 1. [`parse_rust`] scans one Rust source text into a [`SyntaxTerm`] tree — the same universal
//!    term every other surface in this crate lands in. Items are `Bu` records (`kind`, `name`,
//!    `line`, `end`, ...), children are `Fourth` lists. wirefold's `Surface` set has no source
//!    surface, so the lexer here is the missing front end; it is dependency-free (no tree-sitter)
//!    and skips comments, strings, raw strings, char literals and lifetimes, and never treats
//!    `name!(` as a call.
//! 2. [`extract`] is a pure walk over those Terms. It builds the symbol table and resolves
//!    callees by name (same owner, then same file, then unique in the repo). A callee that does
//!    not resolve to exactly one definition produces **no** edge and no invented definition; the
//!    count is reported in [`CodeEdges::unresolved`].
//! 3. [`CodeEdges::write_to_store`] lands entities and edges through the same calls
//!    [`super::codebase_memory::load_codegraph_instances`] uses (`put_row("entity", ..)` and
//!    `put_relationship`), with repository and file ids derived identically so both loaders hit
//!    the same `file` entity. [`CodeEdges::write_to_relationships`] fills the tuple face
//!    ([`super::relationships::Relationships`]) with `path:line` as the tuple context.
//!
//! ## Edge representation
//!
//! The store's edge face is keyed by `(from, to)`. One edge is written per ordered pair; when
//! several relations hold between the same pair (a type that both `implements` and is `calls`ed
//! from the same definition) the strongest relation (`extends` > `implements` > `defines_method` >
//! `defines` > `calls` > `imports`) is the `relationship_type` and every relation is listed in the
//! `relations` property. Repeated sites collapse into `lines` (`"12,40"`) with `line` the first.
//! The tuple face has no such pairing and keeps one tuple per relation.
//!
//! Deterministic: no network, no clock, no LLM; files are processed in path order.

use wirefold::codec::syntax::{Atom, SyntaxTerm};
use wirefold::Table;

use crate::ontology::{
    canonical_key, canonical_subject_id, Entity, Ontology, OntologyStore, Property, PropertyValue,
    Relationship, Relationships,
};

/// Object type ids this producer writes (all declared in `UNIVERSAL_ONTOLOGY.json`).
pub const OBJECT_TYPES: [&str; 3] = ["file", "definition", "imported_symbol"];
/// Link type ids this producer writes (all declared in `UNIVERSAL_ONTOLOGY.json`).
pub const LINK_TYPES: [&str; 6] = [
    "defines",
    "defines_method",
    "imports",
    "calls",
    "extends",
    "implements",
];

/// Names from [`OBJECT_TYPES`] / [`LINK_TYPES`] the given ontology does not declare. Empty means
/// the vocabulary is complete for this producer.
pub fn missing_vocabulary(onto: &Ontology) -> Vec<String> {
    let mut missing = Vec::new();
    for id in OBJECT_TYPES {
        if !onto.object_types.iter().any(|o| o.object_type_id == id) {
            missing.push(format!("object_type:{id}"));
        }
    }
    for id in LINK_TYPES {
        if !onto.link_types.iter().any(|l| l.link_type_id == id) {
            missing.push(format!("link_type:{id}"));
        }
    }
    missing
}

// ═══════════════════════════════════════════
// Front end: Rust source → SyntaxTerm
// ═══════════════════════════════════════════

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Punct(char),
    Lit,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    line: u32,
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}
fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn lex(text: &str) -> Vec<Token> {
    let c: Vec<char> = text.chars().collect();
    let mut out: Vec<Token> = Vec::new();
    let (mut i, mut line) = (0usize, 1u32);
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 1;
            i += 2;
            while i < c.len() && depth > 0 {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if ch == '"' {
            let at = line;
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    i += 1;
                }
                if i < c.len() && c[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            i += 1;
            out.push(Token {
                tok: Tok::Lit,
                line: at,
            });
        } else if ch == '\'' {
            // char literal (`'x'`, `'\n'`) vs lifetime (`'a`, `'static`).
            if c.get(i + 1) == Some(&'\\') {
                i += 2;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
                out.push(Token {
                    tok: Tok::Lit,
                    line,
                });
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
                out.push(Token {
                    tok: Tok::Lit,
                    line,
                });
            } else {
                i += 1;
                while i < c.len() && is_ident_char(c[i]) {
                    i += 1;
                }
            }
        } else if is_ident_start(ch) {
            let s = i;
            while i < c.len() && is_ident_char(c[i]) {
                i += 1;
            }
            let word: String = c[s..i].iter().collect();
            let raw_prefix = word == "r" || word == "br";
            if raw_prefix && matches!(c.get(i), Some('"') | Some('#')) {
                let at = line;
                let mut hashes = 0;
                while c.get(i) == Some(&'#') {
                    hashes += 1;
                    i += 1;
                }
                if c.get(i) == Some(&'"') {
                    i += 1;
                    loop {
                        if i >= c.len() {
                            break;
                        }
                        if c[i] == '\n' {
                            line += 1;
                        }
                        if c[i] == '"' && (0..hashes).all(|k| c.get(i + 1 + k) == Some(&'#')) {
                            i += 1 + hashes;
                            break;
                        }
                        i += 1;
                    }
                    out.push(Token {
                        tok: Tok::Lit,
                        line: at,
                    });
                } else {
                    // `r#ident` raw identifier.
                    let s2 = i;
                    while i < c.len() && is_ident_char(c[i]) {
                        i += 1;
                    }
                    out.push(Token {
                        tok: Tok::Ident(c[s2..i].iter().collect()),
                        line,
                    });
                }
            } else {
                out.push(Token {
                    tok: Tok::Ident(word),
                    line,
                });
            }
        } else if ch.is_ascii_digit() {
            while i < c.len()
                && (is_ident_char(c[i])
                    || c[i] == '.' && c.get(i + 1).is_some_and(|n| n.is_ascii_digit()))
            {
                i += 1;
            }
            out.push(Token {
                tok: Tok::Lit,
                line,
            });
        } else {
            out.push(Token {
                tok: Tok::Punct(ch),
                line,
            });
            i += 1;
        }
    }
    out
}

fn s(v: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(v.to_string()))
}
fn n(v: u32) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Num(v.to_string()))
}

struct Parser {
    t: Vec<Token>,
}

impl Parser {
    fn ident(&self, i: usize) -> Option<&str> {
        match self.t.get(i).map(|k| &k.tok) {
            Some(Tok::Ident(w)) => Some(w),
            _ => None,
        }
    }
    fn punct(&self, i: usize, p: char) -> bool {
        matches!(self.t.get(i).map(|k| &k.tok), Some(Tok::Punct(c)) if *c == p)
    }
    fn line(&self, i: usize) -> u32 {
        self.t.get(i).or(self.t.last()).map_or(1, |k| k.line)
    }

    /// Index just past the bracket group opening at `i` (`(`, `[` or `{`).
    fn skip_group(&self, i: usize) -> usize {
        let (open, close) = match self.t.get(i).map(|k| &k.tok) {
            Some(Tok::Punct('(')) => ('(', ')'),
            Some(Tok::Punct('[')) => ('[', ']'),
            Some(Tok::Punct('{')) => ('{', '}'),
            _ => return i + 1,
        };
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            if self.punct(j, open) {
                depth += 1;
            } else if self.punct(j, close) {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            j += 1;
        }
        self.t.len()
    }

    /// Index just past the `<...>` generic list opening at `i` (`->` is not a closer).
    fn skip_angles(&self, i: usize) -> usize {
        let mut depth = 0i32;
        let mut j = i;
        while j < self.t.len() {
            if self.punct(j, '<') {
                depth += 1;
            } else if self.punct(j, '>') && !(j > 0 && self.punct(j - 1, '-')) {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            } else if self.punct(j, '{') || self.punct(j, ';') {
                return j;
            }
            j += 1;
        }
        self.t.len()
    }

    /// Calls inside `[from, to)`: `name(`, `a::b(`, `.name(`; never `name!(`.
    fn calls(&self, from: usize, to: usize) -> Vec<SyntaxTerm> {
        let mut out = Vec::new();
        let mut j = from;
        while j < to {
            if let Some(name) = self.ident(j) {
                // optional turbofish: name::<T>(
                let mut k = j + 1;
                if self.punct(k, ':') && self.punct(k + 1, ':') && self.punct(k + 2, '<') {
                    k = self.skip_angles(k + 2);
                }
                let is_call = self.punct(k, '(')
                    && !(j > 0 && matches!(self.ident(j - 1), Some("fn")))
                    && !is_keyword(name);
                if is_call {
                    let method = j > 0 && self.punct(j - 1, '.');
                    let mut qual = String::new();
                    if !method && j >= 3 && self.punct(j - 1, ':') && self.punct(j - 2, ':') {
                        if let Some(q) = self.ident(j - 3) {
                            qual = q.to_string();
                        }
                    }
                    out.push(SyntaxTerm::Bu(vec![
                        ("name".into(), s(name)),
                        ("qual".into(), s(&qual)),
                        ("method".into(), SyntaxTerm::B(Atom::Bool(method))),
                        ("line".into(), n(self.line(j))),
                    ]));
                }
            }
            j += 1;
        }
        out
    }

    /// Last path segment of the type or trait spelled in `[from, to)`, generics stripped.
    fn head_name(&self, from: usize, to: usize) -> String {
        let mut depth = 0i32;
        let mut name = String::new();
        for j in from..to {
            if self.punct(j, '<') {
                depth += 1;
            } else if self.punct(j, '>') {
                depth -= 1;
            } else if depth == 0 {
                if let Some(w) = self.ident(j) {
                    if !matches!(w, "dyn" | "mut" | "const" | "unsafe" | "where") {
                        name = w.to_string();
                    }
                }
            }
        }
        name
    }

    fn use_tree(
        &self,
        mut i: usize,
        end: usize,
        prefix: &str,
        line: u32,
        out: &mut Vec<SyntaxTerm>,
    ) -> usize {
        // Parses one use-tree starting at `i`; returns the index after it.
        let mut path = prefix.to_string();
        loop {
            if i >= end {
                return i;
            }
            if self.punct(i, '{') {
                i += 1;
                while i < end && !self.punct(i, '}') {
                    i = self.use_tree(i, end, &path, line, out);
                    if self.punct(i, ',') {
                        i += 1;
                    }
                }
                return i + 1;
            }
            if self.punct(i, '*') {
                out.push(SyntaxTerm::Bu(vec![
                    ("kind".into(), s("use")),
                    ("path".into(), s(&path)),
                    ("name".into(), s("*")),
                    ("alias".into(), s("")),
                    ("line".into(), n(line)),
                ]));
                return i + 1;
            }
            let Some(seg) = self.ident(i) else {
                return i + 1;
            };
            let seg = seg.to_string();
            i += 1;
            if self.punct(i, ':') && self.punct(i + 1, ':') {
                if !path.is_empty() {
                    path.push_str("::");
                }
                path.push_str(&seg);
                i += 2;
                continue;
            }
            let mut alias = String::new();
            if self.ident(i) == Some("as") {
                alias = self.ident(i + 1).unwrap_or("").to_string();
                i += 2;
            }
            let full = if path.is_empty() {
                seg.clone()
            } else {
                format!("{path}::{seg}")
            };
            if seg == "self" {
                let leaf = path.rsplit("::").next().unwrap_or("").to_string();
                out.push(SyntaxTerm::Bu(vec![
                    ("kind".into(), s("use")),
                    ("path".into(), s(&path)),
                    ("name".into(), s(&leaf)),
                    ("alias".into(), s(&alias)),
                    ("line".into(), n(line)),
                ]));
            } else {
                out.push(SyntaxTerm::Bu(vec![
                    ("kind".into(), s("use")),
                    ("path".into(), s(&full)),
                    ("name".into(), s(&seg)),
                    ("alias".into(), s(&alias)),
                    ("line".into(), n(line)),
                ]));
            }
            return i;
        }
    }

    /// Parse the items in `[i, end)` into a list of item records.
    fn items(&self, mut i: usize, end: usize) -> Vec<SyntaxTerm> {
        let mut out = Vec::new();
        while i < end {
            // attributes
            if self.punct(i, '#') {
                i += 1;
                if self.punct(i, '!') {
                    i += 1;
                }
                i = self.skip_group(i);
                continue;
            }
            let Some(word) = self.ident(i) else {
                i += 1;
                continue;
            };
            match word {
                "pub" => {
                    i += 1;
                    if self.punct(i, '(') {
                        i = self.skip_group(i);
                    }
                }
                "unsafe" | "async" | "default" | "extern" => {
                    i += 1;
                    if matches!(self.t.get(i).map(|k| &k.tok), Some(Tok::Lit)) {
                        i += 1;
                    }
                }
                "const"
                    if self.ident(i + 1) == Some("fn")
                        || self.ident(i + 1) == Some("unsafe")
                        || self.ident(i + 1) == Some("async") =>
                {
                    i += 1;
                }
                "fn" => {
                    let Some(name) = self.ident(i + 1).map(str::to_string) else {
                        i += 1;
                        continue;
                    };
                    let line = self.line(i);
                    let mut j = i + 2;
                    if self.punct(j, '<') {
                        j = self.skip_angles(j);
                    }
                    if self.punct(j, '(') {
                        j = self.skip_group(j);
                    }
                    while j < end && !self.punct(j, '{') && !self.punct(j, ';') {
                        if self.punct(j, '(') || self.punct(j, '[') {
                            j = self.skip_group(j);
                        } else {
                            j += 1;
                        }
                    }
                    let (calls, close) = if self.punct(j, '{') {
                        let after = self.skip_group(j);
                        (self.calls(j + 1, after.saturating_sub(1)), after)
                    } else {
                        (Vec::new(), j + 1)
                    };
                    out.push(SyntaxTerm::Bu(vec![
                        ("kind".into(), s("fn")),
                        ("name".into(), s(&name)),
                        ("line".into(), n(line)),
                        ("end".into(), n(self.line(close.saturating_sub(1)))),
                        ("calls".into(), SyntaxTerm::Fourth(calls)),
                    ]));
                    i = close;
                }
                "struct" | "enum" | "union" | "type" | "const" | "static" | "trait" | "mod" => {
                    let kind = word;
                    let Some(name) = self.ident(i + 1).map(str::to_string) else {
                        i += 1;
                        continue;
                    };
                    if kind == "static" && name == "mut" {
                        i += 1;
                        continue;
                    }
                    let line = self.line(i);
                    let mut j = i + 2;
                    if self.punct(j, '<') {
                        j = self.skip_angles(j);
                    }
                    let mut supers: Vec<SyntaxTerm> = Vec::new();
                    if kind == "trait" && self.punct(j, ':') {
                        // supertraits up to `{` / `where`
                        let mut k = j + 1;
                        let mut seg_start = k;
                        while k < end && !self.punct(k, '{') && self.ident(k) != Some("where") {
                            if self.punct(k, '<') {
                                k = self.skip_angles(k);
                                continue;
                            }
                            if self.punct(k, '+') {
                                let h = self.head_name(seg_start, k);
                                if !h.is_empty() {
                                    supers.push(s(&h));
                                }
                                seg_start = k + 1;
                            }
                            k += 1;
                        }
                        let h = self.head_name(seg_start, k);
                        if !h.is_empty() {
                            supers.push(s(&h));
                        }
                        j = k;
                    }
                    // scan to the item end
                    let mut body: Option<(usize, usize)> = None;
                    while j < end {
                        if self.punct(j, ';') {
                            j += 1;
                            break;
                        }
                        if self.punct(j, '{') {
                            let after = self.skip_group(j);
                            body = Some((j + 1, after.saturating_sub(1)));
                            j = after;
                            break;
                        }
                        if self.punct(j, '(') || self.punct(j, '[') {
                            j = self.skip_group(j);
                        } else {
                            j += 1;
                        }
                    }
                    let mut rec = vec![
                        ("kind".into(), s(kind)),
                        ("name".into(), s(&name)),
                        ("line".into(), n(line)),
                        ("end".into(), n(self.line(j.saturating_sub(1)))),
                    ];
                    if kind == "trait" {
                        rec.push(("supers".into(), SyntaxTerm::Fourth(supers)));
                    }
                    if let (Some((a, b)), "trait" | "mod") = (body, kind) {
                        rec.push(("items".into(), SyntaxTerm::Fourth(self.items(a, b))));
                    }
                    out.push(SyntaxTerm::Bu(rec));
                    i = j;
                }
                "impl" => {
                    let line = self.line(i);
                    let mut j = i + 1;
                    if self.punct(j, '<') {
                        j = self.skip_angles(j);
                    }
                    if self.punct(j, '!') {
                        j += 1;
                    }
                    let head_start = j;
                    let mut for_at: Option<usize> = None;
                    let mut depth = 0i32;
                    while j < end
                        && !self.punct(j, '{')
                        && !self.punct(j, ';')
                        && self.ident(j) != Some("where")
                    {
                        if self.punct(j, '<') {
                            depth += 1;
                        } else if self.punct(j, '>') && !(j > 0 && self.punct(j - 1, '-')) {
                            depth -= 1;
                        } else if depth == 0 && self.ident(j) == Some("for") {
                            for_at = Some(j);
                        }
                        j += 1;
                    }
                    let (trait_name, type_name) = match for_at {
                        Some(f) => (self.head_name(head_start, f), self.head_name(f + 1, j)),
                        None => (String::new(), self.head_name(head_start, j)),
                    };
                    while j < end && !self.punct(j, '{') && !self.punct(j, ';') {
                        j += 1;
                    }
                    let (items, close) = if self.punct(j, '{') {
                        let after = self.skip_group(j);
                        (self.items(j + 1, after.saturating_sub(1)), after)
                    } else {
                        (Vec::new(), j + 1)
                    };
                    let mut rec = vec![
                        ("kind".into(), s("impl")),
                        ("name".into(), s(&type_name)),
                        ("line".into(), n(line)),
                        ("end".into(), n(self.line(close.saturating_sub(1)))),
                    ];
                    if !trait_name.is_empty() {
                        rec.push(("trait".into(), s(&trait_name)));
                    }
                    rec.push(("items".into(), SyntaxTerm::Fourth(items)));
                    out.push(SyntaxTerm::Bu(rec));
                    i = close;
                }
                "use" => {
                    let line = self.line(i);
                    let mut j = i + 1;
                    while j < end && !self.punct(j, ';') {
                        j += 1;
                    }
                    if self.punct(i + 1, ':') && self.punct(i + 2, ':') {
                        // leading `::path`
                        let mut leaves = Vec::new();
                        self.use_tree(i + 3, j, "", line, &mut leaves);
                        out.extend(leaves);
                    } else {
                        let mut leaves = Vec::new();
                        self.use_tree(i + 1, j, "", line, &mut leaves);
                        out.extend(leaves);
                    }
                    i = j + 1;
                }
                "macro_rules" => {
                    i += 2;
                    if self.ident(i).is_some() {
                        i += 1;
                    }
                    if self.punct(i, '{') || self.punct(i, '(') || self.punct(i, '[') {
                        i = self.skip_group(i);
                    }
                }
                _ => i += 1,
            }
        }
        out
    }
}

fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "if" | "while"
            | "match"
            | "for"
            | "loop"
            | "return"
            | "in"
            | "as"
            | "let"
            | "else"
            | "mut"
            | "ref"
            | "move"
            | "break"
            | "continue"
            | "where"
            | "fn"
            | "impl"
            | "dyn"
            | "unsafe"
            | "async"
            | "await"
            | "pub"
            | "crate"
            | "use"
            | "mod"
            | "struct"
            | "enum"
            | "trait"
            | "type"
            | "const"
            | "static"
    )
}

/// Scan one Rust source text into a [`SyntaxTerm`] item tree: a `Fourth` of `Bu` item records.
pub fn parse_rust(text: &str) -> SyntaxTerm {
    let p = Parser { t: lex(text) };
    let end = p.t.len();
    SyntaxTerm::Fourth(p.items(0, end))
}

// ═══════════════════════════════════════════
// Walk: Terms → records → resolved edges
// ═══════════════════════════════════════════

fn field<'a>(t: &'a SyntaxTerm, key: &str) -> Option<&'a SyntaxTerm> {
    match t {
        SyntaxTerm::Bu(fs) => fs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}
fn fstr(t: &SyntaxTerm, key: &str) -> String {
    match field(t, key) {
        Some(SyntaxTerm::B(Atom::Str(v))) => v.clone(),
        _ => String::new(),
    }
}
fn fnum(t: &SyntaxTerm, key: &str) -> u32 {
    match field(t, key) {
        Some(SyntaxTerm::B(Atom::Num(v))) => v.parse().unwrap_or(0),
        _ => 0,
    }
}
fn fbool(t: &SyntaxTerm, key: &str) -> bool {
    matches!(field(t, key), Some(SyntaxTerm::B(Atom::Bool(true))))
}
fn flist<'a>(t: &'a SyntaxTerm, key: &str) -> &'a [SyntaxTerm] {
    match field(t, key) {
        Some(SyntaxTerm::Fourth(v)) => v,
        _ => &[],
    }
}

/// One definition found in a file.
#[derive(Clone, Debug, PartialEq)]
pub struct DefRec {
    pub path: String,
    pub name: String,
    pub fqn: String,
    /// `function`, `method`, `struct`, `enum`, `union`, `trait`, `type`, `const`, `static`, `module`.
    pub definition_type: String,
    pub start_line: u32,
    pub end_line: u32,
    /// Type name of the enclosing `impl` / `trait`, for methods.
    pub owner: String,
}

/// One imported leaf.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportRec {
    pub path: String,
    pub name: String,
    pub alias: String,
    pub import_path: String,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Node {
    File(usize),
    Def(usize),
    Import(usize),
}

/// One resolved edge, merged over repeated sites.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeRec {
    pub from: Node,
    pub to: Node,
    /// One of [`LINK_TYPES`].
    pub relation: &'static str,
    /// File the sites are in.
    pub path: String,
    /// Sorted, deduplicated site lines.
    pub lines: Vec<u32>,
}

#[derive(Debug, Default)]
pub struct CodeEdges {
    pub files: Vec<String>,
    pub defs: Vec<DefRec>,
    pub imports: Vec<ImportRec>,
    /// File index each import belongs to (parallel to `imports`).
    pub import_file: Vec<usize>,
    pub edges: Vec<EdgeRec>,
    /// Call/extends/implements sites that resolved to zero or several definitions and so
    /// produced no edge.
    pub unresolved: usize,
    /// Inputs skipped because the extension is not a supported language.
    pub skipped: usize,
}

struct Walk<'a> {
    file: usize,
    path: &'a str,
    defs: &'a mut Vec<DefRec>,
    imports: &'a mut Vec<ImportRec>,
    import_file: &'a mut Vec<usize>,
    /// (def index, calls term list) for later resolution.
    pending_calls: &'a mut Vec<(usize, Vec<SyntaxTerm>)>,
    /// (type name, trait name, line, kind) for implements/extends resolution.
    pending_rel: &'a mut Vec<(usize, String, String, u32, &'static str)>,
}

impl Walk<'_> {
    fn add_def(
        &mut self,
        name: &str,
        fqn: String,
        dtype: &str,
        item: &SyntaxTerm,
        owner: &str,
    ) -> usize {
        self.defs.push(DefRec {
            path: self.path.to_string(),
            name: name.to_string(),
            fqn,
            definition_type: dtype.to_string(),
            start_line: fnum(item, "line"),
            end_line: fnum(item, "end").max(fnum(item, "line")),
            owner: owner.to_string(),
        });
        self.defs.len() - 1
    }

    fn items(&mut self, items: &[SyntaxTerm], prefix: &str, owner: &str, trait_ctx: &str) {
        for it in items {
            let kind = fstr(it, "kind");
            let name = fstr(it, "name");
            let join = |base: &str, leaf: &str| {
                if base.is_empty() {
                    leaf.to_string()
                } else {
                    format!("{base}::{leaf}")
                }
            };
            match kind.as_str() {
                "use" => {
                    self.imports.push(ImportRec {
                        path: self.path.to_string(),
                        name: name.clone(),
                        alias: fstr(it, "alias"),
                        import_path: fstr(it, "path"),
                        line: fnum(it, "line"),
                    });
                    self.import_file.push(self.file);
                }
                "fn" => {
                    let (dtype, fqn) = if owner.is_empty() {
                        ("function", join(prefix, &name))
                    } else if trait_ctx.is_empty() {
                        ("method", join(prefix, &format!("{owner}::{name}")))
                    } else {
                        (
                            "method",
                            join(prefix, &format!("<{owner} as {trait_ctx}>::{name}")),
                        )
                    };
                    let idx = self.add_def(&name, fqn, dtype, it, owner);
                    self.pending_calls.push((idx, flist(it, "calls").to_vec()));
                }
                "struct" | "enum" | "union" | "type" | "const" | "static" => {
                    self.add_def(&name, join(prefix, &name), &kind, it, owner);
                }
                "mod" => {
                    self.add_def(&name, join(prefix, &name), "module", it, owner);
                    let inner = join(prefix, &name);
                    self.items(flist(it, "items"), &inner, "", "");
                }
                "trait" => {
                    let idx = self.add_def(&name, join(prefix, &name), "trait", it, owner);
                    for sup in flist(it, "supers") {
                        if let SyntaxTerm::B(Atom::Str(sn)) = sup {
                            self.pending_rel.push((
                                idx,
                                sn.clone(),
                                String::new(),
                                fnum(it, "line"),
                                "extends",
                            ));
                        }
                    }
                    self.items(flist(it, "items"), prefix, &name, "");
                }
                "impl" => {
                    let tr = fstr(it, "trait");
                    if !tr.is_empty() {
                        // resolved later against the type's definition
                        self.pending_rel.push((
                            usize::MAX,
                            name.clone(),
                            tr.clone(),
                            fnum(it, "line"),
                            "implements",
                        ));
                    }
                    self.items(flist(it, "items"), prefix, &name, &tr);
                }
                _ => {}
            }
        }
    }
}

fn is_type_kind(t: &str) -> bool {
    matches!(t, "struct" | "enum" | "union" | "trait" | "type")
}

/// Pure walk over per-file Terms: records, symbol table, resolution, edges.
pub fn extract(files: &[(String, String)]) -> CodeEdges {
    let mut sorted: Vec<&(String, String)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut ce = CodeEdges::default();
    let mut pending_calls: Vec<(usize, Vec<SyntaxTerm>)> = Vec::new();
    // (def of the type or usize::MAX for impl, type name, trait name, line, relation, file idx)
    let mut pending_rel_all: Vec<(usize, usize, String, String, u32, &'static str)> = Vec::new();
    let mut first_def_of_file: Vec<usize> = Vec::new();

    for (path, text) in sorted {
        if !path.ends_with(".rs") {
            ce.skipped += 1;
            continue;
        }
        let fi = ce.files.len();
        ce.files.push(path.clone());
        first_def_of_file.push(ce.defs.len());
        let term = parse_rust(text);
        let items = match &term {
            SyntaxTerm::Fourth(v) => v.as_slice(),
            _ => &[],
        };
        let mut pending_rel: Vec<(usize, String, String, u32, &'static str)> = Vec::new();
        {
            let mut w = Walk {
                file: fi,
                path,
                defs: &mut ce.defs,
                imports: &mut ce.imports,
                import_file: &mut ce.import_file,
                pending_calls: &mut pending_calls,
                pending_rel: &mut pending_rel,
            };
            w.items(items, "", "", "");
        }
        for (d, a, b, line, rel) in pending_rel {
            pending_rel_all.push((fi, d, a, b, line, rel));
        }
    }
    first_def_of_file.push(ce.defs.len());

    // Symbol table: name → def indices (Table, in order of appearance).
    let mut by_name: Table<String, Vec<usize>> = Table::new();
    for (i, d) in ce.defs.iter().enumerate() {
        let mut v = by_name.get(&d.name).cloned().unwrap_or_default();
        v.push(i);
        by_name.insert_with(d.name.clone(), v, |new, _old| new);
    }
    let file_of = |def: usize| -> usize {
        // defs are contiguous per file
        (0..first_def_of_file.len() - 1)
            .find(|f| def >= first_def_of_file[*f] && def < first_def_of_file[*f + 1])
            .unwrap_or(0)
    };
    let cands =
        |name: &str| -> Vec<usize> { by_name.get(&name.to_string()).cloned().unwrap_or_default() };

    // Edge accumulator keyed by (from, to, relation).
    let mut acc: Table<String, usize> = Table::new();
    let mut add = |ce: &mut CodeEdges,
                   from: Node,
                   to: Node,
                   relation: &'static str,
                   path: &str,
                   line: u32| {
        let key = format!("{from:?}|{to:?}|{relation}");
        match acc.get(&key).copied() {
            Some(ix) => {
                let e = &mut ce.edges[ix];
                if !e.lines.contains(&line) {
                    e.lines.push(line);
                    e.lines.sort_unstable();
                }
            }
            None => {
                ce.edges.push(EdgeRec {
                    from,
                    to,
                    relation,
                    path: path.to_string(),
                    lines: vec![line],
                });
                acc.insert_with(key, ce.edges.len() - 1, |new, _old| new);
            }
        }
    };

    // defines / defines_method
    for (i, d) in ce.defs.clone().iter().enumerate() {
        let fi = file_of(i);
        add(
            &mut ce,
            Node::File(fi),
            Node::Def(i),
            "defines",
            &d.path,
            d.start_line,
        );
        if d.definition_type == "method" {
            let owners: Vec<usize> = cands(&d.owner)
                .into_iter()
                .filter(|&o| is_type_kind(&ce.defs[o].definition_type) && ce.defs[o].path == d.path)
                .collect();
            if owners.len() == 1 {
                add(
                    &mut ce,
                    Node::Def(owners[0]),
                    Node::Def(i),
                    "defines_method",
                    &d.path,
                    d.start_line,
                );
            }
        }
    }

    // imports
    for (i, im) in ce.imports.clone().iter().enumerate() {
        let fi = ce.import_file[i];
        add(
            &mut ce,
            Node::File(fi),
            Node::Import(i),
            "imports",
            &im.path,
            im.line,
        );
    }

    // extends / implements
    for (fi, src_def, a, b, line, rel) in pending_rel_all {
        let path = ce.files[fi].clone();
        let in_file = |c: &[usize], kinds: fn(&str) -> bool| -> Vec<usize> {
            c.iter()
                .copied()
                .filter(|&x| kinds(&ce.defs[x].definition_type) && ce.defs[x].path == path)
                .collect()
        };
        let resolve_target = |ce: &CodeEdges, name: &str| -> Option<Node> {
            let c = cands(name);
            let local = in_file(&c, |t| t == "trait" || is_type_kind(t));
            if local.len() == 1 {
                return Some(Node::Def(local[0]));
            }
            let global: Vec<usize> = c
                .iter()
                .copied()
                .filter(|&x| ce.defs[x].definition_type == "trait")
                .collect();
            if global.len() == 1 {
                return Some(Node::Def(global[0]));
            }
            // fall back to an import of that name in this file
            let imp: Vec<usize> = (0..ce.imports.len())
                .filter(|&k| {
                    ce.import_file[k] == fi
                        && (ce.imports[k].name == name || ce.imports[k].alias == name)
                })
                .collect();
            if imp.len() == 1 {
                return Some(Node::Import(imp[0]));
            }
            None
        };
        let (from, target_name) = if rel == "extends" {
            (Some(Node::Def(src_def)), a.clone())
        } else {
            // implements: `a` is the type, `b` the trait
            let c = cands(&a);
            let local = in_file(&c, |t| is_type_kind(t) && t != "trait");
            (
                if local.len() == 1 {
                    Some(Node::Def(local[0]))
                } else {
                    None
                },
                b.clone(),
            )
        };
        match (from, resolve_target(&ce, &target_name)) {
            (Some(f), Some(t)) if f != t => add(&mut ce, f, t, rel, &path, line),
            _ => ce.unresolved += 1,
        }
    }

    // calls
    for (caller, calls) in pending_calls {
        let (cpath, cowner, cfile) = (
            ce.defs[caller].path.clone(),
            ce.defs[caller].owner.clone(),
            file_of(caller),
        );
        for c in calls {
            let name = fstr(&c, "name");
            let qual = fstr(&c, "qual");
            let method = fbool(&c, "method");
            let line = fnum(&c, "line");
            let all = cands(&name);
            let callable: Vec<usize> = all
                .iter()
                .copied()
                .filter(|&x| matches!(ce.defs[x].definition_type.as_str(), "function" | "method"))
                .collect();
            if callable.is_empty() {
                continue; // external or std: no definition to point at, and not "unresolved" noise
            }
            let pick = |set: Vec<usize>| -> Option<usize> {
                if set.len() == 1 {
                    Some(set[0])
                } else {
                    None
                }
            };
            let mut target: Option<usize> = None;
            if qual == "Self" || (method && !cowner.is_empty()) {
                target = pick(
                    callable
                        .iter()
                        .copied()
                        .filter(|&x| ce.defs[x].owner == cowner && ce.defs[x].path == cpath)
                        .collect(),
                );
            }
            if target.is_none() && !qual.is_empty() && qual != "Self" {
                // Type::name or module::name
                target = pick(
                    callable
                        .iter()
                        .copied()
                        .filter(|&x| {
                            ce.defs[x].owner == qual
                                || ce.defs[x].fqn.rsplit("::").nth(1) == Some(qual.as_str())
                        })
                        .collect(),
                );
            }
            if target.is_none() && qual.is_empty() {
                let same_kind: Vec<usize> = callable
                    .iter()
                    .copied()
                    .filter(|&x| (ce.defs[x].definition_type == "method") == method)
                    .collect();
                target = pick(
                    same_kind
                        .iter()
                        .copied()
                        .filter(|&x| ce.defs[x].path == cpath)
                        .collect(),
                )
                .or_else(|| pick(same_kind.clone()));
            }
            match target {
                Some(t) => add(
                    &mut ce,
                    Node::Def(caller),
                    Node::Def(t),
                    "calls",
                    &cpath,
                    line,
                ),
                None => ce.unresolved += 1,
            }
        }
        let _ = cfile;
    }
    ce
}

// ═══════════════════════════════════════════
// Writers: the store and the tuple face
// ═══════════════════════════════════════════

fn rel_rank(r: &str) -> u8 {
    match r {
        "extends" => 6,
        "implements" => 5,
        "defines_method" => 4,
        "defines" => 3,
        "calls" => 2,
        _ => 1,
    }
}

fn language_of(path: &str) -> &'static str {
    if path.ends_with(".rs") {
        "rust"
    } else {
        "unknown"
    }
}

/// What a store write produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeEdgeReport {
    pub files: usize,
    pub definitions: usize,
    pub imported_symbols: usize,
    /// Edge rows written (one per ordered pair).
    pub edges: usize,
    pub unresolved: usize,
}

impl CodeEdges {
    fn file_id(scope: &str, forge: &str, repo: &str, path: &str) -> Result<String, String> {
        // identical to `load_codegraph_instances`, so both loaders hit the same `file` entity
        let key = canonical_key(&format!("{forge}:{repo}:{path}"))
            .ok_or_else(|| format!("invalid file path: {path}"))?;
        canonical_subject_id(scope, "file", &key)
            .ok_or_else(|| format!("invalid file identity: {path}"))
    }

    /// Entity ids for every definition. The key is the fqn; the rare residual collision inside
    /// one file (two `impl Tr<A> for X` blocks) falls back to `fqn@line`.
    fn def_ids(&self, scope: &str, forge: &str, repo: &str) -> Result<Vec<String>, String> {
        let mut count: Table<String, u32> = Table::new();
        for d in &self.defs {
            let k = format!("{}|{}", d.path, d.fqn);
            let c = count.get(&k).copied().unwrap_or(0) + 1;
            count.insert_with(k, c, |new, _old| new);
        }
        self.defs
            .iter()
            .map(|d| {
                let dup = count
                    .get(&format!("{}|{}", d.path, d.fqn))
                    .copied()
                    .unwrap_or(0)
                    > 1;
                let tail = if dup {
                    format!("{}@{}", d.fqn, d.start_line)
                } else {
                    d.fqn.clone()
                };
                let key = canonical_key(&format!("{forge}:{repo}:{}:{tail}", d.path))
                    .ok_or_else(|| format!("invalid definition: {}", d.fqn))?;
                canonical_subject_id(scope, "definition", &key)
                    .ok_or_else(|| format!("invalid definition identity: {}", d.fqn))
            })
            .collect()
    }

    fn import_ids(&self, scope: &str, forge: &str, repo: &str) -> Result<Vec<String>, String> {
        self.imports
            .iter()
            .map(|im| {
                let key = canonical_key(&format!(
                    "{forge}:{repo}:{}:{}:{}",
                    im.path, im.import_path, im.line
                ))
                .ok_or_else(|| format!("invalid import: {}", im.import_path))?;
                canonical_subject_id(scope, "imported_symbol", &key)
                    .ok_or_else(|| format!("invalid import identity: {}", im.import_path))
            })
            .collect()
    }

    fn ent(
        scope: &str,
        kind: &str,
        id_key: &str,
        source: String,
        props: Vec<Property>,
    ) -> Result<Entity, String> {
        Entity::canonical(scope, kind, id_key, kind, source, props, 1.0, "")
            .ok_or_else(|| format!("invalid {kind} identity: {id_key}"))
    }

    /// Land the entities and edges in `store`. Idempotent: ids are deterministic and both faces
    /// are set-semantics.
    pub fn write_to_store(
        &self,
        store: &mut OntologyStore,
        scope: &str,
        forge: &str,
        repo: &str,
    ) -> Result<CodeEdgeReport, String> {
        let file_ids: Vec<String> = self
            .files
            .iter()
            .map(|p| Self::file_id(scope, forge, repo, p))
            .collect::<Result<_, _>>()?;
        let def_ids = self.def_ids(scope, forge, repo)?;
        let imp_ids = self.import_ids(scope, forge, repo)?;

        for (p, id) in self.files.iter().zip(&file_ids) {
            let key = canonical_key(&format!("{forge}:{repo}:{p}")).ok_or("invalid file key")?;
            let name = p.rsplit('/').next().unwrap_or(p).to_string();
            let ext = name
                .rsplit_once('.')
                .map(|(_, e)| e.to_string())
                .unwrap_or_default();
            let e = Self::ent(
                scope,
                "file",
                &key,
                format!("codegraph:file:{forge}:{repo}:{p}"),
                vec![
                    Property::new("path", PropertyValue::String(p.clone())),
                    Property::new("name", PropertyValue::String(name)),
                    Property::new("extension", PropertyValue::String(ext)),
                    Property::new("language", PropertyValue::String(language_of(p).into())),
                ],
            )?;
            debug_assert_eq!(&e.entity_id, id);
            store.put_row("entity", id, &e);
        }
        for (d, id) in self.defs.iter().zip(&def_ids) {
            let tail = id.rsplit('/').next().unwrap_or("").to_string();
            let e = Entity {
                entity_id: id.clone(),
                schema_id: "definition".into(),
                source_id: format!("codegraph:definition:{forge}:{repo}:{}:{tail}", d.path),
                properties: vec![
                    Property::new("name", PropertyValue::String(d.name.clone())),
                    Property::new("fqn", PropertyValue::String(d.fqn.clone())),
                    Property::new(
                        "definition_type",
                        PropertyValue::String(d.definition_type.clone()),
                    ),
                    Property::new("file", PropertyValue::String(d.path.clone())),
                    Property::new("start_line", PropertyValue::Number(f64::from(d.start_line))),
                    Property::new("end_line", PropertyValue::Number(f64::from(d.end_line))),
                ],
                confidence: 1.0,
                extracted_at: String::new(),
            };
            store.put_row("entity", id, &e);
        }
        for (im, id) in self.imports.iter().zip(&imp_ids) {
            let e = Entity {
                entity_id: id.clone(),
                schema_id: "imported_symbol".into(),
                source_id: format!(
                    "codegraph:imported_symbol:{forge}:{repo}:{}:{}",
                    im.path, im.import_path
                ),
                properties: vec![
                    Property::new("identifier_name", PropertyValue::String(im.name.clone())),
                    Property::new("identifier_alias", PropertyValue::String(im.alias.clone())),
                    Property::new("import_path", PropertyValue::String(im.import_path.clone())),
                    Property::new("import_type", PropertyValue::String("use".into())),
                    Property::new("file", PropertyValue::String(im.path.clone())),
                ],
                confidence: 1.0,
                extracted_at: String::new(),
            };
            store.put_row("entity", id, &e);
        }

        let id_of = |n: Node| -> &str {
            match n {
                Node::File(i) => &file_ids[i],
                Node::Def(i) => &def_ids[i],
                Node::Import(i) => &imp_ids[i],
            }
        };
        // One Relationship per ordered pair: strongest relation is the type, all are listed.
        let mut pairs: Table<String, usize> = Table::new();
        let mut rows: Vec<(String, String, Vec<&EdgeRec>)> = Vec::new();
        for e in &self.edges {
            let (f, t) = (id_of(e.from).to_string(), id_of(e.to).to_string());
            let key = format!("{f}\u{1}{t}");
            match pairs.get(&key).copied() {
                Some(ix) => rows[ix].2.push(e),
                None => {
                    rows.push((f, t, vec![e]));
                    pairs.insert_with(key, rows.len() - 1, |new, _old| new);
                }
            }
        }
        for (from, to, es) in &rows {
            let primary = es
                .iter()
                .max_by_key(|e| rel_rank(e.relation))
                .expect("non-empty");
            let mut relations: Vec<&str> = es.iter().map(|e| e.relation).collect();
            relations.sort_unstable();
            let lines = |e: &EdgeRec| {
                e.lines
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let mut props = vec![
                Property::new("file", PropertyValue::String(primary.path.clone())),
                Property::new("line", PropertyValue::Number(f64::from(primary.lines[0]))),
                Property::new("lines", PropertyValue::String(lines(primary))),
            ];
            if es.len() > 1 {
                props.push(Property::new(
                    "relations",
                    PropertyValue::String(relations.join(",")),
                ));
            }
            store.put_relationship(Relationship::new(
                format!("{}:{from}:{to}", primary.relation),
                from,
                to,
                primary.relation,
                props,
            ));
        }
        Ok(CodeEdgeReport {
            files: self.files.len(),
            definitions: self.defs.len(),
            imported_symbols: self.imports.len(),
            edges: rows.len(),
            unresolved: self.unresolved,
        })
    }

    /// Fill the tuple face: one tuple per relation, `path:line` (first site) as its context. The
    /// subject and object are the same entity ids [`Self::write_to_store`] writes.
    pub fn write_to_relationships(
        &self,
        rel: &mut Relationships,
        scope: &str,
        forge: &str,
        repo: &str,
    ) -> Result<usize, String> {
        let file_ids: Vec<String> = self
            .files
            .iter()
            .map(|p| Self::file_id(scope, forge, repo, p))
            .collect::<Result<_, _>>()?;
        let def_ids = self.def_ids(scope, forge, repo)?;
        let imp_ids = self.import_ids(scope, forge, repo)?;
        for e in &self.edges {
            let id = |n: Node| match n {
                Node::File(i) => file_ids[i].clone(),
                Node::Def(i) => def_ids[i].clone(),
                Node::Import(i) => imp_ids[i].clone(),
            };
            rel.relate_with(
                id(e.from),
                e.relation,
                id(e.to),
                0,
                format!("{}:{}", e.path, e.lines[0]),
            );
        }
        Ok(self.edges.len())
    }
}

/// Parse `files` (`(path, text)` pairs) and land the code graph in `store` in one call — the
/// entry point a tree-commit path uses.
pub fn fill_store(
    store: &mut OntologyStore,
    scope: &str,
    forge: &str,
    repo: &str,
    files: &[(String, String)],
) -> Result<CodeEdgeReport, String> {
    extract(files).write_to_store(store, scope, forge, repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ontology::{into_store, lift_ontology, load_codegraph_instances, zero_collision};
    use wirefold::codec::syntax::{parse_surface, Surface};

    const FIXTURE: &str = r##"
use std::collections::BTreeMap;
use crate::util::{helper, Thing as T};

/// doc: fn fake() { not_a_call(); }
pub trait Base {}
pub trait Shape: Base {
    fn area(&self) -> f64;
}

pub struct Circle { r: f64 }
pub struct Square { s: f64 }

impl Circle {
    pub fn new(r: f64) -> Self { Circle { r } }
    fn scale(&self) -> f64 { self.helper_in() * 2.0 }
    fn helper_in(&self) -> f64 { self.r }
}
impl Square {
    pub fn new(s: f64) -> Self { Square { s } }
}
impl Shape for Circle {
    fn area(&self) -> f64 { self.scale() }
}
impl Base for Circle {}

pub fn run() -> f64 {
    let s = "calls_in_string(x)";
    let c = Circle::new(1.0);
    let q = 'x';
    let _life: &'static str = "a";
    println!("{}", format_args!("m"));
    let r = r#"raw_call(1)"#;
    leaf();
    leaf();
    c.area()
}

pub fn leaf() -> u8 { /* hidden() */ 1 }
"##;

    fn files() -> Vec<(String, String)> {
        vec![("src/shapes.rs".to_string(), FIXTURE.to_string())]
    }

    fn def<'a>(ce: &'a CodeEdges, fqn: &str) -> usize {
        ce.defs
            .iter()
            .position(|d| d.fqn == fqn)
            .unwrap_or_else(|| {
                panic!(
                    "no def {fqn}: {:?}",
                    ce.defs.iter().map(|d| &d.fqn).collect::<Vec<_>>()
                )
            })
    }
    fn has<'a>(ce: &'a CodeEdges, from: Node, rel: &str, to: Node) -> Option<&'a EdgeRec> {
        ce.edges
            .iter()
            .find(|e| e.from == from && e.relation == rel && e.to == to)
    }

    #[test]
    fn lexer_skips_comments_strings_raw_strings_and_never_calls_macros() {
        let ce = extract(&files());
        // nothing from comments/strings/macros resolved to an invented def
        assert!(ce
            .defs
            .iter()
            .all(|d| d.name != "not_a_call" && d.name != "hidden" && d.name != "raw_call"));
        let run = def(&ce, "run");
        let leaf = def(&ce, "leaf");
        let e = has(&ce, Node::Def(run), "calls", Node::Def(leaf)).expect("run calls leaf");
        // two call sites collapse into one edge with both lines
        assert_eq!(e.lines.len(), 2, "{e:?}");
        assert_eq!(e.path, "src/shapes.rs");
    }

    #[test]
    fn edges_carry_file_line_and_resolve_by_owner() {
        let ce = extract(&files());
        let (circle_new, square_new) = (def(&ce, "Circle::new"), def(&ce, "Square::new"));
        assert_ne!(
            circle_new, square_new,
            "two `fn new` in different impls stay distinct"
        );
        assert_eq!(ce.defs[circle_new].definition_type, "method");
        let run = def(&ce, "run");
        // Circle::new(...) resolves through the qualifier, not to Square::new
        let e = has(&ce, Node::Def(run), "calls", Node::Def(circle_new))
            .expect("run calls Circle::new");
        assert_eq!(e.lines.len(), 1);
        assert!(has(&ce, Node::Def(run), "calls", Node::Def(square_new)).is_none());
        // self.scale() inside Shape-for-Circle::area resolves by owner
        let area = def(&ce, "<Circle as Shape>::area");
        let scale = def(&ce, "Circle::scale");
        assert!(has(&ce, Node::Def(area), "calls", Node::Def(scale)).is_some());
        // file defines, owner defines_method
        assert!(has(&ce, Node::File(0), "defines", Node::Def(run)).is_some());
        let circle = def(&ce, "Circle");
        assert!(has(&ce, Node::Def(circle), "defines_method", Node::Def(scale)).is_some());
        // definition properties
        assert_eq!(ce.defs[run].definition_type, "function");
        assert!(ce.defs[run].start_line < ce.defs[run].end_line);
    }

    #[test]
    fn implements_extends_and_imports() {
        let ce = extract(&files());
        let (circle, shape, base) = (def(&ce, "Circle"), def(&ce, "Shape"), def(&ce, "Base"));
        assert!(has(&ce, Node::Def(circle), "implements", Node::Def(shape)).is_some());
        assert!(has(&ce, Node::Def(circle), "implements", Node::Def(base)).is_some());
        assert!(has(&ce, Node::Def(shape), "extends", Node::Def(base)).is_some());
        let names: Vec<&str> = ce.imports.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["BTreeMap", "helper", "Thing"]);
        assert_eq!(ce.imports[2].alias, "T");
        assert_eq!(ce.imports[2].import_path, "crate::util::Thing");
        let imports: Vec<_> = ce
            .edges
            .iter()
            .filter(|e| e.relation == "imports")
            .collect();
        assert_eq!(imports.len(), 3);
        assert_eq!(imports[0].lines, vec![2]);
        // unresolved callees (`c.area()` is a method on an unknown receiver but unique -> ok;
        // std calls have no def) never invent definitions
        assert!(ce.defs.iter().all(|d| ce.files.contains(&d.path)));
    }

    #[test]
    fn deterministic() {
        let a = extract(&files());
        let b = extract(&files());
        assert_eq!(a.edges, b.edges);
        assert_eq!(a.defs, b.defs);
    }

    #[test]
    fn vocabulary_is_complete_and_union_has_zero_collision() {
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/ontologies/UNIVERSAL_ONTOLOGY.json"
        ))
        .unwrap();
        let onto = lift_ontology(&parse_surface(Surface::Json, &raw).unwrap()).unwrap();
        assert_eq!(missing_vocabulary(&onto), Vec::<String>::new());
        zero_collision(&[&onto]).expect("zero collision");
        let mut store = OntologyStore::with_ontology_defaults();
        assert!(into_store(&mut store, &[&onto]) >= 4);
    }

    #[test]
    fn lands_in_store_with_file_line_and_survives_seal_and_load() {
        let ce = extract(&files());
        let mut store = OntologyStore::with_ontology_defaults();
        let rep = ce
            .write_to_store(&mut store, "code:t", "git", "demo")
            .unwrap();
        assert_eq!(rep.files, 1);
        assert_eq!(rep.definitions, ce.defs.len());
        assert_eq!(rep.imported_symbols, 3);

        let ids = ce.def_ids("code:t", "git", "demo").unwrap();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "definition ids are unique");

        let run = ids[def(&ce, "run")].clone();
        let leaf = ids[def(&ce, "leaf")].clone();
        let file = CodeEdges::file_id("code:t", "git", "demo", "src/shapes.rs").unwrap();
        let calls = store.relationships_from(&run);
        let to_leaf = calls
            .iter()
            .find(|r| r.to_entity_id == leaf)
            .expect("run -> leaf edge in store");
        assert_eq!(to_leaf.relationship_type, "calls");
        let prop = |name: &str| {
            to_leaf
                .properties
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.value.clone())
        };
        assert_eq!(
            prop("file"),
            Some(PropertyValue::String("src/shapes.rs".into()))
        );
        assert!(matches!(prop("line"), Some(PropertyValue::Number(l)) if l > 0.0));
        let first = store
            .relationships_from(&file)
            .iter()
            .filter(|r| r.relationship_type == "defines")
            .count();
        assert_eq!(first, ce.defs.len());

        // round trip through the sealed lake
        // scratch inside the working tree's target dir, never /tmp
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("code-edges-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::seal_to_dir(&store, &dir).expect("seal");
        let back = crate::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &dir)
            .expect("load")
            .expect("some");
        let before = store.relationships_from(&run).len();
        let after: Vec<_> = back.relationships_from(&run);
        assert_eq!(after.len(), before);
        let e = after
            .iter()
            .find(|r| r.to_entity_id == leaf)
            .expect("edge survives");
        assert_eq!(e.relationship_type, "calls");
        assert_eq!(e.properties, to_leaf.properties);
        assert_eq!(back.edges.len(), store.edges.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_file_entity_as_the_existing_loader() {
        let ce = extract(&files());
        let mut store = OntologyStore::with_ontology_defaults();
        load_codegraph_instances(
            &mut store,
            "code:t",
            "git",
            "demo",
            &[vec![
                "src/shapes.rs".into(),
                "fn".into(),
                "run".into(),
                "1".into(),
                "h".into(),
            ]],
        )
        .unwrap();
        let rows_before = store.rows.len();
        ce.write_to_store(&mut store, "code:t", "git", "demo")
            .unwrap();
        let file = CodeEdges::file_id("code:t", "git", "demo", "src/shapes.rs").unwrap();
        assert!(store.get_row_term("entity", &file).is_some());
        // file row was overwritten in place, not duplicated: only definition + import rows were added
        assert_eq!(
            store.rows.len(),
            rows_before + ce.defs.len() + ce.imports.len()
        );
    }

    #[test]
    fn two_relations_between_one_pair_are_not_lost_and_idempotent() {
        // Circle implements Shape AND a fn in Circle's file... construct pair collision directly:
        let src = "trait A {}\nstruct B;\nimpl A for B {}\n";
        let mut ce = extract(&[("a.rs".to_string(), src.to_string())]);
        let (a, b) = (def(&ce, "A"), def(&ce, "B"));
        ce.edges.push(EdgeRec {
            from: Node::Def(b),
            to: Node::Def(a),
            relation: "calls",
            path: "a.rs".into(),
            lines: vec![9],
        });
        let mut store = OntologyStore::with_ontology_defaults();
        let r1 = ce.write_to_store(&mut store, "s", "git", "r").unwrap();
        let ids = ce.def_ids("s", "git", "r").unwrap();
        let e = store
            .relationships_from(&ids[b])
            .into_iter()
            .find(|r| r.to_entity_id == ids[a])
            .unwrap()
            .clone();
        assert_eq!(e.relationship_type, "implements");
        let rels = e.properties.iter().find(|p| p.name == "relations").unwrap();
        assert_eq!(rels.value, PropertyValue::String("calls,implements".into()));
        let before = store.edges.len();
        let r2 = ce.write_to_store(&mut store, "s", "git", "r").unwrap();
        assert_eq!(r1, r2);
        assert_eq!(store.edges.len(), before);

        let mut tuples = Relationships::new();
        ce.write_to_relationships(&mut tuples, "s", "git", "r")
            .unwrap();
        // tuple face keeps both relations
        assert!(tuples.tuple(&ids[b], "implements", &ids[a]).is_some());
        assert!(tuples.tuple(&ids[b], "calls", &ids[a]).is_some());
        assert_eq!(
            tuples.tuple(&ids[b], "calls", &ids[a]).unwrap().context,
            "a.rs:9"
        );
    }
}
