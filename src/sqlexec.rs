//! sqlexec — the write side of the SQL face: INSERT/UPDATE/DELETE/CREATE/ALTER/DROP over
//! the existing `Table<String, SqlTable>` store (the type `SharedSqlDb` wraps), sharing the
//! SELECT path with `sql_query_rows`. The engine behind the PG wire so Prisma (Langfuse's
//! ORM) can run migrations and persist.
//!
//! GATE: `cargo test -p bedrock sqlexec` — round-trip INSERT→SELECT, UPDATE, DELETE,
//! CREATE TABLE, migration-style ALTER ADD COLUMN. SYNTHETIC until wired to Prisma live.

use crate::{sql_lex, sql_plan_of_tokens, sql_query_rows, SqlTable, SqlValue};
use wirefold::Table;

/// Execute one batch of statements (whitespace-separated, `;`-delimited, no trailing
/// semicolon needed) against the table store. Returns one ExecOut per statement.
/// Statement text is uppercased for verb detection but identifiers keep case.
pub fn exec_batch(db: &mut Table<String, SqlTable>, sql: &str) -> Result<Vec<ExecOut>, String> {
    let mut outs = Vec::new();
    for stmt in split_statements(sql) {
        outs.push(exec_stmt(db, &stmt)?);
    }
    Ok(outs)
}

/// Split SQL text on top-level semicolons (respecting single-quoted strings).
pub fn split_statements(sql: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    for c in sql.chars() {
        if in_str {
            cur.push(c);
            if c == '\'' {
                in_str = false;
            }
        } else if c == '\'' {
            cur.push(c);
            in_str = true;
        } else if c == ';' {
            let t = cur.trim_start().to_string();
            if !t.trim().is_empty() {
                out.push(t);
            }
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    let t = cur.trim_start().to_string();
    if !t.trim().is_empty() {
        out.push(t);
    }
    out
}

#[derive(Debug, PartialEq)]
pub enum ExecOut {
    Rows {
        cols: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    RowCount(i64),
    Ok,
}

// ── tokenizer: quote- and paren-aware, unlike sql_lex (double-quoted idents, '' escapes) ──

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    W(String),
    I(String),
    L(String),
    P(String),
}

/// Lex one statement: words (bare, dots kept), double-quoted identifiers (case preserved),
/// single-quoted literals (`''` unescaped), and `( ) , * = == != <> < > <= >=` punctuation.
fn lex(s: &str) -> Result<Vec<Tok>, String> {
    let ch: Vec<char> = s.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0usize;
    while i < ch.len() {
        let c = ch[i];
        if c.is_whitespace() || c == ';' {
            i += 1;
        } else if c == '\'' || c == '"' {
            let quote = c;
            let mut lit = String::new();
            i += 1;
            let mut closed = false;
            while i < ch.len() {
                if ch[i] == quote {
                    if i + 1 < ch.len() && ch[i + 1] == quote {
                        lit.push(quote);
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    lit.push(ch[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err(format!("unterminated quote in: {s}"));
            }
            toks.push(if quote == '\'' {
                Tok::L(lit)
            } else {
                Tok::I(lit)
            });
        } else if c == '('
            || c == ')'
            || c == ','
            || c == '*'
            || c == '='
            || c == '<'
            || c == '>'
            || c == '!'
        {
            let two = if i + 1 < ch.len() {
                format!("{}{}", ch[i], ch[i + 1])
            } else {
                String::new()
            };
            if two == "<=" || two == ">=" || two == "<>" || two == "!=" || two == "==" {
                toks.push(Tok::P(two));
                i += 2;
            } else {
                toks.push(Tok::P(c.to_string()));
                i += 1;
            }
        } else {
            let mut w = String::new();
            while i < ch.len() {
                let d = ch[i];
                if d.is_whitespace()
                    || d == ';'
                    || d == '\''
                    || d == '"'
                    || d == '('
                    || d == ')'
                    || d == ','
                    || d == '*'
                    || d == '='
                    || d == '<'
                    || d == '>'
                    || d == '!'
                {
                    break;
                }
                w.push(d);
                i += 1;
            }
            toks.push(Tok::W(w));
        }
    }
    Ok(toks)
}

/// Token helpers: keyword match (case-insensitive, bare words only) and identifier text.
fn kw(t: &Tok, w: &str) -> bool {
    matches!(t, Tok::W(s) if s.eq_ignore_ascii_case(w))
}

fn tok_str(t: &Tok) -> Option<String> {
    match t {
        Tok::W(s) | Tok::I(s) => Some(s.clone()),
        _ => None,
    }
}

/// Index of `w`'s matching close paren for the open paren at `open`.
fn match_paren(toks: &[Tok], open: usize) -> Result<usize, String> {
    let mut d = 0i64;
    for (j, t) in toks.iter().enumerate().skip(open) {
        if *t == Tok::P("(".to_string()) {
            d += 1;
        } else if *t == Tok::P(")".to_string()) {
            d -= 1;
            if d == 0 {
                return Ok(j);
            }
            if d < 0 {
                break;
            }
        }
    }
    Err("unbalanced parentheses".to_string())
}

/// First depth-0 occurrence of a keyword.
fn find_depth0(toks: &[Tok], w: &str) -> Option<usize> {
    let mut d = 0i64;
    for (i, t) in toks.iter().enumerate() {
        if *t == Tok::P("(".to_string()) {
            d += 1;
        } else if *t == Tok::P(")".to_string()) {
            d -= 1;
        }
        if d == 0 && kw(t, w) {
            return Some(i);
        }
    }
    None
}

/// Split a token slice on depth-0 commas.
fn split_top_commas(toks: &[Tok]) -> Vec<Vec<Tok>> {
    let mut out: Vec<Vec<Tok>> = Vec::new();
    let mut cur: Vec<Tok> = Vec::new();
    let mut d = 0i64;
    for t in toks {
        if *t == Tok::P("(".to_string()) {
            d += 1;
        } else if *t == Tok::P(")".to_string()) {
            d -= 1;
            if d < 0 {
                d = 0;
            }
        }
        if d == 0 && *t == Tok::P(",".to_string()) {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(t.clone());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// usize→i64 without panicking paths.
fn as_count(n: usize) -> i64 {
    if n <= i64::MAX as usize {
        n as i64
    } else {
        i64::MAX
    }
}

/// Render a stored value for `ExecOut::Rows`.
fn render(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => String::new(),
        SqlValue::Num(n) => n.to_string(),
        SqlValue::Real(f) => f.to_string(),
        SqlValue::Str(s) => s.clone(),
        SqlValue::Bool(b) => b.to_string(),
        SqlValue::Blob(_) => "<blob>".to_string(),
    }
}

/// One literal token to a stored value: DEFAULT/NULL → Null, TRUE/FALSE → Bool, int → Num,
/// float → Real, quoted → Str, bare word → Str.
fn val_of(t: &Tok) -> Result<SqlValue, String> {
    match t {
        Tok::L(s) => Ok(SqlValue::Str(s.clone())),
        Tok::I(s) => Ok(SqlValue::Str(s.clone())),
        Tok::W(s) => {
            if s.eq_ignore_ascii_case("null") || s.eq_ignore_ascii_case("default") {
                Ok(SqlValue::Null)
            } else if s.eq_ignore_ascii_case("true") {
                Ok(SqlValue::Bool(true))
            } else if s.eq_ignore_ascii_case("false") {
                Ok(SqlValue::Bool(false))
            } else if let Ok(n) = s.parse::<i64>() {
                Ok(SqlValue::Num(n))
            } else if let Ok(f) = s.parse::<f64>() {
                Ok(SqlValue::Real(f))
            } else {
                Ok(SqlValue::Str(s.clone()))
            }
        }
        Tok::P(p) => Err(format!("unexpected token '{p}' where a value was expected")),
    }
}

// ── WHERE expression evaluator: AND/OR chains, IS [NOT] NULL, [NOT] IN, [NOT] LIKE, comparisons ──

#[derive(Clone, Copy, Debug)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

#[derive(Clone, Debug)]
enum Expr {
    Cmp {
        col: String,
        op: CmpOp,
        lit: SqlValue,
    },
    IsNull {
        col: String,
        neg: bool,
    },
    In {
        col: String,
        lits: Vec<SqlValue>,
        neg: bool,
    },
    Like {
        col: String,
        pat: String,
        neg: bool,
    },
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

struct ExprParser<'a> {
    t: &'a [Tok],
    i: usize,
}

impl<'a> ExprParser<'a> {
    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut parts = vec![self.parse_and()?];
        while self.i < self.t.len() && kw(&self.t[self.i], "OR") {
            self.i += 1;
            parts.push(self.parse_and()?);
        }
        if parts.len() == 1 {
            Ok(parts.swap_remove(0))
        } else {
            Ok(Expr::Or(parts))
        }
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut parts = vec![self.parse_atom()?];
        while self.i < self.t.len() && kw(&self.t[self.i], "AND") {
            self.i += 1;
            parts.push(self.parse_atom()?);
        }
        if parts.len() == 1 {
            Ok(parts.swap_remove(0))
        } else {
            Ok(Expr::And(parts))
        }
    }

    fn parse_atom(&mut self) -> Result<Expr, String> {
        if self.i < self.t.len() && kw(&self.t[self.i], "NOT") {
            let nxt = self.t.get(self.i + 1);
            let not_in_like = nxt.is_some_and(|n| kw(n, "NULL") || kw(n, "LIKE") || kw(n, "IN"));
            if !not_in_like {
                self.i += 1;
                return Ok(Expr::Not(Box::new(self.parse_atom()?)));
            }
        }
        let col = tok_str(self.t.get(self.i).ok_or("empty condition")?)
            .ok_or("expected column name in condition")?;
        self.i += 1;
        let t = self.t.get(self.i).ok_or("truncated condition")?;
        if kw(t, "IS") {
            self.i += 1;
            let mut neg = false;
            if self.i < self.t.len() && kw(&self.t[self.i], "NOT") {
                neg = true;
                self.i += 1;
            }
            if self.i < self.t.len() && kw(&self.t[self.i], "NULL") {
                self.i += 1;
                Ok(Expr::IsNull { col, neg })
            } else {
                Err("expected NULL after IS".to_string())
            }
        } else if kw(t, "LIKE") {
            self.i += 1;
            let pat = match self.t.get(self.i) {
                Some(Tok::L(p)) => p.clone(),
                _ => return Err("expected string literal after LIKE".to_string()),
            };
            self.i += 1;
            Ok(Expr::Like {
                col,
                pat,
                neg: false,
            })
        } else if kw(t, "IN") {
            self.i += 1;
            self.in_list(col, false)
        } else if kw(t, "NOT") {
            self.i += 1;
            let t2 = self.t.get(self.i).ok_or("expected LIKE or IN after NOT")?;
            if kw(t2, "LIKE") {
                self.i += 1;
                let pat = match self.t.get(self.i) {
                    Some(Tok::L(p)) => p.clone(),
                    _ => return Err("expected string literal after LIKE".to_string()),
                };
                self.i += 1;
                Ok(Expr::Like {
                    col,
                    pat,
                    neg: true,
                })
            } else if kw(t2, "IN") {
                self.i += 1;
                self.in_list(col, true)
            } else {
                Err("expected LIKE or IN after NOT".to_string())
            }
        } else if let Tok::P(p) = t {
            let op = match p.as_str() {
                "=" | "==" => CmpOp::Eq,
                "!=" | "<>" => CmpOp::Ne,
                "<" => CmpOp::Lt,
                ">" => CmpOp::Gt,
                "<=" => CmpOp::Le,
                ">=" => CmpOp::Ge,
                _ => return Err(format!("unsupported operator '{p}' in condition")),
            };
            self.i += 1;
            let lit = val_of(self.t.get(self.i).ok_or("missing literal after operator")?)?;
            self.i += 1;
            Ok(Expr::Cmp { col, op, lit })
        } else {
            Err(format!("unsupported condition on column '{col}'"))
        }
    }

    fn in_list(&mut self, col: String, neg: bool) -> Result<Expr, String> {
        let open = self.i;
        if self.t.get(open) != Some(&Tok::P("(".to_string())) {
            return Err("expected '(' after IN".to_string());
        }
        let close = match_paren(self.t, open)?;
        let mut lits = Vec::new();
        for g in split_top_commas(&self.t[open + 1..close]) {
            if g.len() != 1 {
                return Err("IN list entries must be single literals".to_string());
            }
            lits.push(val_of(&g[0])?);
        }
        self.i = close + 1;
        Ok(Expr::In { col, lits, neg })
    }
}

fn parse_expr(toks: &[Tok]) -> Result<Expr, String> {
    let mut p = ExprParser { t: toks, i: 0 };
    let e = p.parse_or()?;
    if p.i < p.t.len() {
        return Err(format!(
            "unexpected token in WHERE clause at position {}",
            p.i
        ));
    }
    Ok(e)
}

fn num_of(v: &SqlValue) -> Option<f64> {
    match v {
        SqlValue::Num(n) => Some(*n as f64),
        SqlValue::Real(f) => Some(*f),
        SqlValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        SqlValue::Str(s) => s.parse::<f64>().ok(),
        SqlValue::Null => None,
        SqlValue::Blob(_) => None,
    }
}

fn ord_of(a: &SqlValue, b: &SqlValue) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (SqlValue::Num(x), SqlValue::Num(y)) => Some(x.cmp(y)),
        (SqlValue::Real(x), SqlValue::Real(y)) => x.partial_cmp(y),
        (SqlValue::Str(x), SqlValue::Str(y)) => Some(x.cmp(y)),
        (SqlValue::Bool(x), SqlValue::Bool(y)) => Some(x.cmp(y)),
        (SqlValue::Null, SqlValue::Null) => Some(std::cmp::Ordering::Equal),
        _ => {
            let x = num_of(a)?;
            let y = num_of(b)?;
            x.partial_cmp(&y)
        }
    }
}

fn cmp_op_holds(op: CmpOp, o: Option<std::cmp::Ordering>) -> bool {
    use std::cmp::Ordering::*;
    match (op, o) {
        (CmpOp::Eq, Some(Equal)) => true,
        (CmpOp::Ne, Some(Equal)) => false,
        (CmpOp::Ne, Some(_)) => true,
        (CmpOp::Lt, Some(Less)) => true,
        (CmpOp::Gt, Some(Greater)) => true,
        (CmpOp::Le, Some(Less | Equal)) => true,
        (CmpOp::Ge, Some(Greater | Equal)) => true,
        _ => false,
    }
}

fn like_holds(text: &str, pat: &str) -> bool {
    let parts: Vec<&str> = pat.split('%').collect();
    if parts.len() == 1 {
        return text == pat;
    }
    let mut rest = text;
    if let Some(first) = parts.first() {
        if let Some(r) = rest.strip_prefix(first) {
            rest = r;
        } else {
            return false;
        }
    }
    let last = parts.len().saturating_sub(1);
    for mid in parts.iter().take(last).skip(1) {
        if mid.is_empty() {
            continue;
        }
        match rest.find(mid) {
            Some(p) => rest = &rest[p + mid.len()..],
            None => return false,
        }
    }
    match parts.last() {
        Some(l) => rest.ends_with(l),
        None => false,
    }
}

fn eval_expr(e: &Expr, get: &dyn Fn(&str) -> Option<SqlValue>) -> bool {
    match e {
        Expr::Cmp { col, op, lit } => match get(col) {
            Some(cell) => cmp_op_holds(*op, ord_of(&cell, lit)),
            None => false,
        },
        Expr::IsNull { col, neg } => {
            let is_null = matches!(get(col), Some(SqlValue::Null) | None);
            if *neg {
                !is_null
            } else {
                is_null
            }
        }
        Expr::In { col, lits, neg } => match get(col) {
            Some(cell) => {
                let hit = lits
                    .iter()
                    .any(|l| cmp_op_holds(CmpOp::Eq, ord_of(&cell, l)));
                if *neg {
                    !hit
                } else {
                    hit
                }
            }
            None => false,
        },
        Expr::Like { col, pat, neg } => match get(col) {
            Some(cell) => {
                let hit = like_holds(&render(&cell), pat);
                if *neg {
                    !hit
                } else {
                    hit
                }
            }
            None => false,
        },
        Expr::Not(inner) => !eval_expr(inner, get),
        Expr::And(parts) => parts.iter().all(|p| eval_expr(p, get)),
        Expr::Or(parts) => parts.iter().any(|p| eval_expr(p, get)),
    }
}

/// Column lookup: exact, then case-insensitive fallback.
fn col_lookup(cols: &[String], name: &str) -> Option<usize> {
    cols.iter()
        .position(|c| c == name)
        .or_else(|| cols.iter().position(|c| c.eq_ignore_ascii_case(name)))
}

// ── dispatch ──

// ── INSERT fast path ──
//
// The tokenizer allocates a `String` per token and the generic INSERT path then rebuilds a row
// vector per row through `split_top_commas`. Measured on the PG-wire face: 1M rows of 96 B took
// 11.2 s (~90k rows/s) at ~95 % of one core regardless of statement size, i.e. the cost is
// per-row parse/allocation, not I/O or round trips. This path walks the statement text once for
// `INSERT INTO <table> VALUES (...),(...)` — no `Tok` vector. Stage only the newly parsed row
// vectors and move them into the table after full validation, so a failed tuple never mutates
// the registry or consumes row ids. Other shapes still go to the generic path.

struct Cursor<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Cursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s: s.as_bytes(),
            i: 0,
        }
    }
    fn skip_ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] as char).is_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, b: u8) -> bool {
        self.skip_ws();
        if self.i < self.s.len() && self.s[self.i] == b {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.s.get(self.i).copied()
    }
    /// A bare word (identifier, number, NULL, TRUE …).
    fn word(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let start = self.i;
        while self.i < self.s.len() {
            let c = self.s[self.i] as char;
            if c.is_alphanumeric()
                || c == '_'
                || c == '.'
                || c == '-'
                || c == '+'
                || c == 'e'
                || c == 'E'
            {
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == start {
            None
        } else {
            Some(std::str::from_utf8(&self.s[start..self.i]).ok()?)
        }
    }
    /// A single-quoted literal, with `''` as the escaped quote.
    fn quoted(&mut self) -> Option<String> {
        if !self.eat(b'\'') {
            return None;
        }
        let mut out = String::new();
        loop {
            if self.i >= self.s.len() {
                return None;
            }
            let c = self.s[self.i];
            if c == b'\'' {
                if self.s.get(self.i + 1) == Some(&b'\'') {
                    out.push('\'');
                    self.i += 2;
                    continue;
                }
                self.i += 1;
                return Some(out);
            }
            let start = self.i;
            while self.i < self.s.len() && self.s[self.i] != b'\'' {
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.s[start..self.i]).ok()?);
        }
    }
    fn value(&mut self) -> Option<SqlValue> {
        if self.peek() == Some(b'\'') {
            return self.quoted().map(SqlValue::Str);
        }
        let w = self.word()?;
        if w.eq_ignore_ascii_case("null") || w.eq_ignore_ascii_case("default") {
            return Some(SqlValue::Null);
        }
        if w.eq_ignore_ascii_case("true") {
            return Some(SqlValue::Bool(true));
        }
        if w.eq_ignore_ascii_case("false") {
            return Some(SqlValue::Bool(false));
        }
        if let Ok(n) = w.parse::<i64>() {
            return Some(SqlValue::Num(n));
        }
        if let Ok(f) = w.parse::<f64>() {
            return Some(SqlValue::Real(f));
        }
        Some(SqlValue::Str(w.to_string()))
    }
}

/// Publish already-shaped rows into the existing table only after the complete
/// statement has been admitted. No whole-table clone, second store or undo log:
/// the newly parsed row vectors move directly into the native Wirefold table.
fn publish_insert(
    db: &mut Table<String, SqlTable>,
    name: String,
    rows: Vec<Vec<SqlValue>>,
) -> Result<ExecOut, String> {
    let table = db
        .get(&name)
        .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
    if rows.is_empty() || rows.iter().any(|row| row.len() != table.columns.len()) {
        return Err("malformed INSERT rows".into());
    }
    let n = u64::try_from(rows.len()).map_err(|_| "INSERT row count exceeds u64")?;
    if table.next_id.checked_add(n).is_none() {
        return Err("INSERT row id range overflow".into());
    }
    let mut table = db
        .remove(&name)
        .expect("validated table, exclusive registry borrow");
    for row in rows {
        table.insert(row);
    }
    db.insert_with(name, table, |_o, n| n);
    Ok(ExecOut::RowCount(as_count(n as usize)))
}

fn exec_insert_fast(
    db: &mut Table<String, SqlTable>,
    stmt: &str,
) -> Option<Result<ExecOut, String>> {
    let mut c = Cursor::new(stmt);
    let verb = c.word()?;
    if !verb.eq_ignore_ascii_case("insert") {
        return None;
    }
    let into = c.word()?;
    if !into.eq_ignore_ascii_case("into") {
        return None;
    }
    let name = c.word()?.to_string();
    // A column list (or anything that is not VALUES) goes to the generic path.
    let kw = c.word()?;
    if !kw.eq_ignore_ascii_case("values") {
        return None;
    }
    let ncols = match db.get(&name) {
        Some(t) => t.columns.len(),
        None => return Some(Err(format!("relation \"{name}\" does not exist"))),
    };
    let mut rows = Vec::new();
    loop {
        if !c.eat(b'(') {
            return Some(Err(format!("malformed INSERT tuple: {stmt}")));
        }
        let mut row: Vec<SqlValue> = Vec::with_capacity(ncols);
        loop {
            match c.value() {
                Some(v) => row.push(v),
                None => return Some(Err(format!("malformed INSERT value: {stmt}"))),
            }
            if c.eat(b',') {
                continue;
            }
            if c.eat(b')') {
                break;
            }
            return Some(Err(format!("malformed INSERT tuple: {stmt}")));
        }
        if row.len() != ncols {
            return Some(Err(format!("column/value count mismatch: {stmt}")));
        }
        rows.push(row);
        if c.eat(b',') {
            continue;
        }
        break;
    }
    if c.peek().is_some() {
        return Some(Err(format!("unsupported INSERT suffix: {stmt}")));
    }
    Some(publish_insert(db, name, rows))
}

fn exec_stmt(db: &mut Table<String, SqlTable>, stmt: &str) -> Result<ExecOut, String> {
    if let Some(fast) = exec_insert_fast(db, stmt) {
        return fast;
    }
    match lex(stmt) {
        Ok(toks) => exec_toks(db, &toks, stmt),
        Err(e) => {
            eprintln!(
                "SQLEXEC lex error ({e}): {}",
                stmt.chars().take(120).collect::<String>()
            );
            Err(e)
        }
    }
}

fn exec_toks(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let verb = match toks.first() {
        Some(Tok::W(w)) => w.to_uppercase(),
        _ => return Err(format!("unsupported statement: {stmt}")),
    };
    match verb.as_str() {
        "SELECT" => exec_select(db, toks, stmt),
        "CREATE" => {
            if toks.get(1).is_some_and(|t| kw(t, "TABLE")) {
                exec_create_table(db, toks, stmt)
            } else {
                Ok(ExecOut::Ok) // INDEX / EXTENSION / TYPE / … — migration chatter
            }
        }
        "ALTER" => exec_alter(db, toks, stmt),
        "DROP" => {
            if toks.get(1).is_some_and(|t| kw(t, "TABLE")) {
                exec_drop_table(db, toks)
            } else {
                Ok(ExecOut::Ok)
            }
        }
        "INSERT" => exec_insert(db, toks, stmt),
        "UPDATE" => exec_update(db, toks, stmt),
        "DELETE" => exec_delete(db, toks, stmt),
        "SET" | "BEGIN" | "START" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE"
        | "GRANT" | "REVOKE" | "NOTIFY" | "LISTEN" | "COMMENT" | "DO" | "LOCK" | "ANALYZE"
        | "VACUUM" | "REINDEX" | "DISCARD" | "UNLISTEN" | "RESET" | "SECURITY" => Ok(ExecOut::Ok),
        _ => {
            eprintln!(
                "SQLEXEC unsupported: {}",
                stmt.chars().take(120).collect::<String>()
            );
            Err(format!("unsupported statement: {verb}"))
        }
    }
}

// ── SELECT ──

fn exec_select(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    // EXISTS(SELECT …) — evaluate the subquery, answer one boolean row. Only when the
    // subquery IS the whole statement tail (`SELECT EXISTS (…)`); a longer list
    // (`EXISTS(…), version(), …`) belongs to scalar_select.
    if toks.len() > 2 && kw(&toks[1], "EXISTS") && toks[2] == Tok::P("(".to_string()) {
        let close = match_paren(toks, 2)?;
        if close + 1 == toks.len() {
            let inner = exec_toks(db, &toks[3..close], "EXISTS subquery")?;
            let hit = match inner {
                ExecOut::Rows { rows, .. } => !rows.is_empty(),
                ExecOut::RowCount(n) => n > 0,
                ExecOut::Ok => false,
            };
            return Ok(ExecOut::Rows {
                cols: vec!["exists".to_string()],
                rows: vec![vec![hit.to_string()]],
            });
        }
    }
    let Some(fi) = find_depth0(toks, "FROM") else {
        return scalar_select(db, &split_top_commas(&toks[1..]));
    };
    let items = split_top_commas(&toks[1..fi]);
    let name = tok_str(toks.get(fi + 1).ok_or("missing table name after FROM")?)
        .ok_or("missing table name after FROM")?;
    // WHERE region: after the table reference (+ optional alias), cut at ORDER/GROUP/LIMIT/OFFSET/RETURNING.
    let mut w = fi + 2;
    if toks.get(w).is_some_and(|t| kw(t, "AS")) {
        w += 2;
    } else if matches!(toks.get(w), Some(Tok::W(_))) && !find_clause_start(toks, w) {
        w += 1;
    }
    let (wh, limit) = where_and_limit(toks, w);

    if name == "information_schema.tables" || name == "information_schema.columns" {
        return exec_info_schema(db, &name, &items, wh, limit);
    }
    // pg_catalog virtualization: the few catalog tables Prisma's migrate-deploy probes.
    if let Some(cat) = pg_catalog_table(db, &name) {
        let e = wh.map(parse_expr).transpose()?;
        let mut kept: Vec<&Vec<SqlValue>> = cat
            .rows
            .iter()
            .filter(|(_, row)| {
                let cs = &cat.columns;
                match &e {
                    Some(ex) => eval_expr(ex, &|c| col_lookup(cs, c).map(|i| row[i].clone())),
                    None => true,
                }
            })
            .map(|(_, row)| row)
            .collect();
        if let Some(n) = limit {
            kept.truncate(n);
        }
        let (names, projs) = project_indices(&items, &cat.columns)?;
        let rows = kept.iter().map(|row| project_row(row, &projs)).collect();
        return Ok(ExecOut::Rows { cols: names, rows });
    }
    let is_agg = items.iter().any(|it| {
        it.len() >= 2
            && matches!(&it[0], Tok::W(s)
                if s.eq_ignore_ascii_case("count") || s.eq_ignore_ascii_case("sum")
                    || s.eq_ignore_ascii_case("max") || s.eq_ignore_ascii_case("min")
                    || s.eq_ignore_ascii_case("avg"))
            && it[1] == Tok::P("(".to_string())
    });
    if is_agg {
        // The existing analytical path: sql_lex + sql_plan_of_tokens + sql_query_rows.
        // sql_lex leaves double quotes inside word tokens, so unquote the table name.
        let lexed = sql_lex(stmt);
        if let Some((tname, q)) = sql_plan_of_tokens(&lexed) {
            let tname = tname.trim_matches('"').to_string();
            let table = db
                .get(&tname)
                .ok_or_else(|| format!("relation \"{tname}\" does not exist"))?;
            let (cols, rows) = sql_query_rows(table, &q);
            return Ok(ExecOut::Rows { cols, rows });
        }
        return Ok(ExecOut::Rows {
            cols: vec!["count".to_string()],
            rows: vec![vec!["0".to_string()]],
        });
    }
    // Plain row projection through the richer evaluator.
    let table = db
        .get(&name)
        .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
    let e = match wh {
        Some(wt) => Some(parse_expr(wt)?),
        None => None,
    };
    let mut kept: Vec<&Vec<SqlValue>> = table
        .rows
        .iter()
        .filter(|(_, row)| {
            let cols = &table.columns;
            match &e {
                Some(ex) => eval_expr(ex, &|c| col_lookup(cols, c).map(|i| row[i].clone())),
                None => true,
            }
        })
        .map(|(_, row)| row)
        .collect();
    if let Some(n) = limit {
        kept.truncate(n);
    }
    let (cols, idxs) = project_indices(&items, &table.columns)?;
    let rows = kept.iter().map(|row| project_row(row, &idxs)).collect();
    Ok(ExecOut::Rows { cols, rows })
}

fn find_clause_start(toks: &[Tok], from: usize) -> bool {
    let mut d = 0i64;
    for t in toks.iter().skip(from) {
        if *t == Tok::P("(".to_string()) {
            d += 1;
        } else if *t == Tok::P(")".to_string()) {
            d -= 1;
        }
        if d == 0
            && (kw(t, "WHERE")
                || kw(t, "ORDER")
                || kw(t, "GROUP")
                || kw(t, "LIMIT")
                || kw(t, "OFFSET")
                || kw(t, "RETURNING"))
        {
            return true;
        }
    }
    false
}

/// WHERE token slice (if any) and LIMIT value (if any) starting the scan at `from`.
fn where_and_limit(toks: &[Tok], from: usize) -> (Option<&[Tok]>, Option<usize>) {
    let mut limit = None;
    let wi = {
        let mut d = 0i64;
        let mut found = None;
        for (i, t) in toks.iter().enumerate().skip(from) {
            if *t == Tok::P("(".to_string()) {
                d += 1;
            } else if *t == Tok::P(")".to_string()) {
                d -= 1;
            }
            if d != 0 {
                continue;
            }
            if kw(t, "WHERE") {
                found = Some(i);
                break;
            }
            if kw(t, "LIMIT") {
                limit = toks
                    .get(i + 1)
                    .and_then(tok_str)
                    .and_then(|s| s.parse().ok());
            }
        }
        found
    };
    let Some(wi) = wi else {
        return (None, limit);
    };
    let mut end = toks.len();
    let mut d = 0i64;
    for (i, t) in toks.iter().enumerate().skip(wi + 1) {
        if *t == Tok::P("(".to_string()) {
            d += 1;
        } else if *t == Tok::P(")".to_string()) {
            d -= 1;
        }
        if d == 0
            && (kw(t, "ORDER")
                || kw(t, "GROUP")
                || kw(t, "LIMIT")
                || kw(t, "OFFSET")
                || kw(t, "RETURNING"))
        {
            if kw(t, "LIMIT") {
                limit = toks
                    .get(i + 1)
                    .and_then(tok_str)
                    .and_then(|s| s.parse().ok());
            }
            end = i;
            break;
        }
    }
    (Some(&toks[wi + 1..end]), limit)
}

/// `SELECT` with no FROM: bare expressions (`SELECT 1`) and `version()` — one row, one cell per item.
fn scalar_select(db: &mut Table<String, SqlTable>, items: &[Vec<Tok>]) -> Result<ExecOut, String> {
    // Trailing `::type` casts lex as one W("::int…") word and `AS alias` as two tokens —
    // strip both (values render the same in text; casts never change our storage).
    let strip = |it: &[Tok]| -> Vec<Tok> {
        let mut end = it.len();
        if end >= 2 && matches!(&it[end - 2], Tok::W(w) if w.eq_ignore_ascii_case("as")) {
            end -= 2;
        }
        while end >= 1 && matches!(&it[end - 1], Tok::W(w) if w.starts_with("::")) {
            end -= 1;
        }
        it[..end].to_vec()
    };
    let mut cols = Vec::new();
    let mut row = Vec::new();
    for orig in items {
        let alias = if orig.len() >= 2
            && matches!(&orig[orig.len() - 2], Tok::W(w) if w.eq_ignore_ascii_case("as"))
        {
            tok_str(&orig[orig.len() - 1])
        } else {
            None
        };
        let it = strip(orig);
        if it.len() == 3
            && matches!(&it[0], Tok::W(s) if s.eq_ignore_ascii_case("version"))
            && it[1] == Tok::P("(".to_string())
            && it[2] == Tok::P(")".to_string())
        {
            cols.push(alias.unwrap_or_else(|| "version".to_string()));
            row.push("PostgreSQL 16.2 on x86_64-pc-linux-gnu".to_string());
        } else if it.len() == 4
            && matches!(&it[0], Tok::W(s) if s.eq_ignore_ascii_case("current_setting"))
            && it[1] == Tok::P("(".to_string())
            && matches!(&it[2], Tok::L(l) if l == "server_version_num")
            && it[3] == Tok::P(")".to_string())
        {
            cols.push(alias.unwrap_or_else(|| "current_setting".to_string()));
            row.push("160002".to_string());
        } else if it.len() == 4
            && matches!(&it[0], Tok::W(s) if s.eq_ignore_ascii_case("pg_advisory_lock") || s.eq_ignore_ascii_case("pg_advisory_unlock"))
            && it[1] == Tok::P("(".to_string())
            && it[3] == Tok::P(")".to_string())
        {
            // Advisory locks are a no-op under our single-writer model (PG wire compat).
            cols.push(alias.unwrap_or_else(|| "pg_advisory_lock".to_string()));
            row.push(String::new());
        } else if it.len() >= 2 && kw(&it[0], "EXISTS") && it[1] == Tok::P("(".to_string()) {
            // EXISTS(SELECT …) among other scalar items (Prisma's version probe).
            let close = match_paren(&it, 1)?;
            let inner = exec_toks(db, &it[2..close], "EXISTS subquery")?;
            let hit = match inner {
                ExecOut::Rows { rows, .. } => !rows.is_empty(),
                ExecOut::RowCount(n) => n > 0,
                ExecOut::Ok => false,
            };
            cols.push(alias.unwrap_or_else(|| "exists".to_string()));
            row.push(hit.to_string());
        } else if it.len() == 1 {
            let name = match &it[0] {
                Tok::W(s) if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok() => {
                    "?column?".to_string()
                }
                Tok::W(s) => s.clone(),
                Tok::I(s) => s.clone(),
                Tok::L(_) => "?column?".to_string(),
                Tok::P(_) => return Err("unsupported scalar expression".to_string()),
            };
            cols.push(alias.unwrap_or(name));
            row.push(render(&val_of(&it[0])?));
        } else {
            eprintln!(
                "SQLEXEC scalar expr unsupported: {:?}",
                it.iter()
                    .map(|t| tok_str(t).unwrap_or_default())
                    .collect::<Vec<_>>()
            );
            return Err("unsupported scalar expression".to_string());
        }
    }
    Ok(ExecOut::Rows {
        cols,
        rows: vec![row],
    })
}

/// One select-list slot: a column index or a constant literal (`SELECT 1 FROM t`).
enum Proj {
    Col(usize),
    Const(String),
}

/// Resolve a select list into (output names, projections); `*` expands to every column.
fn project_indices(
    items: &[Vec<Tok>],
    cols: &[String],
) -> Result<(Vec<String>, Vec<Proj>), String> {
    let mut names = Vec::new();
    let mut idxs = Vec::new();
    for it in items {
        if it.len() == 1 && it[0] == Tok::P("*".to_string()) {
            for (i, c) in cols.iter().enumerate() {
                names.push(c.clone());
                idxs.push(Proj::Col(i));
            }
        } else if it.len() == 1 {
            let n = tok_str(&it[0]).ok_or("unsupported select item")?;
            match col_lookup(cols, &n) {
                Some(i) => {
                    names.push(n);
                    idxs.push(Proj::Col(i));
                }
                // Not a column: numeric or quoted literal stands as a constant.
                None if matches!(&it[0], Tok::L(_))
                    || matches!(&it[0], Tok::W(s) if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok()) =>
                {
                    names.push("?column?".to_string());
                    idxs.push(Proj::Const(render(&val_of(&it[0])?)));
                }
                None => return Err(format!("column \"{n}\" does not exist")),
            }
        } else {
            return Err("unsupported select item".to_string());
        }
    }
    if names.is_empty() {
        return Err("empty select list".to_string());
    }
    Ok((names, idxs))
}

/// Synthesize the pg_catalog tables Prisma's migrate-deploy probes (pg_namespace,
/// pg_class, pg_attribute, pg_type, pg_index, pg_constraint) from the real table store.
/// Oids are stable per name (FNV-1a | 16384) — enough for `WHERE relname = …` style reads.
fn pg_catalog_table(db: &Table<String, SqlTable>, name: &str) -> Option<SqlTable> {
    let mk = |cols: Vec<&str>, rows: Vec<Vec<SqlValue>>| {
        let mut t = SqlTable::new(cols.into_iter().map(str::to_string).collect());
        for r in rows {
            t.insert(r);
        }
        t
    };
    match name.trim_matches('"') {
        "pg_namespace" => Some(mk(
            vec!["oid", "nspname"],
            vec![
                vec![SqlValue::Num(99), SqlValue::Str("public".to_string())],
                vec![SqlValue::Num(11), SqlValue::Str("pg_catalog".to_string())],
            ],
        )),
        "pg_class" => {
            let mut t = SqlTable::new(vec![
                "oid".to_string(),
                "relname".to_string(),
                "relnamespace".to_string(),
                "relkind".to_string(),
            ]);
            for (n, _) in db.iter() {
                let oid = i64::from(crate::guard::fnv1a32(n.as_bytes()) | 16384);
                t.insert(vec![
                    SqlValue::Num(oid),
                    SqlValue::Str(n.clone()),
                    SqlValue::Num(99),
                    SqlValue::Str("r".to_string()),
                ]);
            }
            Some(t)
        }
        "pg_attribute" => {
            let mut t = SqlTable::new(vec![
                "attrelid".to_string(),
                "attname".to_string(),
                "attnum".to_string(),
                "atttypid".to_string(),
                "attnotnull".to_string(),
            ]);
            for (n, tab) in db.iter() {
                let oid = i64::from(crate::guard::fnv1a32(n.as_bytes()) | 16384);
                for (i, c) in tab.columns.iter().enumerate() {
                    t.insert(vec![
                        SqlValue::Num(oid),
                        SqlValue::Str(c.clone()),
                        SqlValue::Num(i as i64 + 1),
                        SqlValue::Num(25),
                        SqlValue::Bool(false),
                    ]);
                }
            }
            Some(t)
        }
        "pg_type" => Some(mk(
            vec!["oid", "typname"],
            vec![
                vec![SqlValue::Num(25), SqlValue::Str("text".to_string())],
                vec![SqlValue::Num(23), SqlValue::Str("int4".to_string())],
                vec![SqlValue::Num(20), SqlValue::Str("int8".to_string())],
                vec![SqlValue::Num(16), SqlValue::Str("bool".to_string())],
                vec![SqlValue::Num(701), SqlValue::Str("float8".to_string())],
                vec![
                    SqlValue::Num(1184),
                    SqlValue::Str("timestamptz".to_string()),
                ],
            ],
        )),
        "pg_index" => Some(SqlTable::new(vec![
            "indexrelid".to_string(),
            "indrelid".to_string(),
        ])),
        "pg_constraint" => Some(SqlTable::new(vec![
            "oid".to_string(),
            "conrelid".to_string(),
        ])),
        _ => None,
    }
}

/// Render one row under a projection list.
fn project_row(row: &[SqlValue], idxs: &[Proj]) -> Vec<String> {
    idxs.iter()
        .map(|p| match p {
            Proj::Col(i) => render(&row[*i]),
            Proj::Const(s) => s.clone(),
        })
        .collect()
}

/// information_schema virtualization, routed before real-table lookup.
fn exec_info_schema(
    db: &Table<String, SqlTable>,
    name: &str,
    items: &[Vec<Tok>],
    wh: Option<&[Tok]>,
    limit: Option<usize>,
) -> Result<ExecOut, String> {
    let which = name
        .strip_prefix("information_schema.")
        .ok_or("bad information_schema name")?;
    let mut names: Vec<String> = db.iter().map(|(k, _)| k.to_string()).collect();
    names.sort();
    let cols: Vec<String>;
    let mut rows: Vec<Vec<SqlValue>> = Vec::new();
    if which == "tables" {
        cols = vec![
            "table_catalog".to_string(),
            "table_schema".to_string(),
            "table_name".to_string(),
            "table_type".to_string(),
        ];
        for n in &names {
            rows.push(vec![
                SqlValue::Str("db".to_string()),
                SqlValue::Str("public".to_string()),
                SqlValue::Str(n.clone()),
                SqlValue::Str("BASE TABLE".to_string()),
            ]);
        }
    } else if which == "columns" {
        cols = vec![
            "table_catalog".to_string(),
            "table_schema".to_string(),
            "table_name".to_string(),
            "column_name".to_string(),
            "ordinal_position".to_string(),
            "data_type".to_string(),
            "is_nullable".to_string(),
        ];
        for n in &names {
            if let Some(t) = db.get(n) {
                for (p, c) in t.columns.iter().enumerate() {
                    rows.push(vec![
                        SqlValue::Str("db".to_string()),
                        SqlValue::Str("public".to_string()),
                        SqlValue::Str(n.clone()),
                        SqlValue::Str(c.clone()),
                        SqlValue::Num(as_count(p).saturating_add(1)),
                        SqlValue::Str("text".to_string()),
                        SqlValue::Str("YES".to_string()),
                    ]);
                }
            }
        }
    } else {
        return Err(format!("unsupported information_schema relation: {which}"));
    }
    let e = match wh {
        Some(wt) => Some(parse_expr(wt)?),
        None => None,
    };
    let mut kept: Vec<Vec<SqlValue>> = rows
        .into_iter()
        .filter(|row| {
            let c = &cols;
            match &e {
                Some(ex) => eval_expr(ex, &|n| col_lookup(c, n).map(|i| row[i].clone())),
                None => true,
            }
        })
        .collect();
    if let Some(n) = limit {
        kept.truncate(n);
    }
    let (names, idxs) = project_indices(items, &cols)?;
    let out = kept.iter().map(|row| project_row(row, &idxs)).collect();
    Ok(ExecOut::Rows {
        cols: names,
        rows: out,
    })
}

// ── CREATE TABLE ──

fn exec_create_table(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let bad = || format!("malformed CREATE TABLE: {stmt}");
    let mut i = 2usize;
    let if_not_exists = toks.get(i).is_some_and(|t| kw(t, "IF"))
        && toks.get(i + 1).is_some_and(|t| kw(t, "NOT"))
        && toks.get(i + 2).is_some_and(|t| kw(t, "EXISTS"));
    if if_not_exists {
        i += 3;
    }
    let name = tok_str(toks.get(i).ok_or_else(bad)?).ok_or_else(bad)?;
    let open = toks
        .iter()
        .skip(i + 1)
        .position(|t| *t == Tok::P("(".to_string()))
        .map(|p| p + i + 1)
        .ok_or_else(bad)?;
    let close = match_paren(toks, open).map_err(|_| bad())?;
    let mut columns: Vec<String> = Vec::new();
    for def in split_top_commas(&toks[open + 1..close]) {
        let first = def.first().ok_or_else(bad)?;
        if let Tok::W(w) = first {
            let u = w.to_uppercase();
            if matches!(
                u.as_str(),
                "PRIMARY" | "FOREIGN" | "CONSTRAINT" | "UNIQUE" | "CHECK" | "INDEX" | "EXCLUDE"
            ) {
                continue;
            }
        }
        let col = tok_str(first).ok_or_else(bad)?;
        columns.push(col);
    }
    if columns.is_empty() {
        return Err(bad());
    }
    if db.get(&name).is_some() {
        if if_not_exists {
            return Ok(ExecOut::Ok);
        }
        return Err(format!("relation \"{name}\" already exists"));
    }
    db.insert_with(name, SqlTable::new(columns), |_old, new| new);
    Ok(ExecOut::Ok)
}

// ── ALTER TABLE ──

fn exec_alter(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let bad = |m: &str| format!("malformed ALTER TABLE ({m}): {stmt}");
    if !toks.get(1).is_some_and(|t| kw(t, "TABLE")) {
        return Ok(ExecOut::Ok); // ALTER INDEX / ALTER SEQUENCE — chatter
    }
    let name =
        tok_str(toks.get(2).ok_or_else(|| bad("no table"))?).ok_or_else(|| bad("no table"))?;
    let i = 3usize;
    let act = toks.get(i).ok_or_else(|| bad("no action"))?;
    if kw(act, "ALTER") {
        return Ok(ExecOut::Ok); // ALTER COLUMN … TYPE — untyped storage
    }
    if kw(act, "ADD") {
        let mut j = i + 1;
        if toks.get(j).is_some_and(|t| kw(t, "COLUMN")) {
            j += 1;
        }
        if let Some(Tok::W(w)) = toks.get(j) {
            let u = w.to_uppercase();
            if matches!(
                u.as_str(),
                "CONSTRAINT" | "PRIMARY" | "FOREIGN" | "UNIQUE" | "CHECK" | "INDEX" | "EXCLUDE"
            ) {
                return Ok(ExecOut::Ok);
            }
        }
        if toks.get(j).is_some_and(|t| kw(t, "IF"))
            && toks.get(j + 1).is_some_and(|t| kw(t, "NOT"))
            && toks.get(j + 2).is_some_and(|t| kw(t, "EXISTS"))
        {
            let col = tok_str(toks.get(j + 3).ok_or_else(|| bad("no column"))?)
                .ok_or_else(|| bad("no column"))?;
            let mut t = db
                .remove(&name)
                .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
            if col_lookup(&t.columns, &col).is_some() {
                db.insert_with(name, t, |_o, n| n);
                return Ok(ExecOut::Ok);
            }
            t.columns.push(col);
            rewrite_rows(&mut t, |row| row.push(SqlValue::Null));
            db.insert_with(name, t, |_o, n| n);
            return Ok(ExecOut::Ok);
        }
        let col = tok_str(toks.get(j).ok_or_else(|| bad("no column"))?)
            .ok_or_else(|| bad("no column"))?;
        let mut t = db
            .remove(&name)
            .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
        t.columns.push(col);
        rewrite_rows(&mut t, |row| row.push(SqlValue::Null));
        db.insert_with(name, t, |_o, n| n);
        return Ok(ExecOut::Ok);
    }
    if kw(act, "DROP") {
        let mut j = i + 1;
        if toks.get(j).is_some_and(|t| kw(t, "COLUMN")) {
            j += 1;
        }
        let if_exists = toks.get(j).is_some_and(|t| kw(t, "IF"))
            && toks.get(j + 1).is_some_and(|t| kw(t, "EXISTS"));
        if if_exists {
            j += 2;
        }
        let col = tok_str(toks.get(j).ok_or_else(|| bad("no column"))?)
            .ok_or_else(|| bad("no column"))?;
        let mut t = db
            .remove(&name)
            .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
        match col_lookup(&t.columns, &col) {
            Some(idx) => {
                t.columns.remove(idx);
                rewrite_rows(&mut t, |row| {
                    row.remove(idx);
                });
            }
            None => {
                db.insert_with(name.clone(), t, |_o, n| n);
                if if_exists {
                    return Ok(ExecOut::Ok);
                }
                return Err(format!(
                    "column \"{col}\" of relation \"{name}\" does not exist"
                ));
            }
        }
        db.insert_with(name, t, |_o, n| n);
        return Ok(ExecOut::Ok);
    }
    if kw(act, "RENAME") {
        let j = i + 1;
        if toks.get(j).is_some_and(|t| kw(t, "COLUMN")) {
            let a = tok_str(toks.get(j + 1).ok_or_else(|| bad("rename col"))?)
                .ok_or_else(|| bad("rename col"))?;
            if !toks.get(j + 2).is_some_and(|t| kw(t, "TO")) {
                return Err(bad("expected TO"));
            }
            let b = tok_str(toks.get(j + 3).ok_or_else(|| bad("rename col"))?)
                .ok_or_else(|| bad("rename col"))?;
            let mut t = db
                .remove(&name)
                .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
            match col_lookup(&t.columns, &a) {
                Some(idx) => {
                    t.columns[idx] = b;
                    db.insert_with(name, t, |_o, n| n);
                }
                None => {
                    db.insert_with(name.clone(), t, |_o, n| n);
                    return Err(format!(
                        "column \"{a}\" of relation \"{name}\" does not exist"
                    ));
                }
            }
            return Ok(ExecOut::Ok);
        }
        if toks.get(j).is_some_and(|t| kw(t, "TO")) {
            let b = tok_str(toks.get(j + 1).ok_or_else(|| bad("rename table"))?)
                .ok_or_else(|| bad("rename table"))?;
            if let Some(t) = db.remove(&name) {
                db.insert_with(b, t, |_o, n| n);
            } else {
                return Err(format!("relation \"{name}\" does not exist"));
            }
            return Ok(ExecOut::Ok);
        }
        return Err(bad("bad RENAME"));
    }
    Err(bad("unsupported action"))
}

fn rewrite_rows(t: &mut SqlTable, f: impl Fn(&mut Vec<SqlValue>)) {
    let ids: Vec<u64> = t.rows.iter().map(|(k, _)| *k).collect();
    for id in ids {
        if let Some(mut row) = t.rows.remove(&id) {
            f(&mut row);
            t.rows.insert_with(id, row, |_o, n| n);
        }
    }
}

// ── DROP TABLE ──

fn exec_drop_table(db: &mut Table<String, SqlTable>, toks: &[Tok]) -> Result<ExecOut, String> {
    let mut i = 2usize;
    let if_exists = toks.get(i).is_some_and(|t| kw(t, "IF"))
        && toks.get(i + 1).is_some_and(|t| kw(t, "EXISTS"));
    if if_exists {
        i += 2;
    }
    while let Some(t) = toks.get(i) {
        let name = tok_str(t).ok_or("malformed DROP TABLE")?;
        if db.remove(&name).is_none() && !if_exists {
            return Err(format!("table \"{name}\" does not exist"));
        }
        i += 1;
        if toks.get(i).is_some_and(|t| *t == Tok::P(",".to_string())) {
            i += 1;
        } else {
            break;
        }
    }
    Ok(ExecOut::Ok)
}

// ── INSERT ──

fn exec_insert(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let bad = |m: &str| format!("malformed INSERT ({m}): {stmt}");
    if !toks.get(1).is_some_and(|t| kw(t, "INTO")) {
        return Err(bad("expected INTO"));
    }
    let name =
        tok_str(toks.get(2).ok_or_else(|| bad("no table"))?).ok_or_else(|| bad("no table"))?;
    let mut i = 3usize;
    let mut columns: Option<Vec<String>> = None;
    if toks.get(i) == Some(&Tok::P("(".to_string())) {
        let close = match_paren(toks, i).map_err(|_| bad("column list"))?;
        if close == i + 1 || toks.get(close - 1) == Some(&Tok::P(",".into())) {
            return Err(bad("incomplete column list"));
        }
        columns = Some(
            split_top_commas(&toks[i + 1..close])
                .iter()
                .map(|g| {
                    if g.len() != 1 {
                        return Err("malformed INSERT column list");
                    }
                    let f = g.first().ok_or("malformed INSERT column list")?;
                    tok_str(f).ok_or("malformed INSERT column list")
                })
                .collect::<Result<Vec<String>, &str>>()
                .map_err(|_| bad("column list"))?,
        );
        i = close + 1;
    }
    if !toks.get(i).is_some_and(|t| kw(t, "VALUES")) {
        return Err(bad("expected VALUES"));
    }
    i += 1;
    let mut rows: Vec<Vec<SqlValue>> = Vec::new();
    loop {
        if toks.get(i) != Some(&Tok::P("(".to_string())) {
            return Err(bad("expected tuple"));
        }
        let close = match_paren(toks, i).map_err(|_| bad("values"))?;
        if close == i + 1 || toks.get(close - 1) == Some(&Tok::P(",".into())) {
            return Err(bad("incomplete tuple"));
        }
        let mut row: Vec<SqlValue> = Vec::new();
        for g in split_top_commas(&toks[i + 1..close]) {
            if g.len() != 1 {
                return Err(bad("values must be single literals"));
            }
            row.push(val_of(&g[0]).map_err(|_| bad("value"))?);
        }
        rows.push(row);
        i = close + 1;
        if toks.get(i).is_some_and(|t| *t == Tok::P(",".to_string())) {
            i += 1;
        } else {
            break;
        }
    }
    if i != toks.len() {
        return Err(bad("unsupported suffix"));
    }
    let table = db
        .get(&name)
        .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
    if let Some(cols) = columns {
        let mut indices = Vec::with_capacity(cols.len());
        for c in cols {
            let idx = col_lookup(&table.columns, &c)
                .ok_or_else(|| format!("column \"{c}\" of relation \"{name}\" does not exist"))?;
            if indices.contains(&idx) {
                return Err(bad("duplicate column"));
            }
            indices.push(idx);
        }
        if rows.iter().any(|row| row.len() != indices.len()) {
            return Err(bad("column/value count mismatch"));
        }
        let ncols = table.columns.len();
        rows = rows
            .into_iter()
            .map(|row| {
                let mut full = vec![SqlValue::Null; ncols];
                for (idx, v) in indices.iter().copied().zip(row) {
                    full[idx] = v;
                }
                full
            })
            .collect();
    } else if rows.iter().any(|row| row.len() != table.columns.len()) {
        return Err(bad("column/value count mismatch"));
    }
    publish_insert(db, name, rows)
}

// ── UPDATE / DELETE ──

fn exec_update(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let bad = |m: &str| format!("malformed UPDATE ({m}): {stmt}");
    let name =
        tok_str(toks.get(1).ok_or_else(|| bad("no table"))?).ok_or_else(|| bad("no table"))?;
    if !toks.get(2).is_some_and(|t| kw(t, "SET")) {
        return Err(bad("expected SET"));
    }
    let set_end = find_depth0(toks, "WHERE").unwrap_or(toks.len());
    let mut set: Vec<(usize, SqlValue)> = Vec::new();
    {
        let table = db
            .get(&name)
            .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
        for g in split_top_commas(&toks[3..set_end]) {
            if g.len() != 3 || g[1] != Tok::P("=".to_string()) {
                return Err(bad("SET item"));
            }
            let col = tok_str(&g[0]).ok_or_else(|| bad("SET item"))?;
            let v = val_of(&g[2]).map_err(|_| bad("SET value"))?;
            match col_lookup(&table.columns, &col) {
                Some(idx) => set.push((idx, v)),
                None => {
                    return Err(format!(
                        "column \"{col}\" of relation \"{name}\" does not exist"
                    ));
                }
            }
        }
    }
    if set.is_empty() {
        return Err(bad("empty SET"));
    }
    let wh_toks: Option<&[Tok]> = if set_end < toks.len() {
        Some(&toks[set_end + 1..])
    } else {
        None
    };
    let e = match wh_toks {
        Some(w) => Some(parse_expr(w)?),
        None => None,
    };
    let mut table = db
        .remove(&name)
        .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
    let ids: Vec<u64> = table
        .rows
        .iter()
        .filter(|(_, row)| {
            let cols = &table.columns;
            match &e {
                Some(ex) => eval_expr(ex, &|c| col_lookup(cols, c).map(|i| row[i].clone())),
                None => true,
            }
        })
        .map(|(k, _)| *k)
        .collect();
    let n = ids.len();
    for id in ids {
        if let Some(mut row) = table.rows.remove(&id) {
            for (idx, v) in &set {
                if *idx < row.len() {
                    row[*idx] = v.clone();
                }
            }
            table.rows.insert_with(id, row, |_o, nn| nn);
        }
    }
    db.insert_with(name, table, |_o, nn| nn);
    Ok(ExecOut::RowCount(as_count(n)))
}

fn exec_delete(
    db: &mut Table<String, SqlTable>,
    toks: &[Tok],
    stmt: &str,
) -> Result<ExecOut, String> {
    let bad = |m: &str| format!("malformed DELETE ({m}): {stmt}");
    if !toks.get(1).is_some_and(|t| kw(t, "FROM")) {
        return Err(bad("expected FROM"));
    }
    let name =
        tok_str(toks.get(2).ok_or_else(|| bad("no table"))?).ok_or_else(|| bad("no table"))?;
    let e = if toks.get(3).is_some_and(|t| kw(t, "WHERE")) {
        Some(parse_expr(&toks[4..])?)
    } else {
        None
    };
    let mut table = db
        .remove(&name)
        .ok_or_else(|| format!("relation \"{name}\" does not exist"))?;
    let ids: Vec<u64> = table
        .rows
        .iter()
        .filter(|(_, row)| {
            let cols = &table.columns;
            match &e {
                Some(ex) => eval_expr(ex, &|c| col_lookup(cols, c).map(|i| row[i].clone())),
                None => true,
            }
        })
        .map(|(k, _)| *k)
        .collect();
    let n = ids.len();
    for id in &ids {
        table.rows.remove(id);
    }
    db.insert_with(name, table, |_o, nn| nn);
    Ok(ExecOut::RowCount(as_count(n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_insert_select_roundtrip() {
        let mut db = Table::new();
        exec_batch(
            &mut db,
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        )
        .unwrap();
        let out = exec_batch(
            &mut db,
            "INSERT INTO users (id, name) VALUES (1, 'ann'), (2, 'bob')",
        )
        .unwrap();
        assert_eq!(out[0], ExecOut::RowCount(2));
        let out = exec_batch(&mut db, "SELECT * FROM users WHERE id = 1").unwrap();
        match &out[0] {
            ExecOut::Rows { cols, rows } => {
                assert_eq!(cols, &vec!["id".to_string(), "name".to_string()]);
                assert_eq!(rows, &vec![vec!["1".to_string(), "ann".to_string()]]);
            }
            other => panic!("expected rows, got {other:?}"),
        }
        let out = exec_batch(&mut db, "SELECT name FROM users WHERE name LIKE 'b%'").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["bob".to_string()]])
        );
    }

    #[test]
    fn insert_with_column_list_and_defaults() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE t (a INTEGER, b TEXT, c TEXT)").unwrap();
        let out = exec_batch(&mut db, "INSERT INTO t (a, c) VALUES (1, 'x')").unwrap();
        assert_eq!(out[0], ExecOut::RowCount(1));
        let out = exec_batch(&mut db, "INSERT INTO t VALUES (2, DEFAULT, 'y')").unwrap();
        assert_eq!(out[0], ExecOut::RowCount(1));
        let out = exec_batch(&mut db, "SELECT * FROM t").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows.len() == 2
            && rows[0] == vec!["1".to_string(), "".to_string(), "x".to_string()])
        );
        assert!(exec_batch(&mut db, "SELECT * FROM nope").is_err());
    }

    #[test]
    fn update_where_and_or() {
        let mut db = Table::new();
        exec_batch(
            &mut db,
            "CREATE TABLE u (name TEXT, age INTEGER, city TEXT)",
        )
        .unwrap();
        exec_batch(
            &mut db,
            "INSERT INTO u VALUES ('ann', 30, 'Paris'), ('bob', 40, 'Lyon'), ('cid', 50, 'Paris'), ('dave', 45, 'Rome')",
        )
        .unwrap();
        // AND binds tighter than OR: city='Paris' OR (age>=40 AND name='dave')
        let out = exec_batch(
            &mut db,
            "UPDATE u SET age = 0 WHERE city = 'Paris' OR age >= 40 AND name = 'dave'",
        )
        .unwrap();
        assert_eq!(out[0], ExecOut::RowCount(3));
        let out = exec_batch(
            &mut db,
            "SELECT age FROM u WHERE name = 'bob' OR name = 'cid'",
        )
        .unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["40".to_string()], vec!["0".to_string()]])
        );
        let out = exec_batch(&mut db, "UPDATE u SET city = 'Oslo' WHERE age IS NULL").unwrap();
        assert_eq!(out[0], ExecOut::RowCount(0));
    }

    #[test]
    fn delete_where_in_list() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE c (city TEXT)").unwrap();
        exec_batch(
            &mut db,
            "INSERT INTO c VALUES ('Lyon'), ('Rome'), ('Paris')",
        )
        .unwrap();
        let out = exec_batch(&mut db, "DELETE FROM c WHERE city IN ('Lyon', 'Rome')").unwrap();
        assert_eq!(out[0], ExecOut::RowCount(2));
        let out = exec_batch(&mut db, "SELECT count(*) FROM c").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["1".to_string()]])
        );
        let out = exec_batch(&mut db, "DELETE FROM c").unwrap();
        assert_eq!(out[0], ExecOut::RowCount(1));
    }

    #[test]
    fn alter_add_drop_column_preserves_rows() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        exec_batch(&mut db, "INSERT INTO t VALUES (1, 'x'), (2, 'y')").unwrap();
        exec_batch(&mut db, "ALTER TABLE t ADD COLUMN c INTEGER").unwrap();
        let out = exec_batch(&mut db, "SELECT * FROM t").unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { cols, rows, .. }
            if cols.len() == 3 && rows.len() == 2 && rows[0][2].is_empty()));
        exec_batch(&mut db, "UPDATE t SET c = 7").unwrap();
        exec_batch(&mut db, "ALTER TABLE t DROP COLUMN a").unwrap();
        let out = exec_batch(&mut db, "SELECT * FROM t").unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { cols, rows, .. }
            if cols == &vec!["b".to_string(), "c".to_string()] && rows[0] == vec!["x".to_string(), "7".to_string()]));
        exec_batch(&mut db, "ALTER TABLE t RENAME COLUMN b TO bb").unwrap();
        exec_batch(&mut db, "ALTER TABLE t RENAME TO t2").unwrap();
        let out = exec_batch(&mut db, "SELECT bb FROM t2").unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { rows, .. } if rows.len() == 2));
    }

    #[test]
    fn drop_if_exists() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE t (a INTEGER)").unwrap();
        assert!(exec_batch(&mut db, "DROP TABLE IF EXISTS nope").is_ok());
        assert!(exec_batch(&mut db, "DROP TABLE nope").is_err());
        assert!(exec_batch(&mut db, "DROP TABLE IF EXISTS t").is_ok());
        assert!(exec_batch(&mut db, "SELECT * FROM t").is_err());
    }

    #[test]
    fn prisma_migration_smoke() {
        let mut db = Table::new();
        exec_batch(
            &mut db,
            r#"CREATE TABLE "_prisma_migrations" ("id" TEXT NOT NULL, "checksum" TEXT NOT NULL, "finished_at" TIMESTAMPTZ, "migration_name" TEXT NOT NULL, "logs" TEXT, "rolled_back_at" BOOLEAN, "started_at" TIMESTAMPTZ NOT NULL, "applied_steps_count" INTEGER NOT NULL DEFAULT 0, CONSTRAINT "_prisma_migrations_pkey" PRIMARY KEY ("id"))"#,
        )
        .unwrap();
        let out = exec_batch(
            &mut db,
            r#"INSERT INTO "_prisma_migrations" ("id","checksum","finished_at","migration_name","logs","rolled_back_at","started_at","applied_steps_count") VALUES ('m1','abc123',NULL,'20260823_init',NULL,false,'2026-08-23T10:00:00Z',0)"#,
        )
        .unwrap();
        assert_eq!(out[0], ExecOut::RowCount(1));
        let out = exec_batch(
            &mut db,
            r#"SELECT "migration_name", "applied_steps_count" FROM "_prisma_migrations" WHERE "id" = 'm1'"#,
        )
        .unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { rows, .. }
            if rows == &vec![vec!["20260823_init".to_string(), "0".to_string()]]));
        let out = exec_batch(
            &mut db,
            r#"SELECT EXISTS (SELECT 1 FROM "_prisma_migrations")"#,
        )
        .unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["true".to_string()]])
        );
        exec_batch(
            &mut db,
            r#"ALTER TABLE "_prisma_migrations" ADD COLUMN "extra" TEXT"#,
        )
        .unwrap();
        let out = exec_batch(&mut db, r#"SELECT count(*) FROM "_prisma_migrations""#).unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["1".to_string()]])
        );
    }

    #[test]
    fn information_schema_tables_and_columns() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE users (id INTEGER, name TEXT)").unwrap();
        exec_batch(&mut db, "CREATE TABLE events (eid INTEGER)").unwrap();
        let out = exec_batch(
            &mut db,
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public'",
        )
        .unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { rows, .. }
            if rows.contains(&vec!["users".to_string()]) && rows.contains(&vec!["events".to_string()])));
        let out = exec_batch(
            &mut db,
            "SELECT column_name, ordinal_position FROM information_schema.columns WHERE table_name = 'users'",
        )
        .unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { rows, .. }
            if rows == &vec![vec!["id".to_string(), "1".to_string()], vec!["name".to_string(), "2".to_string()]]));
    }

    #[test]
    fn select_version() {
        let mut db = Table::new();
        let out = exec_batch(&mut db, "SELECT version()").unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { cols, rows }
            if cols == &vec!["version".to_string()]
            && rows == &vec![vec!["PostgreSQL 16.2 on x86_64-pc-linux-gnu".to_string()]]));
    }

    #[test]
    fn count_star() {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE t (a INTEGER)").unwrap();
        exec_batch(&mut db, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
        let out = exec_batch(&mut db, "SELECT count(*) FROM t").unwrap();
        assert!(matches!(&out[0], ExecOut::Rows { cols, rows }
            if cols == &vec!["count".to_string()] && rows == &vec![vec!["3".to_string()]]));
        let out = exec_batch(&mut db, "SELECT count(*) FROM t WHERE a > 1").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["2".to_string()]])
        );
    }

    #[test]
    fn select_scalar_no_from() {
        let mut db = Table::new();
        let out = exec_batch(&mut db, "SELECT 1").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["1".to_string()]])
        );
        let out = exec_batch(&mut db, "SELECT 'x', 2").unwrap();
        assert!(
            matches!(&out[0], ExecOut::Rows { rows, .. } if rows == &vec![vec!["x".to_string(), "2".to_string()]])
        );
    }

    #[test]
    fn split_statements_respects_quotes() {
        let parts = split_statements("SELECT 'a;b' AS x; SELECT 2;; SELECT ''';' ");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "SELECT 'a;b' AS x");
        assert_eq!(parts[1], "SELECT 2");
        assert_eq!(parts[2], "SELECT ''';' ");
        assert!(split_statements("").is_empty());
        assert!(split_statements("  ;  ").is_empty());
    }
}

#[cfg(test)]
mod statement_atomicity_tests {
    use super::*;
    fn setup() -> Table<String, SqlTable> {
        let mut db = Table::new();
        exec_batch(&mut db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        exec_batch(&mut db, "INSERT INTO t VALUES (1, 'initial')").unwrap();
        db
    }
    fn unchanged(db: &Table<String, SqlTable>) {
        let t = db
            .get(&"t".to_string())
            .expect("failed statement must not remove the table");
        assert_eq!(t.rows.len(), 1);
        assert_eq!(
            t.rows.get(&0),
            Some(&vec![SqlValue::Num(1), SqlValue::Str("initial".into())])
        );
    }
    #[test]
    fn malformed_later_fast_tuple_leaves_prior_rows_and_next_id_unchanged() {
        let mut db = setup();
        assert!(exec_batch(&mut db, "INSERT INTO t VALUES (2, 'new'), (3)").is_err());
        unchanged(&db);
        exec_batch(&mut db, "INSERT INTO t VALUES (4, 'after')").unwrap();
        assert_eq!(
            db.get(&"t".to_string()).unwrap().rows.get(&1),
            Some(&vec![SqlValue::Num(4), SqlValue::Str("after".into())])
        );
    }
    #[test]
    fn malformed_later_generic_tuple_leaves_prior_rows_and_next_id_unchanged() {
        let mut db = setup();
        assert!(exec_batch(
            &mut db,
            r#"INSERT INTO "t" ("a", "b") VALUES (2, 'new'), (3)"#
        )
        .is_err());
        unchanged(&db);
        exec_batch(&mut db, r#"INSERT INTO "t" ("b", "a") VALUES ('after', 4)"#).unwrap();
        assert_eq!(
            db.get(&"t".to_string()).unwrap().rows.get(&1),
            Some(&vec![SqlValue::Num(4), SqlValue::Str("after".into())])
        );
    }
    #[test]
    fn malformed_update_set_does_not_remove_the_table() {
        for statement in ["UPDATE t SET a = *", "UPDATE t SET ( = 3"] {
            let mut db = setup();
            assert!(exec_batch(&mut db, statement).is_err());
            unchanged(&db);
        }
    }
    #[test]
    fn incomplete_or_unsupported_insert_suffix_is_not_partial_success() {
        for statement in [
            "INSERT INTO t VALUES (2,'new'),",
            "INSERT INTO t VALUES (2,'new') RETURNING a",
            r#"INSERT INTO "t" (a,b) VALUES (2,'new'),"#,
            r#"INSERT INTO "t" (a,b) VALUES (2,'new') RETURNING a"#,
            r#"INSERT INTO "t" (a,b,) VALUES (2,'new')"#,
            r#"INSERT INTO "t" (a,b) VALUES (2,'new',)"#,
            r#"INSERT INTO "t" (a,A) VALUES (2,3)"#,
        ] {
            let mut db = setup();
            assert!(exec_batch(&mut db, statement).is_err(), "{statement}");
            unchanged(&db);
        }
    }
    #[test]
    fn insert_row_id_overflow_refuses_before_any_mutation() {
        let mut db = setup();
        let mut table = db.remove(&"t".to_string()).unwrap();
        table.next_id = u64::MAX - 1;
        db.insert_with("t".into(), table, |_o, n| n);
        for statement in [
            "INSERT INTO t VALUES (2,'new'),(3,'new')",
            r#"INSERT INTO "t" (a,b) VALUES (2,'new'),(3,'new')"#,
        ] {
            assert!(exec_batch(&mut db, statement).is_err());
            unchanged(&db);
            assert_eq!(db.get(&"t".to_string()).unwrap().next_id, u64::MAX - 1);
        }
    }
    #[test]
    fn generated_fast_and_generic_valid_rows_have_exact_typed_parity() {
        let mut a = setup();
        let mut b = setup();
        let tuples: Vec<_> = (2..258)
            .map(|i| format!("({i}, 'héllo ''{i}''')"))
            .collect();
        assert_eq!(
            exec_batch(
                &mut a,
                &format!("INSERT INTO t VALUES {}", tuples.join(","))
            )
            .unwrap(),
            vec![ExecOut::RowCount(256)]
        );
        assert_eq!(
            exec_batch(
                &mut b,
                &format!(r#"INSERT INTO "t" (a,b) VALUES {}"#, tuples.join(","))
            )
            .unwrap(),
            vec![ExecOut::RowCount(256)]
        );
        let a = a.get(&"t".to_string()).unwrap();
        let b = b.get(&"t".to_string()).unwrap();
        assert_eq!(a.rows.len(), 257);
        assert_eq!(a.next_id, b.next_id);
        for i in 1..257u64 {
            let expected = vec![
                SqlValue::Num(i as i64 + 1),
                SqlValue::Str(format!("héllo '{}'", i + 1)),
            ];
            assert_eq!(a.rows.get(&i), Some(&expected));
            assert_eq!(b.rows.get(&i), Some(&expected));
        }
    }
}
