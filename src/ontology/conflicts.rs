//! Scalar-property conflict detection and safe resolution — the gap `super::provenance` names
//! but doesn't fill.
//!
//! [`provenance::merge_facts`] already cites the proof for the safe case: entity resolution is a
//! set-union over episode edges, `merge_BU_converges`-shaped, conflict-free under any replay
//! order. Its doc comment also names what it deliberately does NOT do: "a future scalar-property
//! conflict resolver needs `merge_max_converges` ... or an equivalent CRDT, never bare LWW." This
//! module is that resolver, plus the detection step neither `Entity` nor `provenance` has today.
//!
//! The gap, concretely: `Entity::properties` holds one [`PropertyValue`] per name, and
//! `Entity::source_id` holds one origin. When episode A extracts a person's `title` as `"CEO"`
//! and episode B extracts it as `"Chairman"`, nothing compares the two `Entity`/`Property`
//! constructions against each other — whichever one a caller builds or persists last wins, with
//! no record the other ever existed. `semantica-agi/semantica`'s `conflicts` package
//! (`ConflictDetector`/`ConflictResolver`/`SourceTracker`, ~4200-star Python knowledge-graph
//! project) is the standing reference for "detect this before it's silently lost" — but only its
//! shape travels here, not its Python 1:1: its `voting` and `credibility_weighted` resolution
//! strategies, its TYPE/RELATIONSHIP/TEMPORAL/LOGICAL conflict classes, and its
//! `ConflictAnalyzer`/`InvestigationGuideGenerator`/`MethodRegistry` machinery have no proof
//! behind them in this corpus — they're policy, not verified merges, and are NOT ported. What IS
//! ported is the one shape this corpus can actually back:
//!
//! - **Detection** ([`detect_conflicts`]): find every `(entity, property)` where two episodes
//!   assert different SCALAR values. This is semantica's `VALUE_CONFLICT` — its only conflict
//!   class with a direct proof-backed resolution below. `Object`/`Array` properties are excluded
//!   on purpose: those are naturally a set/accumulate merge (`merge_NB_converges`/
//!   `merge_BU_converges` territory, already safe), not the scalar last-write hazard this module
//!   is about.
//! - **Resolution** ([`resolve_by_max`]): `merge_max_converges`
//!   (`proof/Closures/Applied/OntologyClosure.lean`, `origin/main`, `a314479`, 2026-08-07) —
//!   `max` over any `LinearOrder` is a CRDT. That proof is what closed the frontier
//!   `merge_B_order_matters` opened: bare last-write-wins on a scalar is not conflict-free (a
//!   concrete counterexample, `[(0,1),(0,2)]` vs. its permutation reading `1` vs. `2`), but a
//!   *versioned* last-write — highest trust weight, newest timestamp, any total order — is.
//!   `resolve_by_max` takes the ordering as a caller-supplied function rather than assuming
//!   "newest wins," matching the proof's generality over `LinearOrder`, not one hardcoded field.

use hashtrinity::{FoldExt, Table};

use super::*;

/// How a [`Conflict`] was found. One variant today — the one detector this module implements —
/// kept as an enum rather than a bare struct field so a future detector (type/temporal/…) has
/// somewhere to land without breaking every existing match on this field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// Two or more episodes asserted different scalar values for the same entity's property.
    /// The hazard `merge_B_order_matters` proves: resolving it by construction order (whichever
    /// `Entity` a caller happened to build last) is not conflict-free.
    ScalarValueDivergence,
}

/// A property where two or more episodes disagree on a scalar entity's value.
///
/// `competing` keeps every asserting episode paired with what it asserted, in the order
/// [`detect_conflicts`] encountered them — this is the record `Entity`'s single
/// `properties: Vec<Property>` structurally cannot hold once two sources disagree. Resolving is a
/// separate, explicit step ([`resolve_by_max`]); a `Conflict` on its own makes no claim about
/// which value is right.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub entity_id: String,
    pub property_name: String,
    /// `(episode_id, value)` for every episode that asserted a scalar value for this property.
    /// At least two entries by construction — [`detect_conflicts`] only emits a `Conflict` when
    /// the values actually diverge, so a single asserting episode never produces one.
    pub competing: Vec<(String, PropertyValue)>,
    pub detected_by: ConflictKind,
}

/// Scalar variants only. `Object`/`Array` ride the set/accumulate merges
/// (`merge_NB_converges`/`merge_BU_converges`) and are already conflict-free by union; `Null`
/// marks absence, not a competing assertion. `merge_B_order_matters` is about the Map/B face —
/// one value replacing another — which is exactly the scalar case and only the scalar case.
fn is_scalar(value: &PropertyValue) -> bool {
    !matches!(
        value,
        PropertyValue::Object(_) | PropertyValue::Array(_) | PropertyValue::Null
    )
}

/// True when the asserted values are not all equal. Two (or twenty) episodes asserting the SAME
/// value is agreement, not a conflict — flagging it would be noise, not detection. Only a real
/// mismatch fires.
fn diverges(values: &[(String, PropertyValue)]) -> bool {
    match values.split_first() {
        Some((first, rest)) => rest.iter().any(|(_, v)| v != &first.1),
        None => false,
    }
}

/// Find every `(entity, property)` where two episodes assert different scalar values.
///
/// `assertions` is `(episode_id, Entity)` — one entry per episode's extraction, NOT one entry
/// per logical entity. That's the real shape: `Entity` has no `episode_id` field (only
/// `source_id`, the same single-origin defect `super::provenance`'s module doc names for facts),
/// so the caller — whoever ran each episode's extraction — is the one place that knows which
/// episode produced which `Entity`. Multiple entries sharing an `entity_id` is the normal case
/// this function exists to check, not an error.
///
/// Grouping is `hashtrinity::Table`/`FoldExt::group_by` (fold/AGENTS.md: no raw
/// `HashMap::entry().or_insert()` in this crate) keyed on `(entity_id, property_name)` — a
/// `(String, String)` tuple, `Coord` because `String: Coord` and tuples of `Coord` are `Coord`.
pub fn detect_conflicts(assertions: &[(String, Entity)]) -> Vec<Conflict> {
    let by_property: Table<(String, String), Vec<(String, PropertyValue)>> = assertions
        .iter()
        .flat_map(|(episode_id, entity)| {
            let episode_id = episode_id.clone();
            let entity_id = entity.entity_id.clone();
            entity
                .properties
                .iter()
                .filter(|p| is_scalar(&p.value))
                .map(move |p| {
                    (
                        (entity_id.clone(), p.name.clone()),
                        (episode_id.clone(), p.value.clone()),
                    )
                })
        })
        .group_by(|pair| pair);

    by_property
        .iter()
        .filter_map(|(key, competing)| {
            diverges(competing).then(|| {
                let (entity_id, property_name) = key;
                Conflict {
                    entity_id: entity_id.clone(),
                    property_name: property_name.clone(),
                    competing: competing.clone(),
                    detected_by: ConflictKind::ScalarValueDivergence,
                }
            })
        })
        .collect()
}

/// Resolve a [`Conflict`] the way `merge_max_converges` proves safe: `max` over any
/// `LinearOrder` is a CRDT, so whichever competing value ranks highest under `order_key` is the
/// same answer regardless of what order the episodes were replayed in. `order_key` is Rust's
/// `Ord` standing in for the proof's `LinearOrder T` — a timestamp, a trust weight, a
/// `(source_priority, as_of)` tuple, anything totally ordered. This is deliberately NOT hardcoded
/// to "newest wins": the proof's generality is over *any* linear order, and Clay Townsend's
/// fusion provenance (`{field}_as_of` / source-trust weight, cited in the Lean docstring) is one
/// instance of it, not the definition.
///
/// Returns `None` only if `conflict.competing` is empty, which [`detect_conflicts`] never
/// produces (a `Conflict` always has at least two competing entries) but a hand-built `Conflict`
/// could.
///
/// Ties: `Iterator::max_by_key` keeps the last maximal element. The proof's `LinearOrder` is
/// total, so a caller whose `order_key` genuinely distinguishes every episode (as source
/// priorities do in the Lean file's closing note) never hits a tie; an `order_key` that can tie
/// is the caller's own choice to make ties order-dependent, not this function's.
pub fn resolve_by_max<'c, T: Ord>(
    conflict: &'c Conflict,
    mut order_key: impl FnMut(&str, &PropertyValue) -> T,
) -> Option<(&'c str, &'c PropertyValue)> {
    conflict
        .competing
        .iter()
        .max_by_key(|(episode_id, value)| order_key(episode_id, value))
        .map(|(episode_id, value)| (episode_id.as_str(), value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(id: &str, props: &[(&str, PropertyValue)]) -> Entity {
        Entity {
            entity_id: id.into(),
            schema_id: "person".into(),
            source_id: "unused".into(),
            properties: props
                .iter()
                .map(|(name, v)| Property::new(*name, v.clone()))
                .collect(),
            confidence: 1.0,
            extracted_at: String::new(),
        }
    }

    #[test]
    fn agreement_across_episodes_is_not_a_conflict() {
        let assertions = vec![
            (
                "ep:a".to_string(),
                entity(
                    "person:1",
                    &[("title", PropertyValue::String("CEO".into()))],
                ),
            ),
            (
                "ep:b".to_string(),
                entity(
                    "person:1",
                    &[("title", PropertyValue::String("CEO".into()))],
                ),
            ),
        ];
        assert!(
            detect_conflicts(&assertions).is_empty(),
            "two episodes asserting the same value agree — flagging it would be noise"
        );
    }

    #[test]
    fn two_episodes_asserting_different_scalars_is_detected() {
        // The example from the task: episode A says CEO, episode B says Chairman.
        let assertions = vec![
            (
                "ep:a".to_string(),
                entity(
                    "person:1",
                    &[("title", PropertyValue::String("CEO".into()))],
                ),
            ),
            (
                "ep:b".to_string(),
                entity(
                    "person:1",
                    &[("title", PropertyValue::String("Chairman".into()))],
                ),
            ),
        ];
        let conflicts = detect_conflicts(&assertions);
        assert_eq!(conflicts.len(), 1);
        let c = &conflicts[0];
        assert_eq!(c.entity_id, "person:1");
        assert_eq!(c.property_name, "title");
        assert_eq!(c.detected_by, ConflictKind::ScalarValueDivergence);
        let mut episodes: Vec<&str> = c.competing.iter().map(|(e, _)| e.as_str()).collect();
        episodes.sort();
        assert_eq!(episodes, vec!["ep:a", "ep:b"]);
    }

    #[test]
    fn only_the_diverging_property_is_flagged_not_the_whole_entity() {
        let assertions = vec![
            (
                "ep:a".to_string(),
                entity(
                    "person:1",
                    &[
                        ("title", PropertyValue::String("CEO".into())),
                        ("name", PropertyValue::String("Ada".into())),
                    ],
                ),
            ),
            (
                "ep:b".to_string(),
                entity(
                    "person:1",
                    &[
                        ("title", PropertyValue::String("Chairman".into())),
                        ("name", PropertyValue::String("Ada".into())),
                    ],
                ),
            ),
        ];
        let conflicts = detect_conflicts(&assertions);
        assert_eq!(conflicts.len(), 1, "name agreed, only title diverged");
        assert_eq!(conflicts[0].property_name, "title");
    }

    #[test]
    fn object_and_array_properties_are_out_of_scope() {
        // Object/Array ride the set/accumulate merges already proven safe by merge_NB_converges/
        // merge_BU_converges; this detector is scoped to the scalar (B-face) hazard only.
        let assertions = vec![
            (
                "ep:a".to_string(),
                entity(
                    "person:1",
                    &[(
                        "tags",
                        PropertyValue::Array(vec![PropertyValue::String("a".into())]),
                    )],
                ),
            ),
            (
                "ep:b".to_string(),
                entity(
                    "person:1",
                    &[(
                        "tags",
                        PropertyValue::Array(vec![PropertyValue::String("b".into())]),
                    )],
                ),
            ),
        ];
        assert!(detect_conflicts(&assertions).is_empty());
    }

    #[test]
    fn a_single_asserting_episode_never_conflicts_with_itself() {
        let assertions = vec![(
            "ep:a".to_string(),
            entity(
                "person:1",
                &[("title", PropertyValue::String("CEO".into()))],
            ),
        )];
        assert!(detect_conflicts(&assertions).is_empty());
    }

    /// `resolve_by_max` picking the highest-trust source, by trust weight (one instance of the
    /// `LinearOrder` the proof is generic over — not the only one, see the next test).
    #[test]
    fn resolve_by_max_picks_the_highest_trust_source() {
        let conflict = Conflict {
            entity_id: "person:1".into(),
            property_name: "title".into(),
            competing: vec![
                ("ep:intake-chat".into(), PropertyValue::String("CEO".into())),
                (
                    "ep:hr-system".into(),
                    PropertyValue::String("Chairman".into()),
                ),
            ],
            detected_by: ConflictKind::ScalarValueDivergence,
        };
        let trust = |episode: &str, _: &PropertyValue| match episode {
            "ep:hr-system" => 10,
            _ => 1,
        };
        let (winner_episode, winner_value) = resolve_by_max(&conflict, trust).unwrap();
        assert_eq!(winner_episode, "ep:hr-system");
        assert_eq!(winner_value, &PropertyValue::String("Chairman".into()));
    }

    /// The CRDT property itself: `merge_max_converges` says replicas that apply the same edits in
    /// ANY order converge. Same competing set, reversed, same `order_key` — same winner. This is
    /// the property `merge_B_order_matters` proves bare last-write-wins does NOT have (see the
    /// counterexample test below, for contrast).
    #[test]
    fn resolve_by_max_is_order_independent() {
        let forward = Conflict {
            entity_id: "e".into(),
            property_name: "p".into(),
            competing: vec![
                ("ep:1".into(), PropertyValue::Number(1.0)),
                ("ep:2".into(), PropertyValue::Number(2.0)),
            ],
            detected_by: ConflictKind::ScalarValueDivergence,
        };
        let mut reversed = forward.clone();
        reversed.competing.reverse();

        let by_episode_number = |episode: &str, _: &PropertyValue| {
            episode.trim_start_matches("ep:").parse::<u32>().unwrap()
        };
        let (fwd_ep, fwd_val) = resolve_by_max(&forward, by_episode_number).unwrap();
        let (rev_ep, rev_val) = resolve_by_max(&reversed, by_episode_number).unwrap();
        assert_eq!(fwd_ep, rev_ep);
        assert_eq!(fwd_val, rev_val);
        assert_eq!(fwd_ep, "ep:2", "ep:2 ranks highest under this order_key");
    }

    #[test]
    fn resolve_by_max_on_an_empty_conflict_is_none() {
        let empty = Conflict {
            entity_id: "e".into(),
            property_name: "p".into(),
            competing: vec![],
            detected_by: ConflictKind::ScalarValueDivergence,
        };
        assert!(resolve_by_max(&empty, |_, _: &PropertyValue| 0).is_none());
    }

    /// The counterexample `merge_B_order_matters` proves: naive last-write-wins (whichever edit
    /// applied LAST wins, no order/version compared) reads a DIFFERENT value depending on replay
    /// order, for the identical set of edits. Defined only here, `#[cfg(test)]`, specifically so
    /// nothing outside this test can call it by accident — see this module's doc comment and the
    /// task's constraint #4. This is `resolve_by_max`'s negative twin: the previous two tests show
    /// `resolve_by_max` is order-independent; this shows plain last-write is not.
    fn unsafe_last_write_wins_do_not_use_without_reading_this(
        edits: &[(&str, PropertyValue)],
    ) -> PropertyValue {
        edits.last().expect("at least one edit").1.clone()
    }

    #[test]
    fn unsafe_last_write_wins_is_order_dependent_proof_by_counterexample() {
        let a_then_b = [
            ("ep:a", PropertyValue::String("CEO".into())),
            ("ep:b", PropertyValue::String("Chairman".into())),
        ];
        let mut b_then_a = a_then_b.clone();
        b_then_a.reverse();

        let result_1 = unsafe_last_write_wins_do_not_use_without_reading_this(&a_then_b);
        let result_2 = unsafe_last_write_wins_do_not_use_without_reading_this(&b_then_a);
        assert_ne!(
            result_1, result_2,
            "same edits, different order, different answer — exactly merge_B_order_matters's \
             [(0,1),(0,2)] vs. its permutation reading 1 vs. 2. This is why resolve_by_max exists."
        );
    }
}
