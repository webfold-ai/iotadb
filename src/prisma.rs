//! `prisma` — land a Prisma/Neon/Upstash/Vercel SaaS app on iotadb without rewriting the migration.
//!
//! ## What this is for
//!
//! An app built the usual way — Next.js on Vercel, Postgres on Neon, Redis on Upstash, Prisma as
//! the ORM — migrates to iotadb by exporting its tables as JSON and mapping each row onto a
//! [`Model`](crate::orm::Model). That mapping is 95% the same every time: reconcile the field names,
//! coerce the JSON scalars, and account for every row so nothing vanishes quietly.
//!
//! That 95% was written by hand inside `opsfold`'s `crm` module, and again in outline for
//! `captable`, which meant the *next* app would write it a third time and get the edge cases
//! subtly different. This module is that shared 95%. What stays per-app is only the part that is
//! genuinely per-app: which tables exist, and which struct field takes which column.
//!
//! ## The rules that make a migration trustworthy
//!
//! 1. **Both spellings of a field name resolve.** A Prisma export may carry the schema's native
//!    camelCase (`emailVerified`) or the Rust struct's snake_case (`email_verified`). [`cell`]
//!    accepts either, because a camelCase-only export must land its values rather than silently
//!    coerce them all to sentinels — a migration that "succeeds" with every field empty is the
//!    worst possible outcome, since it looks like it worked.
//! 2. **Absent and null are the field's zero value; impossible is a rejection.** A missing string
//!    is `""` and a missing number is `0`, but `"abc"` into a `u8` rejects the whole ROW. Lenient
//!    about representation (a JSON number, bool, or numeric string all land in a numeric field),
//!    strict about impossibility.
//! 3. **A rejected row is counted, never skipped.** [`TableParity`] requires
//!    `rows_written + rows_rejected == rows_in` per table. Silent drops are how a migration loses
//!    3% of a table and nobody finds out until a customer does.
//!
//! ## No serde
//!
//! JSON is lifted through hashtrinity's own codec ([`parse_surface`] → [`SyntaxTerm`]), which is
//! what the rest of the fold already does. the fold stands on its own rungs, and adding a serialisation stack
//! to a data plane that already has one would re-derive a rung that exists.
//!
//! One consequence is pleasant rather than awkward: [`Atom::Num`] carries the number's **string**
//! form, so "JSON number" and "numeric string" are the same case here, and the number-tower
//! branching that a serde-shaped coercer needs simply does not arise.
//!
//! ## Persistence is deliberately absent
//!
//! Nothing here writes to a store. [`ingest_table`] turns rows into `Vec<T>` plus the parity
//! tally, and the caller persists them however it persists anything. That keeps the migration
//! surface testable without a database, and keeps `iotadb`'s dependency set at exactly one.

use wirefold::codec::syntax::{Atom, SyntaxTerm};
use wirefold::codec::{parse_surface, Surface, SyntaxError};

/// Per-table parity accounting: the receipt that a table migrated completely.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableParity {
    pub table: String,
    pub rows_in: u64,
    pub rows_written: u64,
    pub rows_rejected: u64,
}

impl TableParity {
    /// Every row is accounted for and none was rejected.
    ///
    /// Note the two halves: `balanced()` alone would be satisfied by a table where every row was
    /// rejected, which is why `ok` also requires `rows_rejected == 0`.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.balanced() && self.rows_rejected == 0
    }

    /// Every input row was either written or rejected — nothing disappeared.
    #[must_use]
    pub fn balanced(&self) -> bool {
        self.rows_written + self.rows_rejected == self.rows_in
    }
}

/// Whole-migration parity report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParityReport {
    pub tables: Vec<TableParity>,
}

impl ParityReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.tables.iter().all(TableParity::ok)
    }

    /// The tables that did not migrate cleanly — the actionable subset of a failed report.
    #[must_use]
    pub fn failures(&self) -> Vec<&TableParity> {
        self.tables.iter().filter(|t| !t.ok()).collect()
    }

    pub fn push(&mut self, parity: TableParity) {
        self.tables.push(parity);
    }
}

/// Lift a Prisma export document (JSON) into hashtrinity's term tree.
///
/// # Errors
/// Returns the codec's [`SyntaxError`] when the document is not well-formed JSON.
pub fn parse_export(json: &str) -> Result<SyntaxTerm, SyntaxError> {
    parse_surface(Surface::Json, json)
}

/// The rows of one table in an export document keyed by table name.
///
/// An absent table yields an empty slice rather than an error: partial exports are legal, and a
/// table nobody exported is not a failed migration of that table.
#[must_use]
pub fn table_rows<'a>(export: &'a SyntaxTerm, table: &str) -> &'a [SyntaxTerm] {
    const EMPTY: &[SyntaxTerm] = &[];
    let SyntaxTerm::Bu(pairs) = export else {
        return EMPTY;
    };
    match pairs.iter().find(|(k, _)| k == table).map(|(_, v)| v) {
        Some(SyntaxTerm::Fourth(rows)) => rows,
        _ => EMPTY,
    }
}

/// Whether the export declares this table at all.
///
/// Distinct from `table_rows(..).is_empty()`, and the distinction is load-bearing: a table that
/// is ABSENT was not part of this export and should not appear in the parity report, while a
/// table that is PRESENT AND EMPTY genuinely migrated zero rows and must be reported as such.
/// Collapsing the two would either invent report rows for tables nobody exported, or hide a table
/// that really did arrive empty.
#[must_use]
pub fn has_table(export: &SyntaxTerm, table: &str) -> bool {
    let SyntaxTerm::Bu(pairs) = export else {
        return false;
    };
    pairs
        .iter()
        .any(|(k, v)| k == table && matches!(v, SyntaxTerm::Fourth(_)))
}

/// Resolve one row cell by field key, accepting either spelling: the struct's snake_case name
/// (`email_verified`) or the Prisma schema's native camelCase (`emailVerified`).
///
/// See rule 1 in the module doc — this is the function that stops a camelCase export from
/// migrating as a table full of zero values.
#[must_use]
pub fn cell<'a>(row: &'a SyntaxTerm, key: &str) -> Option<&'a SyntaxTerm> {
    let SyntaxTerm::Bu(pairs) = row else {
        return None;
    };
    if let Some((_, v)) = pairs.iter().find(|(k, _)| k == key) {
        return Some(v);
    }
    if !key.contains('_') {
        return None;
    }
    let camel = to_camel(key);
    pairs.iter().find(|(k, _)| *k == camel).map(|(_, v)| v)
}

/// `email_verified` → `emailVerified`.
#[must_use]
pub fn to_camel(snake: &str) -> String {
    let mut out = String::with_capacity(snake.len());
    for (i, part) in snake.split('_').enumerate() {
        if i == 0 {
            out.push_str(part);
            continue;
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// The scalar text of a term, if it is one. Objects and arrays are not scalars.
fn atom(term: &SyntaxTerm) -> Option<&Atom> {
    match term {
        SyntaxTerm::B(a) => Some(a),
        _ => None,
    }
}

/// Coerce one cell to `String`. Absent/null → `""`; scalars take their text; an object or array
/// rides as its JSON text.
///
/// Stringifying a nested value is deliberate, not laziness. Prisma has a `Json` **scalar column
/// type**, and the mapping this implements (ISA-001 §2) sends enums, `Decimal` and `Json` to
/// their string forms — so an object arriving in a string field is usually a `Json` column
/// behaving exactly as declared, not a structural mismatch.
///
/// I initially made this reject, reasoning that "a relation where a scalar was expected" should
/// surface in `rows_rejected` rather than become a plausible-looking string. That reasoning was
/// generic and wrong for this domain: it would reject every `Json` column in every export.
#[must_use]
pub fn coerce_str(row: &SyntaxTerm, key: &str) -> Option<String> {
    match cell(row, key) {
        None | Some(SyntaxTerm::Nb) => Some(String::new()),
        Some(SyntaxTerm::B(a)) => Some(match a {
            Atom::Str(s) => s.clone(),
            Atom::Num(n) => n.clone(),
            Atom::Bool(b) => b.to_string(),
        }),
        // A `Json` column: render it back to JSON text, which is what the column held.
        Some(other) => Some(wirefold::codec::render_surface(other, Surface::Json)),
    }
}

/// Parse a scalar's text as `T`, treating a bool as 1/0 and absent/null as the zero value.
fn coerce_num<T: std::str::FromStr + Default>(row: &SyntaxTerm, key: &str) -> Option<T> {
    match cell(row, key) {
        None | Some(SyntaxTerm::Nb) => Some(T::default()),
        Some(t) => match atom(t)? {
            Atom::Bool(b) => if *b { "1" } else { "0" }.parse().ok(),
            // `Atom::Num` already holds the text, so a JSON number and a numeric string are one
            // case. A float landing in an integer field is rounded rather than rejected, matching
            // the ISA-001 mapping the hand-written migration used.
            Atom::Num(n) | Atom::Str(n) => n
                .trim()
                .parse()
                .ok()
                .or_else(|| n.trim().parse::<f64>().ok().and_then(|f| round_to(f))),
        },
    }
}

/// Round a float and re-parse it as the integer target, so `3.7` into an `i64` is `4` rather than
/// a rejection. Returns `None` when the rounded value has no representation in `T`.
fn round_to<T: std::str::FromStr>(f: f64) -> Option<T> {
    format!("{}", f.round() as i64).parse().ok()
}

/// Coerce one cell to `u8` (Prisma `Boolean` lands here as 1/0).
#[must_use]
pub fn coerce_u8(row: &SyntaxTerm, key: &str) -> Option<u8> {
    coerce_num(row, key)
}

/// Coerce one cell to `i64`.
#[must_use]
pub fn coerce_i64(row: &SyntaxTerm, key: &str) -> Option<i64> {
    coerce_num(row, key)
}

/// Coerce one cell to `u64`.
#[must_use]
pub fn coerce_u64(row: &SyntaxTerm, key: &str) -> Option<u64> {
    coerce_num(row, key)
}

/// Coerce one cell to `f64`.
#[must_use]
pub fn coerce_f64(row: &SyntaxTerm, key: &str) -> Option<f64> {
    coerce_num(row, key)
}

/// The contract one migrated type implements: map an exported row to an instance, or reject it.
///
/// Deliberately NOT bound to [`Model`](crate::orm::Model). Mapping a row and persisting a row are
/// separate concerns, and binding them would make the mapping untestable without a store — the
/// hand-written version required a live `SharedDb` to exercise a pure function.
pub trait FromPrismaRow: Sized {
    fn from_prisma_row(row: &SyntaxTerm) -> Option<Self>;
}

/// Map every row of one table, tallying parity as it goes.
///
/// Returns the successfully mapped values alongside the [`TableParity`] receipt. Rejected rows are
/// counted, never dropped silently (rule 3).
pub fn ingest_table<T: FromPrismaRow>(export: &SyntaxTerm, table: &str) -> (Vec<T>, TableParity) {
    let rows = table_rows(export, table);
    let mut out = Vec::with_capacity(rows.len());
    let mut parity = TableParity {
        table: table.to_string(),
        rows_in: rows.len() as u64,
        ..TableParity::default()
    };
    for row in rows {
        match T::from_prisma_row(row) {
            Some(v) => {
                out.push(v);
                parity.rows_written += 1;
            }
            None => parity.rows_rejected += 1,
        }
    }
    (out, parity)
}

/// One cell → one field type. The dispatch that lets [`from_prisma!`] take bare field names.
///
/// The hand-written version annotated every field with a coercion kind
/// (`email_verified: u8`), which meant the migration author restated a type the struct already
/// declares — and could restate it WRONGLY, silently coercing through the wrong rule. Dispatching
/// on the field's actual type through this trait removes both the annotation and that failure
/// mode: the struct is the single declaration of what each column is.
pub trait Coerce: Sized {
    fn coerce(row: &SyntaxTerm, key: &str) -> Option<Self>;
}

impl Coerce for String {
    fn coerce(row: &SyntaxTerm, key: &str) -> Option<Self> {
        coerce_str(row, key)
    }
}

macro_rules! impl_coerce_num {
    ($($t:ty),*) => {$(
        impl Coerce for $t {
            fn coerce(row: &SyntaxTerm, key: &str) -> Option<Self> {
                coerce_num(row, key)
            }
        }
    )*};
}
impl_coerce_num!(u8, u16, u32, u64, i8, i16, i32, i64, f32, f64);

impl Coerce for bool {
    /// Prisma `Boolean` reaches Rust as a real `bool` where the model kept one; 1/0 and the
    /// strings `"true"`/`"false"` all land, absent/null is `false`.
    fn coerce(row: &SyntaxTerm, key: &str) -> Option<Self> {
        match cell(row, key) {
            None | Some(SyntaxTerm::Nb) => Some(false),
            Some(t) => match atom(t)? {
                Atom::Bool(b) => Some(*b),
                Atom::Num(n) => n.trim().parse::<f64>().ok().map(|f| f != 0.0),
                Atom::Str(s) => match s.trim() {
                    "true" | "1" => Some(true),
                    "false" | "0" | "" => Some(false),
                    _ => None,
                },
            },
        }
    }
}

/// Implement [`FromPrismaRow`] for a struct from its field names.
///
/// This is the entire per-app surface — the shared rules above then apply automatically:
///
/// ```ignore
/// from_prisma!(User { id, email, email_verified, login_count });
/// ```
#[macro_export]
macro_rules! from_prisma {
    // `$t:ident` rather than `$t:ty`: macro follow-set rules forbid any fragment but `ident`
    // before a `{`, and the struct-literal constructor needs expression position.
    ($t:ident { $($f:ident),* $(,)? }) => {
        impl $crate::prisma::FromPrismaRow for $t {
            fn from_prisma_row(
                row: &$crate::prisma::__ht::SyntaxTerm,
            ) -> ::core::option::Option<Self> {
                // Reject anything that is not an object outright: a bare scalar where a row was
                // expected must be a rejection, not a struct of zero values.
                if !$crate::prisma::is_object(row) {
                    return ::core::option::Option::None;
                }
                ::core::option::Option::Some($t {
                    $($f: $crate::prisma::Coerce::coerce(
                        row, ::core::stringify!($f))?,)*
                })
            }
        }
    };
}

/// Whether a term is a row (JSON object).
#[must_use]
pub fn is_object(term: &SyntaxTerm) -> bool {
    matches!(term, SyntaxTerm::Bu(_))
}

/// Re-export of the codec types the macro names, so a consumer needs no hashtrinity import of its
/// own to use [`from_prisma!`].
#[doc(hidden)]
pub mod __ht {
    pub use wirefold::codec::syntax::SyntaxTerm;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export() -> SyntaxTerm {
        parse_export(
            r#"{
                "user": [
                    {"id":"u1","email":"a@b.c","emailVerified":true,"loginCount":3},
                    {"id":"u2","email":"d@e.f","email_verified":0,"login_count":"7"}
                ],
                "empty": []
            }"#,
        )
        .expect("well-formed json")
    }

    #[test]
    fn a_table_is_found_and_a_missing_one_is_empty_not_an_error() {
        let e = export();
        assert_eq!(table_rows(&e, "user").len(), 2);
        assert_eq!(table_rows(&e, "empty").len(), 0);
        // Partial exports are legal — a table nobody exported is not a failure.
        assert_eq!(table_rows(&e, "never_exported").len(), 0);
    }

    /// Rule 1, the one that prevents a migration that "succeeds" with every field empty.
    #[test]
    fn both_camel_and_snake_spellings_resolve() {
        let e = export();
        let rows = table_rows(&e, "user");
        // Row 0 carries camelCase only; row 1 carries snake_case only. Both must land.
        assert_eq!(coerce_u8(&rows[0], "email_verified"), Some(1));
        assert_eq!(coerce_i64(&rows[0], "login_count"), Some(3));
        assert_eq!(coerce_u8(&rows[1], "email_verified"), Some(0));
        assert_eq!(coerce_i64(&rows[1], "login_count"), Some(7));
    }

    /// The absent/empty distinction a parity report depends on.
    #[test]
    fn absent_and_present_but_empty_are_different_tables() {
        let e = export();
        assert!(has_table(&e, "user"));
        assert!(
            has_table(&e, "empty"),
            "declared but empty is still declared"
        );
        assert!(!has_table(&e, "never_exported"));
        // Both yield no rows — which is exactly why `has_table` has to exist separately.
        assert!(table_rows(&e, "empty").is_empty());
        assert!(table_rows(&e, "never_exported").is_empty());
    }

    #[test]
    fn to_camel_matches_prisma_spelling() {
        assert_eq!(to_camel("email_verified"), "emailVerified");
        assert_eq!(to_camel("id"), "id");
        assert_eq!(to_camel("a_b_c"), "aBC");
    }

    /// Rule 2: absent and null are the zero value.
    #[test]
    fn absent_and_null_become_the_zero_value() {
        let e = parse_export(r#"{"t":[{"present":"x","nulled":null}]}"#).expect("json");
        let row = &table_rows(&e, "t")[0];
        assert_eq!(coerce_str(row, "nulled"), Some(String::new()));
        assert_eq!(coerce_str(row, "totally_absent"), Some(String::new()));
        assert_eq!(coerce_i64(row, "nulled"), Some(0));
        assert_eq!(coerce_f64(row, "totally_absent"), Some(0.0));
    }

    /// Rule 2's other half: lenient about representation, strict about impossibility.
    #[test]
    fn representation_is_lenient_but_impossibility_rejects() {
        let e = parse_export(r#"{"t":[{"n":"42","f":1.5,"b":true,"bad":"abc"}]}"#).expect("json");
        let row = &table_rows(&e, "t")[0];
        assert_eq!(
            coerce_i64(row, "n"),
            Some(42),
            "a numeric string is a number"
        );
        assert_eq!(coerce_u8(row, "b"), Some(1), "a bool is 1/0");
        assert_eq!(coerce_f64(row, "f"), Some(1.5));
        assert_eq!(
            coerce_i64(row, "f"),
            Some(2),
            "a float rounds into an integer field"
        );
        assert_eq!(
            coerce_i64(row, "bad"),
            None,
            "`abc` cannot be an integer — reject"
        );
    }

    /// Prisma's `Json` scalar column lands in a String field as its JSON text (ISA-001 §2).
    /// Rejecting it instead would reject every `Json` column in every export.
    #[test]
    fn a_json_column_lands_as_its_string_form() {
        let e = parse_export(r#"{"t":[{"rel":{"ua":"curl/8.0"},"arr":[1,2]}]}"#).expect("json");
        let row = &table_rows(&e, "t")[0];
        assert_eq!(
            coerce_str(row, "rel").as_deref(),
            Some(r#"{"ua":"curl/8.0"}"#)
        );
        assert_eq!(coerce_str(row, "arr").as_deref(), Some("[1,2]"));
    }

    /// A nested value in a NUMERIC field is still a rejection — there is no Prisma scalar that
    /// legitimately puts an object in an integer column, so this one really is a mismatch.
    #[test]
    fn a_nested_value_in_a_numeric_field_still_rejects() {
        let e = parse_export(r#"{"t":[{"n":{"a":1}}]}"#).expect("json");
        let row = &table_rows(&e, "t")[0];
        assert_eq!(coerce_i64(row, "n"), None);
    }

    struct User {
        id: String,
        email: String,
        email_verified: u8,
        login_count: i64,
    }
    // Unqualified, not `crate::from_prisma!`: a `#[macro_export]` macro cannot be named by
    // absolute path inside its own crate. External consumers use `bedrock::from_prisma!`.
    from_prisma!(User {
        id,
        email,
        email_verified,
        login_count
    });

    #[test]
    fn the_macro_maps_a_whole_table_with_a_parity_receipt() {
        let e = export();
        let (users, parity) = ingest_table::<User>(&e, "user");
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].id, "u1");
        assert_eq!(users[0].email, "a@b.c");
        assert_eq!(users[0].email_verified, 1);
        assert_eq!(users[1].login_count, 7);
        assert_eq!(
            parity,
            TableParity {
                table: "user".into(),
                rows_in: 2,
                rows_written: 2,
                rows_rejected: 0
            }
        );
        assert!(parity.ok());
    }

    /// Rule 3: a row that cannot map is COUNTED. A migration that loses rows silently is the
    /// failure mode this whole module exists to make impossible.
    #[test]
    fn a_rejected_row_is_counted_never_dropped() {
        let e = parse_export(
            r#"{"user":[
                {"id":"ok","email":"a@b.c","emailVerified":1,"loginCount":1},
                {"id":"bad","email":"x@y.z","emailVerified":1,"loginCount":"not-a-number"}
            ]}"#,
        )
        .expect("json");
        let (users, parity) = ingest_table::<User>(&e, "user");
        assert_eq!(users.len(), 1, "only the mappable row is produced");
        assert_eq!(parity.rows_in, 2);
        assert_eq!(parity.rows_written, 1);
        assert_eq!(parity.rows_rejected, 1);
        assert!(parity.balanced(), "every row is accounted for");
        assert!(!parity.ok(), "but the table did NOT migrate cleanly");
    }

    /// A table of entirely rejected rows balances; `ok()` must still be false, or the report would
    /// call a total failure a success.
    #[test]
    fn all_rejected_balances_but_is_not_ok() {
        let p = TableParity {
            table: "t".into(),
            rows_in: 5,
            rows_written: 0,
            rows_rejected: 5,
        };
        assert!(p.balanced());
        assert!(!p.ok());
    }

    #[test]
    fn a_report_names_only_the_failing_tables() {
        let mut r = ParityReport::default();
        r.push(TableParity {
            table: "good".into(),
            rows_in: 2,
            rows_written: 2,
            rows_rejected: 0,
        });
        r.push(TableParity {
            table: "bad".into(),
            rows_in: 2,
            rows_written: 1,
            rows_rejected: 1,
        });
        assert!(!r.ok());
        let f = r.failures();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].table, "bad");
    }

    #[test]
    fn a_non_object_row_rejects() {
        let e = parse_export(r#"{"user":["just-a-string"]}"#).expect("json");
        let (users, parity) = ingest_table::<User>(&e, "user");
        assert!(users.is_empty());
        assert_eq!(parity.rows_rejected, 1);
    }
}
