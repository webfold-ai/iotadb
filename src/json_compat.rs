//! serde_json compatibility shim over `hashtrinity::codec::syntax`.
//!
//! This crate never uses serde/serde_json — hashtrinity's codec is the house JSON layer
//! (`parse_surface`/`render_surface` over `SyntaxTerm`). This module gives call sites that used
//! to read like `serde_json::Value` (`row.get("k").and_then(Value::as_str)`) an equivalent surface
//! over `SyntaxTerm` so the conversion is mechanical rather than a full rewrite per call site.

use hashtrinity::codec::syntax::{
    parse_surface, render_surface, AsTerm, Atom, Surface, SyntaxError, SyntaxTerm,
};
use std::collections::HashMap;

pub type Value = SyntaxTerm;

/// Drop-in for `serde_json::from_str::<T>` — works for both a raw `Value` (`SyntaxTerm` has an
/// identity `AsTerm` impl in hashtrinity) and any `#[derive(Term)]` struct/enum.
pub fn parse_json<T: AsTerm>(input: &str) -> Result<T, String> {
    let term = parse_surface(Surface::Json, input).map_err(|e| e.msg)?;
    T::from_term(&term).map_err(|e| e.msg)
}

/// Drop-in for `serde_json::to_string`/`to_string_pretty` — `render_surface` is infallible.
pub fn to_json<T: AsTerm>(value: &T) -> String {
    render_surface(&value.to_term(), Surface::Json)
}

/// Build a JSON object term from field pairs — drop-in for the `serde_json::json!({ ... })` macro
/// at call sites that only ever built a flat or shallow object literal.
pub fn jobj(pairs: Vec<(&str, Value)>) -> Value {
    Value::Bu(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn jstr(s: impl Into<String>) -> Value {
    Value::B(Atom::Str(s.into()))
}

pub fn jnum(n: impl ToString) -> Value {
    Value::B(Atom::Num(n.to_string()))
}

pub fn jbool(b: bool) -> Value {
    Value::B(Atom::Bool(b))
}

pub fn jarr(items: Vec<Value>) -> Value {
    Value::Fourth(items)
}

/// `None` → JSON null, `Some(v)` → `v` — for fields built from `.and_then(Value::as_str).map(jstr)`.
pub fn jopt(v: Option<Value>) -> Value {
    v.unwrap_or(Value::Nb)
}

/// hashtrinity's `AsTerm` is implemented directly only for `i64`/`i32`/`u64`/`u32`/`f64` — every
/// OTHER numeric type (`usize`, `u8`, `f32`, ...) is only handled inline inside
/// `#[derive(Term)]`'s generated code (via `ToString`/`FromStr`, not the `AsTerm` trait). A
/// hand-written `AsTerm` impl needing one of those types uses these instead of `.to_term()`.
pub fn num_to_term(n: impl ToString) -> Value {
    Value::B(Atom::Num(n.to_string()))
}

pub fn num_from_term<N: std::str::FromStr>(term: &Value) -> Result<N, SyntaxError> {
    match term {
        Value::B(Atom::Num(s)) => s.parse().map_err(|_| SyntaxError::new("bad number")),
        _ => Err(SyntaxError::new("expected a number")),
    }
}

/// `Option<T>` has no blanket `AsTerm` impl in hashtrinity (only `#[derive(Term)]`'s inline
/// codegen handles it, for a field of a derived struct) — a hand-written `AsTerm` impl that
/// needs `Option<T>` (e.g. inside a `Vec<Option<T>>`) uses these instead.
pub fn opt_to_term<T: AsTerm>(v: &Option<T>) -> Value {
    match v {
        Some(x) => x.to_term(),
        None => Value::Nb,
    }
}

pub fn opt_from_term<T: AsTerm>(term: &Value) -> Result<Option<T>, SyntaxError> {
    match term {
        Value::Nb => Ok(None),
        t => T::from_term(t).map(Some),
    }
}

/// `HashMap<String, V>` has no `AsTerm` impl of its own (orphan rule: neither `HashMap` nor
/// `AsTerm` nor `SyntaxTerm` are local to this crate, so a blanket impl isn't possible here) —
/// any struct with a raw `HashMap<String, V>` field hand-writes its `AsTerm` impl and calls
/// these instead of using `#[derive(Term)]`.
pub fn map_to_term<V: AsTerm>(m: &HashMap<String, V>) -> Value {
    Value::Bu(m.iter().map(|(k, v)| (k.clone(), v.to_term())).collect())
}

pub fn map_from_term<V: AsTerm>(term: &Value) -> Result<HashMap<String, V>, SyntaxError> {
    match term {
        Value::Bu(pairs) => pairs
            .iter()
            .map(|(k, v)| Ok((k.clone(), V::from_term(v)?)))
            .collect(),
        Value::Nb => Ok(HashMap::new()),
        _ => Err(SyntaxError::new("expected an object")),
    }
}

/// `serde_json::Value`-shaped accessors over `SyntaxTerm` (object field lookup, scalar coercion,
/// array view) — `SyntaxTerm` has no `.get()`/`.as_str()` of its own, this is the local helper
/// `room.rs`'s doc comment already calls for.
pub trait TermExt {
    fn get(&self, key: &str) -> Option<&Value>;
    fn as_str(&self) -> Option<&str>;
    fn as_f64(&self) -> Option<f64>;
    fn as_i64(&self) -> Option<i64>;
    fn as_u64(&self) -> Option<u64>;
    fn as_bool(&self) -> Option<bool>;
    fn as_array(&self) -> Option<&Vec<Value>>;
    fn is_null(&self) -> bool;
    /// `serde_json::Map::values()` equivalent — empty iterator for a non-object term.
    fn values(&self) -> Box<dyn Iterator<Item = &Value> + '_>;
    /// `serde_json::Map::iter()` equivalent — empty iterator for a non-object term.
    fn entries(&self) -> Box<dyn Iterator<Item = (&String, &Value)> + '_>;
    fn is_array(&self) -> bool;
    fn is_object(&self) -> bool;
}

impl TermExt for Value {
    fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Bu(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Value::B(Atom::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Value::B(Atom::Num(n)) => n.parse().ok(),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Value::B(Atom::Num(n)) => n.parse().ok(),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Value::B(Atom::Num(n)) => n.parse().ok(),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Value::B(Atom::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Fourth(items) => Some(items),
            _ => None,
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Value::Nb)
    }

    fn values(&self) -> Box<dyn Iterator<Item = &Value> + '_> {
        match self {
            Value::Bu(pairs) => Box::new(pairs.iter().map(|(_, v)| v)),
            _ => Box::new(std::iter::empty()),
        }
    }

    fn entries(&self) -> Box<dyn Iterator<Item = (&String, &Value)> + '_> {
        match self {
            Value::Bu(pairs) => Box::new(pairs.iter().map(|(k, v)| (k, v))),
            _ => Box::new(std::iter::empty()),
        }
    }

    fn is_array(&self) -> bool {
        matches!(self, Value::Fourth(_))
    }

    fn is_object(&self) -> bool {
        matches!(self, Value::Bu(_))
    }
}
