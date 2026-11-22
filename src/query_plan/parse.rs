//! The query parser: `+term`, `-term`, `"phrase"` and bare terms into clauses.
//!
//! SeekStorm calls a parsed clause a `NonUniqueTermObject` (term, operator). A [`Clause`] is that, with
//! phrases kept whole.

use wirefold::Table;

use crate::lex_bm25::lex_bm25_tokenize;

/// What a clause requires of a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occur {
    /// `+term`, a phrase, or a bare term under an all-terms default.
    Must,
    /// A bare term under an any-term default: adds score, not required if there is a `Must`.
    Should,
    /// `-term`: a document containing it is excluded.
    MustNot,
}

/// One parsed clause: a term, or the terms of a phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clause {
    pub terms: Vec<String>,
    pub phrase: bool,
    pub occur: Occur,
    /// The user wrote the operator (`+`, `-`, quotes). An implicit `Must` may be relaxed; an
    /// explicit one may not.
    pub explicit: bool,
}

/// A parsed query.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    pub clauses: Vec<Clause>,
}

/// Parses `q`. Bare terms take `default` (`Should` for any-term, `Must` for all-terms).
///
/// `+` and `-` are operators only at the start of a word, so `foo-bar` is one word, tokenised
/// as `foo` and `bar`. A quote with no closing quote runs to the end. A word that tokenises to
/// nothing (punctuation, one-letter tokens) is dropped.
#[must_use]
pub fn parse(q: &str, default: Occur) -> ParsedQuery {
    let default = if default == Occur::MustNot {
        Occur::Should
    } else {
        default
    };
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    let mut clauses: Vec<Clause> = Vec::new();
    let mut push = |terms: Vec<String>, phrase: bool, occur: Occur, explicit: bool| {
        // The set merge face: a term is kept the first time it is seen.
        let mut seen: Table<String, ()> = Table::new();
        let terms: Vec<String> = terms
            .into_iter()
            .filter(|t| {
                let fresh = seen.get(t).is_none();
                seen.put(t.clone(), ());
                fresh
            })
            .collect();
        match terms.len() {
            0 => {}
            1 => {
                let t = terms.into_iter().next().unwrap_or_default();
                if !clauses
                    .iter()
                    .any(|c| !c.phrase && c.terms == [t.clone()] && c.occur == occur)
                {
                    clauses.push(Clause {
                        terms: vec![t],
                        phrase: false,
                        occur,
                        explicit,
                    });
                }
            }
            _ if phrase => clauses.push(Clause {
                terms,
                phrase: true,
                occur,
                explicit: true,
            }),
            _ => {
                for t in terms {
                    if !clauses
                        .iter()
                        .any(|c| !c.phrase && c.terms == [t.clone()] && c.occur == occur)
                    {
                        clauses.push(Clause {
                            terms: vec![t],
                            phrase: false,
                            occur,
                            explicit,
                        });
                    }
                }
            }
        }
    };
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let (occur, explicit) = match chars[i] {
            '+' => {
                i += 1;
                (Occur::Must, true)
            }
            '-' => {
                i += 1;
                (Occur::MustNot, true)
            }
            _ => (default, false),
        };
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            // A phrase of several terms requires all of them, whatever the default.
            let occur = if occur == Occur::Should {
                Occur::Must
            } else {
                occur
            };
            push(lex_bm25_tokenize(&text), true, occur, explicit);
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            push(lex_bm25_tokenize(&word), false, occur, explicit);
        }
    }
    ParsedQuery { clauses }
}
