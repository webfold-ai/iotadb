//! Moved verbatim from bedrock's src/native_lib.rs (the "Iotadb/Authzed face: relationships
//! over hashtrinity" section) -- provenance/twin_edge in mod.rs needed this type but it had
//! never actually been extracted anywhere; that's why those modules referenced `Relationships`
//! without it existing in this crate.

use wirefold::{Coord, CoordMap, PHI};

// -- Iotadb/Authzed face: relationships over hashtrinity ----------------

/// One stored relationship, with the validity window Zanzibar leaves to its revision log.
///
/// The coordinate map answers "does this tuple hold" in O(1) and cannot answer anything else —
/// the hash is the tuple. Keeping the literal triple beside it is what makes `Expand` and
/// `LookupSubjects` possible, and those are the operations a graph *walk* is made of.
#[derive(Clone, Debug, PartialEq)]
pub struct Tuple {
    pub subject: String,
    pub relation: String,
    pub object: String,
    /// When this became true. Days or seconds — the caller's unit, never interpreted here.
    pub valid_from: i64,
    /// When it stopped being true. `None` means it still holds.
    ///
    /// Invalidation rather than deletion: a fact that was believed and then superseded is part
    /// of the record, and a store that forgets it cannot answer "what did we think last Tuesday".
    pub invalid_at: Option<i64>,
    /// Why this edge exists — SpiceDB carries the same thing as caveat context.
    ///
    /// Provenance needs it: an extraction pipeline's reflection step produces a *reason* a fact
    /// was added or changed, and a reason with nowhere to live is a reason that gets dropped.
    pub context: String,
    /// How much to trust this edge — sibling to `context`: "how much" beside "why". Defaults to
    /// `1.0` (full trust) so every existing caller of `relate`/`relate_at`/`relate_with` is
    /// unaffected. A source-weighted read (`provenance::source_weights` and its
    /// semiring-homomorphism confidence functions) folds this across every episode supporting a
    /// fact instead of treating "supported" as a boolean.
    pub weight: f64,
}

impl Tuple {
    pub fn holds_at(&self, when: i64) -> bool {
        when >= self.valid_from && self.invalid_at.is_none_or(|end| when < end)
    }

    pub fn holds_now(&self) -> bool {
        self.invalid_at.is_none()
    }
}

#[derive(Clone, Debug)]
pub struct Relationships {
    tuples: CoordMap<u64, bool>,
    /// The enumerable face. A `Vec` and not an index-per-field: relationship sets are small per
    /// object, the scan is linear in a few thousand at worst, and one representation that cannot
    /// disagree with itself beats three that can.
    triples: Vec<Tuple>,
}

impl Relationships {
    pub fn new() -> Self {
        Relationships {
            tuples: CoordMap::coordinate(),
            triples: Vec::new(),
        }
    }

    pub fn relate(
        &mut self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
    ) {
        self.relate_at(subject, relation, object, 0);
    }

    /// Relate, recording when it became true.
    ///
    /// Re-relating a tuple that was invalidated revives it: the same statement becoming true
    /// again is one tuple with a new window, not a second row that would double-count in every
    /// enumeration.
    pub fn relate_at(
        &mut self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
        valid_from: i64,
    ) {
        let (s, r, o) = (subject.as_ref(), relation.as_ref(), object.as_ref());
        self.tuples.mark(relationship_coord(s, r, o));
        match self
            .triples
            .iter_mut()
            .find(|t| t.subject == s && t.relation == r && t.object == o)
        {
            Some(existing) => {
                existing.invalid_at = None;
                existing.valid_from = valid_from;
            }
            None => self.triples.push(Tuple {
                subject: s.to_string(),
                relation: r.to_string(),
                object: o.to_string(),
                valid_from,
                invalid_at: None,
                context: String::new(),
                weight: 1.0,
            }),
        }
    }

    /// Relate, carrying the reason the edge exists.
    pub fn relate_with(
        &mut self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
        valid_from: i64,
        context: impl Into<String>,
    ) {
        let (s, r, o) = (
            subject.as_ref().to_string(),
            relation.as_ref().to_string(),
            object.as_ref().to_string(),
        );
        self.relate_at(&s, &r, &o, valid_from);
        if let Some(t) = self
            .triples
            .iter_mut()
            .find(|t| t.subject == s && t.relation == r && t.object == o)
        {
            t.context = context.into();
        }
    }

    /// Relate, carrying both the reason and how much to trust it. `weight` is the caller's own
    /// scale (a raw source-reliability score, a calibrated probability, whatever the domain
    /// uses) — this store folds it, never interprets it.
    pub fn relate_weighted(
        &mut self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
        valid_from: i64,
        context: impl Into<String>,
        weight: f64,
    ) {
        let (s, r, o) = (
            subject.as_ref().to_string(),
            relation.as_ref().to_string(),
            object.as_ref().to_string(),
        );
        self.relate_at(&s, &r, &o, valid_from);
        if let Some(t) = self
            .triples
            .iter_mut()
            .find(|t| t.subject == s && t.relation == r && t.object == o)
        {
            t.context = context.into();
            t.weight = weight;
        }
    }

    /// The stored tuple, if present — for reading its window and its `context`.
    pub fn tuple(&self, subject: &str, relation: &str, object: &str) -> Option<&Tuple> {
        self.triples
            .iter()
            .find(|t| t.subject == subject && t.relation == relation && t.object == object)
    }

    /// Mark a tuple no longer true as of `at`. Returns whether it was holding.
    ///
    /// The coordinate is unmarked too, so [`check`](Self::check) stays the "true right now"
    /// question and cannot answer yes for something retracted — the trap a temporal field on the
    /// side would have set.
    pub fn invalidate(
        &mut self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
        at: i64,
    ) -> bool {
        let (s, r, o) = (subject.as_ref(), relation.as_ref(), object.as_ref());
        let Some(t) = self
            .triples
            .iter_mut()
            .find(|t| t.subject == s && t.relation == r && t.object == o && t.invalid_at.is_none())
        else {
            return false;
        };
        t.invalid_at = Some(at);
        self.tuples.remove(&relationship_coord(s, r, o));
        true
    }

    /// Every tuple, including retracted ones — the audit face.
    pub fn tuples(&self) -> &[Tuple] {
        &self.triples
    }

    /// Zanzibar `LookupSubjects`: who stands in `relation` to `object`, right now.
    ///
    /// This is the graph walk's single step. Without it a relationship store is a membership
    /// oracle — it can confirm an edge you already name, and never hand you one you don't.
    pub fn expand(&self, relation: &str, object: &str) -> Vec<&str> {
        self.triples
            .iter()
            .filter(|t| t.relation == relation && t.object == object && t.holds_now())
            .map(|t| t.subject.as_str())
            .collect()
    }

    /// The same walk as of a point in time — what the graph said *then*.
    pub fn expand_at(&self, relation: &str, object: &str, when: i64) -> Vec<&str> {
        self.triples
            .iter()
            .filter(|t| t.relation == relation && t.object == object && t.holds_at(when))
            .map(|t| t.subject.as_str())
            .collect()
    }

    /// Zanzibar `LookupResources`: what `subject` stands in `relation` to.
    pub fn objects_of(&self, subject: &str, relation: &str) -> Vec<&str> {
        self.triples
            .iter()
            .filter(|t| t.subject == subject && t.relation == relation && t.holds_now())
            .map(|t| t.object.as_str())
            .collect()
    }

    /// Every relation name a subject participates in — capability discovery, the reflective read
    /// that lets an agent find out what it can traverse rather than being told.
    pub fn relations_of(&self, subject: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for t in self
            .triples
            .iter()
            .filter(|t| t.subject == subject && t.holds_now())
        {
            if !out.contains(&t.relation.as_str()) {
                out.push(&t.relation);
            }
        }
        out
    }

    /// Drop every tuple mentioning `entity` on either side. Returns how many were removed.
    ///
    /// Erasure, not invalidation — the one operation that must leave no trace, because "right to
    /// be forgotten" is not satisfied by a row marked no-longer-true.
    pub fn forget(&mut self, entity: &str) -> usize {
        let before = self.triples.len();
        for t in self
            .triples
            .iter()
            .filter(|t| t.subject == entity || t.object == entity)
        {
            self.tuples
                .remove(&relationship_coord(&t.subject, &t.relation, &t.object));
        }
        self.triples
            .retain(|t| t.subject != entity && t.object != entity);
        before - self.triples.len()
    }

    pub fn check(
        &self,
        subject: impl AsRef<str>,
        relation: impl AsRef<str>,
        object: impl AsRef<str>,
    ) -> bool {
        self.tuples.has(&relationship_coord(
            subject.as_ref(),
            relation.as_ref(),
            object.as_ref(),
        )) || self.tuples.has(&relationship_coord(
            subject.as_ref(),
            relation.as_ref(),
            "*",
        ))
    }
}

impl Default for Relationships {
    fn default() -> Self {
        Relationships::new()
    }
}

fn relationship_coord(subject: &str, relation: &str, object: &str) -> u64 {
    subject.coord().wrapping_mul(PHI)
        ^ relation.coord().wrapping_mul(PHI.rotate_left(17))
        ^ object.coord()
}
