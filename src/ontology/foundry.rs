//! The Foundry catalogue vocabulary — the type-level half of the ontology.
//!
//! Split out of `src/ontology/mod.rs` unchanged. `use super::*` reaches the parent's schema and
//! instance types (`FieldType`, `Property`, `Schema`, `Entity`, …) without any of them
//! being opened up: privacy reaches descendants.

use super::*;

// ═══════════════════════════════════════════════════════════════════════════════
// §3. PALANTIR-STYLE ONTOLOGY PRIMITIVES — the type system we extracted from Foundry
// ═══════════════════════════════════════════════════════════════════════════════
//
// These primitives collapse Palantir's Ontology into the same in-house schema/entity
// model. They are the vocabulary the webgui, workflows, and IotaDB store share.
//
//   Object type  ↔ Schema  (the type contract)
//   Object       ↔ Entity  (the instance)
//   Property     ↔ Property (the field/value)
//   Link type    ↔ Relationship (the edge type)
//   Action type  ↔ WorkflowStep (the operation)
//   Function     ↔ Function (the computation)
//
// See: https://www.palantir.com/docs/foundry/ontology/core-concepts/

/// A space is the namespace/tenant boundary for ontology types. Equivalent to Palantir's
/// "space" or "project" grouping primitive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Space {
    pub space_id: String,
    pub name: String,
    pub description: String,
    pub created_at: String,
}

/// A value type is a semantic wrapper around a base field type with constraints and metadata.
/// Palantir's value types (email, URL, UUID, enumeration) are created per-space; here they are
/// first-class ontology types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct ValueType {
    pub value_type_id: String,
    pub name: String,
    pub description: String,
    pub base_type: FieldType,
    pub constraints: Vec<FieldConstraint>,
}

/// A property type defines a characteristic of an object type, analogous to a column in a dataset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct PropertyType {
    pub property_type_id: String,
    pub name: String,
    pub description: String,
    pub value_type: ValueType,
    pub required: bool,
    pub primary_key: bool,
    pub shared: bool,
}

/// A link type defines a relationship between two object types, with cardinality.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct LinkType {
    pub link_type_id: String,
    pub name: String,
    pub description: String,
    pub from_object_type_id: String,
    pub to_object_type_id: String,
    pub cardinality: Cardinality,
    /// The broader `LinkType` this one specializes (e.g. `"http_calls"` specializes `"calls"`).
    /// `None` for a root concept. Mirrors [`ObjectType::extends`] exactly — same mechanism, one
    /// less concept to hold in your head: link types specialize the same way object types do.
    /// Serialized only when present, so existing JSON round-trips byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specializes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    OneToOne,
    OneToMany,
    ManyToOne,
    ManyToMany,
}

/// An action type defines a set of changes to objects, properties, and links that can be made
/// all at once, with parameters, rules, and side effects. This is the operational face of the
/// ontology.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct ActionType {
    pub action_type_id: String,
    pub name: String,
    pub description: String,
    pub parameters: Vec<PropertyType>,
    pub effects: Vec<ActionEffect>,
    pub rules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum ActionEffect {
    SetProperty {
        object_type_id: String,
        property_name: String,
    },
    AddLink {
        link_type_id: String,
    },
    RemoveLink {
        link_type_id: String,
    },
    CreateObject {
        object_type_id: String,
    },
    DeleteObject {
        object_type_id: String,
    },
    Custom(String),
}

// ── Palantir-compatible action extensions ───────────────────────────────

/// A typed parameter for an action, with default value, validation, and dropdown
/// configuration — matching Palantir's Action Parameters spec.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionParameter {
    pub param_id: String,
    pub name: String,
    pub description: String,
    pub value_type: ValueType,
    pub required: bool,
    pub default_value: Option<PropertyValue>,
    /// For object dropdown parameters: which object type to search
    pub object_type_filter: Option<String>,
    /// Validation constraints
    pub constraints: Vec<FieldConstraint>,
}

/// A typed validation rule — richer than a plain string.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionRule {
    /// A property must satisfy a constraint.
    PropertyConstraint {
        object_type_id: String,
        property_name: String,
        constraint: FieldConstraint,
    },
    /// A parameter must be non-null.
    RequiredParameter(String),
    /// Custom validation expression (function-backed in Palantir).
    Custom(String),
}

/// Conditions that must be met for an action to be submitted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmissionCriteria {
    pub description: String,
    pub rules: Vec<ActionRule>,
}

/// A side effect triggered on action submission.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    /// Send a notification to users/groups.
    Notification {
        recipients: Vec<String>,
        title: String,
        body: String,
    },
    /// Invoke a webhook URL.
    Webhook {
        url: String,
        headers: Vec<(String, String)>,
    },
    /// Trigger a scheduled build.
    TriggerSchedule { schedule_id: String },
    /// Custom side effect (function-backed in Palantir).
    Custom(String),
}

/// An extended action type with full Palantir-compatible surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionTypeExtended {
    pub action_type_id: String,
    pub name: String,
    pub description: String,
    pub parameters: Vec<ActionParameter>,
    pub effects: Vec<ActionEffect>,
    pub rules: Vec<ActionRule>,
    pub submission_criteria: Option<SubmissionCriteria>,
    pub side_effects: Vec<SideEffect>,
    pub allowed_roles: Vec<String>,
    pub revertable: bool,
}

/// An object set — a group of object instances with aggregation support.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectSet {
    pub object_set_id: String,
    pub name: String,
    pub description: String,
    pub object_type_id: String,
    pub filter: Option<String>,
    pub aggregations: Vec<Aggregation>,
}

/// A computed aggregation over an object set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aggregation {
    Count(u64),
    Sum { property_name: String, value: f64 },
    Avg { property_name: String, value: f64 },
    Min { property_name: String, value: f64 },
    Max { property_name: String, value: f64 },
}

/// A shared property — reusable across multiple object types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedProperty {
    pub shared_property_id: String,
    pub name: String,
    pub description: String,
    pub value_type: ValueType,
    pub applied_objects: Vec<String>,
}

// ── Interface — polymorphic ObjectType support ─────────────────────────
/// An Interface defines a shape that multiple ObjectTypes can implement.
/// Enables polymorphic queries: search all ObjectTypes that implement
/// `Locatable` and access their `latitude`/`longitude` properties regardless
/// of the underlying ObjectType.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Interface {
    pub interface_id: String,
    pub name: String,
    pub description: String,
    /// The property types that implementing object types must provide.
    pub property_types: Vec<PropertyType>,
    /// Link types that implementing object types must support.
    pub link_type_ids: Vec<String>,
}

/// An InterfaceImplementation — which ObjectType implements which Interface,
/// and how its properties map to the interface's properties.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InterfaceImplementation {
    pub interface_id: String,
    pub object_type_id: String,
    /// Maps interface property name → object type property name.
    /// When names match, this can be empty.
    pub property_mapping: Vec<(String, String)>,
}

// ── Object View — pre-configured per-object display ─────────────────────
/// An Object View defines how a single object instance is rendered in the UI.
/// Mapping to Palantir's Object Views which combine properties, links,
/// embedded apps, and visualizations on one page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectView {
    pub view_id: String,
    pub name: String,
    pub description: String,
    pub object_type_id: String,
    /// Which properties to show (in order), optionally with format overrides.
    pub properties: Vec<ObjectViewProperty>,
    /// Which link types to show in the linked-objects panel.
    pub link_type_ids: Vec<String>,
    /// Embedded tabs (visualizations, dashboards, applications).
    pub tabs: Vec<ObjectViewTab>,
    /// Row-level security filter (iotadb relationship expression).
    pub security_filter: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectViewProperty {
    pub property_name: String,
    pub label: Option<String>,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectViewTab {
    /// An embedded chart/visualization.
    Visualization { title: String, config: String },
    /// An embedded Workshop application.
    Application {
        title: String,
        app_id: String,
        config: String,
    },
    /// Related linked objects grouped by link type.
    LinkedObjects { link_type_id: String, title: String },
    /// A markdown/HTML note.
    Note { title: String, body: String },
}

// ── Scenario — what-if analysis ────────────────────────────────────────
/// A Scenario is a fork of the ontology state for what-if analysis.
/// Users can clone the current state, apply hypothetical changes, compare
/// with the original, and either merge or discard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scenario {
    pub scenario_id: String,
    pub name: String,
    pub description: String,
    pub base_ontology_id: String,
    pub created_by: String,
    pub created_at: String,
    /// The diff from the base — a list of changes applied in this scenario.
    pub edits: Vec<OntologyEdit>,
    /// Status: draft, active, merged, discarded
    pub status: String,
}

/// A single edit in a scenario or action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OntologyEdit {
    CreateObject {
        object_type_id: String,
        object_id: String,
        properties: Vec<Property>,
    },
    UpdateObject {
        object_type_id: String,
        object_id: String,
        properties: Vec<Property>,
    },
    DeleteObject {
        object_type_id: String,
        object_id: String,
    },
    AddLink {
        from_object_type_id: String,
        from_id: String,
        to_object_type_id: String,
        to_id: String,
        link_type_id: String,
    },
    RemoveLink {
        from_object_type_id: String,
        from_id: String,
        to_object_type_id: String,
        to_id: String,
        link_type_id: String,
    },
}

// ── Vertex — graph template visualization ──────────────────────────────
/// A Vertex graph template defines how objects and links are rendered in a
/// force-directed or layered graph. Matches Palantir's Vertex application.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphTemplate {
    pub template_id: String,
    pub name: String,
    pub description: String,
    pub node_types: Vec<GraphNodeType>,
    pub edge_types: Vec<GraphEdgeType>,
    pub layout: GraphLayout,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNodeType {
    pub object_type_id: String,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub label_property: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphEdgeType {
    pub link_type_id: String,
    pub color: Option<String>,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphLayout {
    ForceDirected { padding: f64, node_spacing: f64 },
    Layered { direction: String },
    Radial { root_type: String },
    Grid,
}

// ── Ontology Branch — version control for the ontology schema ──────────
/// A Branch is an isolated copy of an ontology's schema+data for development.
/// Branches can be created, edited, diffed, merged, and deleted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OntologyBranch {
    pub branch_id: String,
    pub name: String,
    pub description: String,
    pub base_ontology_id: String,
    pub parent_branch_id: Option<String>,
    pub created_by: String,
    pub created_at: String,
    pub status: BranchStatus,
    pub changes: Vec<BranchChange>,
    pub merge_target: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchStatus {
    Active,
    Merged,
    Abandoned,
    Proposed,
}

/// A schema-level change within an ontology branch — adding/modifying/
/// removing object types, properties, link types, or action types.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchChange {
    AddObjectType {
        object_type: ObjectType,
    },
    RemoveObjectType {
        object_type_id: String,
    },
    AddProperty {
        object_type_id: String,
        property: PropertyType,
    },
    RemoveProperty {
        object_type_id: String,
        property_name: String,
    },
    AddLinkType {
        link_type: LinkType,
    },
    RemoveLinkType {
        link_type_id: String,
    },
    AddActionType {
        action_type: ActionType,
    },
    RemoveActionType {
        action_type_id: String,
    },
}

/// A function is a computation over the ontology, backed by TypeScript or Python. Functions are
/// the bridge between raw data/models and ontology objects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Function {
    pub function_id: String,
    pub name: String,
    pub description: String,
    pub language: String,
    pub source: String,
    pub input_object_type_ids: Vec<String>,
    pub output_value_type: ValueType,
}

/// A dataset is the digital asset that backs objects, analogous to Palantir's "dataset" or
/// "virtual table".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Dataset {
    pub dataset_id: String,
    pub name: String,
    pub description: String,
    pub location: String,
    pub schema: Schema,
}

/// A model is an AI/ML artifact that can be bound to the ontology for inference.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Model {
    pub model_id: String,
    pub name: String,
    pub description: String,
    pub model_type: String,
    pub deployment: String,
    pub input_object_type_ids: Vec<String>,
    pub output_object_type_ids: Vec<String>,
}

/// An object type is the Palantir-style schema definition of a real-world entity or event.
/// It is the type-level contract from which objects (instances/entities) are derived.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct ObjectType {
    pub object_type_id: String,
    pub name: String,
    pub description: String,
    pub space_id: String,
    /// The parent ObjectType this type specializes (e.g. `"grc_findings"` extends `"event"`).
    /// `None` for the core parents themselves (`entity`, `event`, `asset`, …). The reflective
    /// ontology generator fills this from the iotadb model's `parent` annotation; the
    /// MANUFACTURING/MEDICAL ontologies already carry `"extends"` in their JSON — the lifter
    /// reads it into this field, so `extends` is first-class everywhere the ontology is served.
    /// Serialized only when present, so existing JSON round-trips byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    pub property_types: Vec<PropertyType>,
    pub link_type_ids: Vec<String>,
    pub action_type_ids: Vec<String>,
    pub dataset_ids: Vec<String>,
    pub model_ids: Vec<String>,
}

/// A complete ontology: the catalog of types, spaces, datasets, and models for a project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Ontology {
    pub ontology_id: String,
    pub name: String,
    pub description: String,
    pub spaces: Vec<Space>,
    pub object_types: Vec<ObjectType>,
    pub value_types: Vec<ValueType>,
    pub link_types: Vec<LinkType>,
    pub action_types: Vec<ActionType>,
    pub functions: Vec<Function>,
    pub datasets: Vec<Dataset>,
    pub models: Vec<Model>,
}

// ── a tracker, as data ──────────────────────────────────────────────────────
//
// Everything below is an `Ontology` value. There is no `Priority` enum, no `Team` struct, no new
// field on any Rust type — Linear's shape is *rows*, loaded with
// [`OntologyStore::load_ontology`](crate::OntologyStore::load_ontology), stored
// through iotadb's faces, and rendered from the object types rather than from screens that
// hard-code them.
//
// That is the difference that matters for parity. Adding `priority: Priority` to a struct buys
// one field and costs a migration, a snapshot format change, and a renderer edit. Adding a
// `PropertyType` buys the field *and* filtering, grouping, sorting, the action that sets it, and
// the projection to every backend `dbx_ontology` already speaks — because each of those reads the
// ontology instead of matching on a Rust enum.
//
// The vocabulary is Linear's because it is the one people already have words for. Teams own the
// issue prefix, issues carry a priority and an estimate, cycles are time-boxed, and the relations
// are the four Linear has.

fn value_type(
    id: &str,
    name: &str,
    base: FieldType,
    constraints: Vec<FieldConstraint>,
) -> ValueType {
    ValueType {
        value_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        base_type: base,
        constraints,
    }
}

fn property(id: &str, name: &str, vt: ValueType, required: bool) -> PropertyType {
    PropertyType {
        property_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        value_type: vt,
        required,
        primary_key: id.ends_with(".id"),
        shared: false,
    }
}

fn object_type(
    id: &str,
    name: &str,
    props: Vec<PropertyType>,
    links: &[&str],
    actions: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        space_id: "tracker".to_string(),
        extends: None,
        property_types: props,
        link_type_ids: links.iter().map(|s| s.to_string()).collect(),
        action_type_ids: actions.iter().map(|s| s.to_string()).collect(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
    }
}

fn link(id: &str, name: &str, from: &str, to: &str, card: Cardinality) -> LinkType {
    LinkType {
        link_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        from_object_type_id: from.to_string(),
        to_object_type_id: to.to_string(),
        cardinality: card,
        specializes: None,
    }
}

fn act(id: &str, name: &str, params: Vec<PropertyType>, effects: Vec<ActionEffect>) -> ActionType {
    ActionType {
        action_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        parameters: params,
        effects,
        rules: Vec::new(),
    }
}

/// The tracker ontology: teams, issues, cycles, projects, labels, comments.
///
/// `priority` is a `OneOf` constraint rather than an enum, which is what makes it *data*: a team
/// that wants a sixth level edits a row, and filtering, grouping and the set-priority action all
/// follow without a recompile.
pub fn tracker_ontology() -> Ontology {
    let text = || value_type("vt.text", "Text", FieldType::String, Vec::new());
    let number = || value_type("vt.number", "Number", FieldType::Number, Vec::new());
    let day = || value_type("vt.day", "Day", FieldType::Date, Vec::new());
    let boolean = || value_type("vt.bool", "Boolean", FieldType::Boolean, Vec::new());
    // The planning ladder rung (workorder-types `CycleKind`): arcs inside horizons inside trains
    // inside stable lines. A value set, so a team that plans in other rungs edits this row.
    let cycle_kind = || {
        value_type(
            "vt.cycle_kind",
            "Cycle kind",
            FieldType::Enum(vec![
                "arc".into(),
                "horizon".into(),
                "train".into(),
                "stable_line".into(),
            ]),
            Vec::new(),
        )
    };
    // An Operately-style project is an effort with a lifecycle of its own, apart from its issues'.
    let project_state = || {
        value_type(
            "vt.project_state",
            "Project state",
            FieldType::Enum(vec!["active".into(), "paused".into(), "closed".into()]),
            Vec::new(),
        )
    };
    // Owner-decided (2026-11-30) check-in / project health vocabulary: three judged states and
    // three lifecycle states.
    let health = || {
        value_type(
            "vt.health",
            "Health",
            FieldType::Enum(vec![
                "on_track".into(),
                "caution".into(),
                "off_track".into(),
                "pending".into(),
                "paused".into(),
                "closed".into(),
            ]),
            Vec::new(),
        )
    };
    // `FieldType::Enum` already *is* the constrained-value mechanism — the allowed set lives in
    // the type, so a team adding a sixth level edits this row and every filter, grouping and
    // validation follows.
    let priority = || {
        value_type(
            "vt.priority",
            "Priority",
            FieldType::Enum(vec![
                "urgent".into(),
                "high".into(),
                "medium".into(),
                "low".into(),
                "none".into(),
            ]),
            Vec::new(),
        )
    };
    let group = || {
        value_type(
            "vt.state_group",
            "Lifecycle group",
            FieldType::Enum(vec![
                "backlog".into(),
                "unstarted".into(),
                "started".into(),
                "completed".into(),
                "cancelled".into(),
            ]),
            Vec::new(),
        )
    };

    let object_types = vec![
        object_type(
            "ot.team",
            "Team",
            vec![
                property("ot.team.id", "id", text(), true),
                property("ot.team.key", "key", text(), true),
                property("ot.team.name", "name", text(), true),
                // The counter behind ENG-142. A property, so a team's numbering is inspectable
                // and transferable rather than hidden in a struct field.
                property("ot.team.next_number", "next_number", number(), true),
                // From nexus's project row (the Kaneo project): the URL slug, display, ordering
                // and visibility. Audit timestamps are not properties: they come from the event
                // stream. The workspace is a link (`lt.team_workspace`, catalogue `portfolio`).
                property("ot.team.slug", "slug", text(), false),
                property("ot.team.icon", "icon", text(), false),
                property("ot.team.description", "description", text(), false),
                property("ot.team.position", "position", number(), false),
                property("ot.team.private", "private", boolean(), false),
                property("ot.team.archived", "archived", boolean(), false),
                // Kaneo 2.50: a project's board can roll subtasks up into the parent's view.
                property(
                    "ot.team.include_subtasks",
                    "include_subtasks",
                    boolean(),
                    false,
                ),
            ],
            &["lt.team_issues"],
            &[],
        ),
        object_type(
            "ot.issue",
            "Issue",
            vec![
                property("ot.issue.id", "id", text(), true),
                property("ot.issue.identifier", "identifier", text(), false),
                property("ot.issue.title", "title", text(), true),
                property("ot.issue.description", "description", text(), false),
                property("ot.issue.priority", "priority", priority(), false),
                property("ot.issue.state", "state", text(), true),
                property("ot.issue.state_group", "state_group", group(), true),
                property("ot.issue.estimate", "estimate", number(), false),
                property("ot.issue.start_day", "start_day", day(), false),
                property("ot.issue.due_day", "due_day", day(), false),
                // Per-team sequence number: `identifier` is the team key plus this.
                property("ot.issue.number", "number", number(), false),
                // Order within a board column.
                property("ot.issue.position", "position", number(), false),
                // Set when the issue entered a terminal state; burndown reads this.
                property("ot.issue.completed_day", "completed_day", day(), false),
                // Who asked, and for which customer. Empty means staff-originated. Present from
                // the start so a customer-facing reporter is not a later migration.
                property("ot.issue.requester", "requester", text(), false),
                property("ot.issue.customer", "customer", text(), false),
                // Who last wrote to the issue through a handler.
                property("ot.issue.author", "author", text(), false),
                // Kaneo 2.50 recurrence: an RFC 5545 RRULE string (empty = not recurring), and
                // the day the next occurrence is due. Shared with the calendar feed (S16).
                property("ot.issue.recurrence", "recurrence", text(), false),
                property(
                    "ot.issue.next_occurrence_day",
                    "next_occurrence_day",
                    day(),
                    false,
                ),
            ],
            &[
                "lt.issue_assignee",
                "lt.issue_parent",
                "lt.issue_blocks",
                "lt.issue_cycle",
                "lt.issue_labels",
            ],
            &[
                "at.issue.transition",
                "at.issue.assign",
                "at.issue.prioritise",
                "at.issue.estimate",
            ],
        ),
        object_type(
            "ot.cycle",
            "Cycle",
            vec![
                property("ot.cycle.id", "id", text(), true),
                property("ot.cycle.name", "name", text(), true),
                property("ot.cycle.start_day", "start_day", day(), true),
                property("ot.cycle.end_day", "end_day", day(), true),
                property("ot.cycle.kind", "kind", cycle_kind(), false),
            ],
            &["lt.issue_cycle"],
            &[],
        ),
        object_type(
            "ot.project",
            "Project",
            vec![
                property("ot.project.id", "id", text(), true),
                property("ot.project.name", "name", text(), true),
                property("ot.project.target_day", "target_day", day(), false),
                // The Operately-style effort: described, dated, with a lifecycle and a check-in
                // rhythm. Champion, reviewer, contributors, milestones and goal are links in
                // catalogue `portfolio`.
                property("ot.project.description", "description", text(), false),
                property("ot.project.start_day", "start_day", day(), false),
                property("ot.project.closed_day", "closed_day", day(), false),
                property("ot.project.state", "state", project_state(), false),
                property(
                    "ot.project.next_check_in_day",
                    "next_check_in_day",
                    day(),
                    false,
                ),
                property("ot.project.private", "private", boolean(), false),
                // Health is the latest judged check-in health (or pending/paused/closed); the
                // pause day is set while state is `paused`. Reviewer is `lt.project_reviewer`.
                property("ot.project.health", "health", health(), false),
                property("ot.project.paused_day", "paused_day", day(), false),
            ],
            &[],
            &[],
        ),
        object_type(
            "ot.label",
            "Label",
            vec![
                property("ot.label.id", "id", text(), true),
                property("ot.label.name", "name", text(), true),
                property("ot.label.colour", "colour", text(), false),
            ],
            &["lt.issue_labels"],
            &[],
        ),
        // Activity: the append-only stream `OntologyStore::emit_event`/`poll_events` already
        // carries. Modelled so a comment is an object like anything else and can be linked,
        // searched and projected — not a second mechanism beside the entities.
        object_type(
            "ot.comment",
            "Comment",
            vec![
                property("ot.comment.id", "id", text(), true),
                property("ot.comment.body", "body", text(), true),
                property("ot.comment.author", "author", text(), true),
                property("ot.comment.at", "at", day(), true),
                property("ot.comment.updated_day", "updated_day", day(), false),
            ],
            &["lt.comment_issue"],
            &[],
        ),
    ];

    let link_types = vec![
        link(
            "lt.team_issues",
            "issues",
            "ot.team",
            "ot.issue",
            Cardinality::OneToMany,
        ),
        link(
            "lt.issue_assignee",
            "assignee",
            "ot.issue",
            "ot.person",
            // Many: nexus stores `assignee_ids` as a list and Operately tasks carry an
            // `assignees` list. It was ManyToOne; workorder-types' single `assignee` is now
            // "the primary assignee", the first of these.
            Cardinality::ManyToMany,
        ),
        link(
            "lt.issue_parent",
            "parent",
            "ot.issue",
            "ot.issue",
            Cardinality::ManyToOne,
        ),
        link(
            "lt.issue_blocks",
            "blocks",
            "ot.issue",
            "ot.issue",
            Cardinality::ManyToMany,
        ),
        link(
            "lt.issue_cycle",
            "cycle",
            "ot.issue",
            "ot.cycle",
            Cardinality::ManyToOne,
        ),
        link(
            "lt.issue_labels",
            "labels",
            "ot.issue",
            "ot.label",
            Cardinality::ManyToMany,
        ),
        link(
            "lt.comment_issue",
            "on",
            "ot.comment",
            "ot.issue",
            Cardinality::ManyToOne,
        ),
    ];

    let set = |prop: &str| ActionEffect::SetProperty {
        object_type_id: "ot.issue".into(),
        property_name: prop.into(),
    };
    let action_types = vec![
        act(
            "at.issue.transition",
            "Transition",
            vec![
                property("p.state", "state", text(), true),
                property("p.group", "group", group(), true),
            ],
            vec![set("state"), set("state_group")],
        ),
        act(
            "at.issue.assign",
            "Assign",
            vec![property("p.assignee", "assignee", text(), false)],
            vec![ActionEffect::AddLink {
                link_type_id: "lt.issue_assignee".into(),
            }],
        ),
        act(
            "at.issue.prioritise",
            "Set priority",
            vec![property("p.priority", "priority", priority(), true)],
            vec![set("priority")],
        ),
        act(
            "at.issue.estimate",
            "Estimate",
            vec![property("p.estimate", "estimate", number(), true)],
            vec![set("estimate")],
        ),
    ];

    Ontology {
        ontology_id: "tracker".into(),
        name: "Tracker".into(),
        description: "Issues, teams, cycles and projects — the delivery surface.".into(),
        spaces: vec![Space {
            space_id: "tracker".into(),
            name: "Tracker".into(),
            description: String::new(),
            created_at: String::new(),
        }],
        object_types,
        value_types: vec![
            text(),
            number(),
            day(),
            boolean(),
            cycle_kind(),
            project_state(),
            health(),
            priority(),
            group(),
        ],
        link_types,
        action_types,
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §5. WORKFLOWS — Clay-style enrichment plays
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Scrape,
    Search,
    Extract,
    Enrich,
    Transform,
    Filter,
    Score,
    Merge,
    Export,
    Redact,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub step_id: String,
    pub kind: StepKind,
    pub name: String,
    pub input_schema_id: Option<String>,
    pub output_schema_id: Option<String>,
    pub source_urls: Vec<String>,
    /// Step-specific configuration (e.g. `query`, `model`, `threshold`).
    pub config: Vec<Property>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub workflow_id: String,
    pub name: String,
    pub description: String,
    pub steps: Vec<WorkflowStep>,
    pub output_schema_id: String,
    pub created_at: String,
}

// ═══════════════════════════════════════════════════════════════════════════════
// §6. RELATIONSHIPS — the link/4th face of the ontology
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Relationship {
    pub relationship_id: String,
    pub from_entity_id: String,
    pub to_entity_id: String,
    pub relationship_type: String,
    pub properties: Vec<Property>,
}

impl Relationship {
    /// Construct an edge using the already-canonical subject IDs of its endpoints.
    /// Identity normalization belongs to `Entity::canonical`; edges only connect subjects.
    pub fn new(
        relationship_id: impl Into<String>,
        from_entity_id: impl Into<String>,
        to_entity_id: impl Into<String>,
        relationship_type: impl Into<String>,
        properties: Vec<Property>,
    ) -> Self {
        Self {
            relationship_id: relationship_id.into(),
            from_entity_id: from_entity_id.into(),
            to_entity_id: to_entity_id.into(),
            relationship_type: relationship_type.into(),
            properties,
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §7. PROJECT — namespace for schemas, workflows, entities, and relationships
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub project_id: String,
    pub name: String,
    pub description: String,
    pub schemas: Vec<Schema>,
    pub workflows: Vec<Workflow>,
    pub entities: Vec<Entity>,
    pub relationships: Vec<Relationship>,
    pub created_at: String,
}
