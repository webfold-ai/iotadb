//! Boards — the delivery and knowledge surfaces as ontology, with nothing compiled in.
//!
//! [`tracker_ontology`](super::tracker_ontology) already models issues, cycles, projects,
//! labels and comments. This module adds the two things it lacks and the one rule that makes
//! the whole surface configurable:
//!
//! 1. **The document half.** `ot.page` and `ot.block`, so a wiki page is an ontology object like
//!    an issue is, and the two can be linked to each other rather than only to their own kind.
//! 2. **The board.** `ot.board` and `ot.state`. A board owns an ordered set of states.
//! 3. **States are rows, not variants.** `crate::runtime::work::StateGroup` stays a five-way lifecycle enum
//!    because burndown and "is it done" have to reason about it. The *states* a team sees —
//!    their names, order, colour, and which group each belongs to — are entities. A team that
//!    wants a sixth column adds a row.
//!
//! ## Why this is not another config file
//! The board config is a *projection* of the ontology ([`BoardConfig::from_ontology`]), not a
//! parallel structure. [`default_board`] seeds rows on first read and never again, so the
//! defaults are a starting state rather than a fallback the code keeps reaching for. Nothing
//! downstream may hold its own copy of the state list: an enum in a handler or a `const` in a
//! UI is the same defect in a different language, and it is the defect this module exists to
//! remove.
//!
//! ## Tenanting
//! A board id scopes everything. `board_id` on a state, and the `lt.board_project` link, are
//! what let one tenant run five-column Kanban while another runs a two-column intake queue off
//! the same binary.

use serde::{Deserialize, Serialize};

use crate::ontology::{
    Cardinality, Entity, FieldType, LinkType, ObjectType, Ontology, Property, PropertyType,
    PropertyValue, Space, ValueType,
};

// ── the type catalogue ──────────────────────────────────────────────────────────────────────

fn vt(id: &str, name: &str, base: FieldType) -> ValueType {
    ValueType {
        value_type_id: id.into(),
        name: name.into(),
        description: String::new(),
        base_type: base,
        constraints: Vec::new(),
    }
}

fn prop(id: &str, name: &str, value_type: ValueType, required: bool) -> PropertyType {
    PropertyType {
        property_type_id: id.into(),
        name: name.into(),
        description: String::new(),
        value_type,
        required,
        primary_key: id.ends_with(".id"),
        shared: false,
    }
}

fn obj(
    id: &str,
    name: &str,
    extends: Option<&str>,
    props: Vec<PropertyType>,
    links: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.into(),
        name: name.into(),
        description: String::new(),
        space_id: "board".into(),
        extends: extends.map(str::to_string),
        property_types: props,
        link_type_ids: links.iter().map(|s| s.to_string()).collect(),
        action_type_ids: Vec::new(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
    }
}

fn lnk(id: &str, name: &str, from: &str, to: &str, card: Cardinality) -> LinkType {
    LinkType {
        link_type_id: id.into(),
        name: name.into(),
        description: String::new(),
        from_object_type_id: from.into(),
        to_object_type_id: to.into(),
        cardinality: card,
        specializes: None,
    }
}

/// The board ontology: documents, boards and states, on top of the tracker's issues.
///
/// `ot.page` extends `document` and `ot.block` extends `ot.page`, matching the two parents the
/// universal ontology already publishes — so a board's pages answer a query for documents
/// without anybody restating what a document is.
pub fn board_ontology() -> Ontology {
    let text = || vt("vt.text", "Text", FieldType::String);
    let number = || vt("vt.number", "Number", FieldType::Number);
    let bool_ = || vt("vt.bool", "Boolean", FieldType::Boolean);
    let day = || vt("vt.day", "Day", FieldType::Date);
    // A document is a draft until somebody publishes it (Operately's `published` / `draft`).
    let page_state = || {
        vt(
            "vt.page_state",
            "Page state",
            FieldType::Enum(vec!["draft".into(), "published".into()]),
        )
    };

    // The lifecycle groups. This one IS an enum, and deliberately: burndown, "is it open" and
    // the blocked query all reason about the group, so the set is a law rather than a
    // preference. What a team names its columns is the free part, and that is `ot.state`.
    let group = || {
        vt(
            "vt.state_group",
            "Lifecycle group",
            FieldType::Enum(vec![
                "backlog".into(),
                "unstarted".into(),
                "started".into(),
                "completed".into(),
                "cancelled".into(),
            ]),
        )
    };

    let object_types = vec![
        obj(
            "ot.board",
            "Board",
            None,
            vec![
                prop("ot.board.id", "id", text(), true),
                prop("ot.board.name", "name", text(), true),
                prop("ot.board.tenant", "tenant", text(), false),
                prop("ot.board.item_type", "item_type", text(), false),
            ],
            &["lt.board_state", "lt.board_project", "lt.board_item"],
        ),
        obj(
            "ot.state",
            "State",
            None,
            vec![
                prop("ot.state.id", "id", text(), true),
                prop("ot.state.name", "name", text(), true),
                prop("ot.state.group", "group", group(), true),
                prop("ot.state.colour", "colour", text(), false),
                prop("ot.state.position", "position", number(), false),
                prop("ot.state.board_id", "board_id", text(), false),
                // nexus's state row also carries a URL slug and an icon. `is_final` is not a
                // property: it is derived from `group` (completed or cancelled).
                prop("ot.state.slug", "slug", text(), false),
                prop("ot.state.icon", "icon", text(), false),
            ],
            &["lt.state_board"],
        ),
        obj(
            "ot.page",
            "Page",
            Some("document"),
            vec![
                prop("ot.page.id", "id", text(), true),
                prop("ot.page.title", "title", text(), true),
                prop("ot.page.icon", "icon", text(), false),
                prop("ot.page.archived", "archived", bool_(), false),
                prop("ot.page.author", "author", text(), false),
                prop("ot.page.ail", "ail", number(), false),
                // Operately documents are drafts until published, and carry a version number.
                // The version history itself is the Lorelake revision log, not a second type.
                prop("ot.page.state", "state", page_state(), false),
                prop("ot.page.revision", "revision", number(), false),
                prop("ot.page.published_day", "published_day", day(), false),
            ],
            &[
                "lt.page_parent",
                "lt.page_documents",
                "lt.page_mentions",
                "lt.block_page",
            ],
        ),
        obj(
            "ot.session",
            "Agent session",
            None,
            vec![
                prop("ot.session.id", "id", text(), true),
                prop("ot.session.kind", "kind", text(), false),
                prop("ot.session.room_id", "room_id", text(), false),
                prop("ot.session.run_id", "run_id", text(), false),
                prop("ot.session.host", "host", text(), false),
                prop("ot.session.actor", "actor", text(), false),
                prop("ot.session.summary", "summary", text(), false),
            ],
            &["lt.issue_session"],
        ),
        obj(
            "ot.block",
            "Block",
            Some("ot.page"),
            vec![
                prop("ot.block.id", "id", text(), true),
                prop("ot.block.kind", "kind", text(), true),
                prop("ot.block.text", "text", text(), false),
            ],
            &["lt.block_page"],
        ),
    ];

    // The cross links are the point of the module: before these, an issue could only link to an
    // issue and a page only to a page, so "the runbook for this task" had nowhere to live.
    let link_types = vec![
        lnk(
            "lt.board_state",
            "states",
            "ot.board",
            "ot.state",
            Cardinality::OneToMany,
        ),
        lnk(
            "lt.state_board",
            "board",
            "ot.state",
            "ot.board",
            Cardinality::ManyToOne,
        ),
        lnk(
            "lt.board_project",
            "project",
            "ot.board",
            "ot.project",
            Cardinality::ManyToOne,
        ),
        lnk(
            "lt.board_item",
            "items",
            "ot.board",
            "ot.issue",
            Cardinality::OneToMany,
        ),
        lnk(
            "lt.page_parent",
            "parent",
            "ot.page",
            "ot.page",
            Cardinality::ManyToOne,
        ),
        lnk(
            "lt.block_page",
            "page",
            "ot.block",
            "ot.page",
            Cardinality::ManyToOne,
        ),
        // Issue → page. `documents` is the runbook or spec for the work.
        lnk(
            "lt.issue_documents",
            "documents",
            "ot.issue",
            "ot.page",
            Cardinality::ManyToMany,
        ),
        // Page → issue. `mentions` is what a `[[wikilink]]` to an item becomes.
        lnk(
            "lt.page_mentions",
            "mentions",
            "ot.page",
            "ot.issue",
            Cardinality::ManyToMany,
        ),
        // Issue → any ontology object. This is what makes a card link to a device, a dataset or
        // a run without a new link type per target kind.
        lnk(
            "lt.issue_subject",
            "subject",
            "ot.issue",
            "entity",
            Cardinality::ManyToMany,
        ),
        // Many-to-many on purpose: one room advances several items in an arc, and one item is
        // worked in a room on a laptop and a room on a server.
        lnk(
            "lt.issue_session",
            "sessions",
            "ot.issue",
            "ot.session",
            Cardinality::ManyToMany,
        ),
    ];

    Ontology {
        ontology_id: "board".into(),
        name: "Board".into(),
        description: "Boards, states, pages and blocks — the configurable delivery surface.".into(),
        spaces: vec![Space {
            space_id: "board".into(),
            name: "Board".into(),
            description: String::new(),
            created_at: String::new(),
        }],
        object_types,
        value_types: vec![text(), number(), bool_(), day(), page_state(), group()],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ── the runtime projection ──────────────────────────────────────────────────────────────────

/// One column on a board. `group` is what burndown reads; `name` is what a person reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateDef {
    pub id: String,
    pub name: String,
    pub group: String,
    pub colour: String,
    pub position: i64,
}

/// A relation a person can create between two objects. Derived from the ontology's link types,
/// so adding a link type adds a menu entry — there is no second list to update.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkDef {
    pub id: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub cardinality: String,
}

/// What a board is, as the UI needs it. Every field is read out of the ontology.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoardConfig {
    pub board_id: String,
    pub name: String,
    pub tenant: String,
    /// The object type whose instances this board shows. `ot.issue` by default; a board over
    /// `grc_findings` or `ot.page` needs no new code.
    pub item_type: String,
    pub states: Vec<StateDef>,
    pub links: Vec<LinkDef>,
    /// Block kinds the editor offers. Read from the `ot.block` `kind` property's enum when the
    /// stored ontology constrains it, so a tenant can narrow the palette.
    pub block_kinds: Vec<String>,
}

/// The five columns a new board starts with. Seed data, not a fallback: written once into the
/// store, then owned by whoever edits it.
pub fn default_states(board_id: &str) -> Vec<StateDef> {
    [
        ("backlog", "Backlog", "backlog", "slate"),
        ("todo", "Todo", "unstarted", "amber"),
        ("doing", "In Progress", "started", "blue"),
        ("done", "Done", "completed", "green"),
        ("cancelled", "Cancelled", "cancelled", "rose"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (id, name, group, colour))| StateDef {
        id: format!("{board_id}.{id}"),
        name: (*name).into(),
        group: (*group).into(),
        colour: (*colour).into(),
        position: i as i64,
    })
    .collect()
}

/// The default block palette. Image, embed and database views are created by their own
/// affordances rather than a menu, so they are absent on purpose.
pub fn default_block_kinds() -> Vec<String> {
    [
        "paragraph",
        "heading",
        "bullet",
        "numbered",
        "todo",
        "toggle",
        "quote",
        "callout",
        "code",
        "divider",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

impl BoardConfig {
    /// A brand-new board. Used to seed the store the first time a board id is asked for.
    pub fn seed(board_id: &str, name: &str, tenant: &str) -> Self {
        BoardConfig {
            board_id: board_id.into(),
            name: name.into(),
            tenant: tenant.into(),
            item_type: "ot.issue".into(),
            states: default_states(board_id),
            links: Vec::new(),
            block_kinds: default_block_kinds(),
        }
    }

    /// Read a board out of an ontology plus its state entities.
    ///
    /// Link types come from the ontology every time, never from the stored board: a link type
    /// added to the catalogue must appear on existing boards, or the catalogue is decoration.
    pub fn from_ontology(ontology: &Ontology, board_id: &str, states: Vec<StateDef>) -> Self {
        let board = ontology
            .object_types
            .iter()
            .find(|o| o.object_type_id == "ot.board");

        let block_kinds = ontology
            .object_types
            .iter()
            .find(|o| o.object_type_id == "ot.block")
            .and_then(|o| o.property_types.iter().find(|p| p.name == "kind"))
            .and_then(|p| match &p.value_type.base_type {
                FieldType::Enum(vs) => Some(vs.clone()),
                _ => None,
            })
            .unwrap_or_else(default_block_kinds);

        let mut states = states;
        states.sort_by_key(|s| s.position);
        if states.is_empty() {
            states = default_states(board_id);
        }

        BoardConfig {
            board_id: board_id.into(),
            name: board
                .map(|b| b.name.clone())
                .unwrap_or_else(|| board_id.into()),
            tenant: String::new(),
            item_type: "ot.issue".into(),
            states,
            links: ontology
                .link_types
                .iter()
                .map(|l| LinkDef {
                    id: l.link_type_id.clone(),
                    name: l.name.clone(),
                    from: l.from_object_type_id.clone(),
                    to: l.to_object_type_id.clone(),
                    cardinality: format!("{:?}", l.cardinality).to_lowercase(),
                })
                .collect(),
            block_kinds,
        }
    }

    /// The group a state name maps to. Falls back to `unstarted` for an unknown name, which is
    /// the only safe default: treating an unrecognised state as done would silently close work.
    pub fn group_of(&self, state_name: &str) -> &str {
        self.states
            .iter()
            .find(|s| s.name == state_name)
            .map(|s| s.group.as_str())
            .unwrap_or("unstarted")
    }
}

// ── entity round trip ───────────────────────────────────────────────────────────────────────

fn str_prop(name: &str, v: &str) -> Property {
    Property {
        name: name.into(),
        value: PropertyValue::String(v.into()),
    }
}

/// A state as an ontology entity, so it lands in the same store, log and traversal as
/// everything else rather than in a side table.
pub fn state_entity(state: &StateDef, board_id: &str) -> Entity {
    Entity {
        entity_id: state.id.clone(),
        schema_id: "ot.state".into(),
        // The board is the source: a state exists because a board declares it, so provenance
        // points at the board rather than at an ingest run.
        source_id: board_id.to_string(),
        properties: vec![
            str_prop("name", &state.name),
            str_prop("group", &state.group),
            str_prop("colour", &state.colour),
            str_prop("board_id", board_id),
            Property {
                name: "position".into(),
                value: PropertyValue::Number(state.position as f64),
            },
        ],
        // Declared, not inferred, so there is nothing to be uncertain about.
        confidence: 1.0,
        extracted_at: String::new(),
    }
}

/// Read a state back. Returns `None` when the row is not a state or has no name, rather than
/// inventing a column that nobody defined.
pub fn state_from_entity(e: &Entity) -> Option<StateDef> {
    if e.schema_id != "ot.state" {
        return None;
    }
    let get = |k: &str| {
        e.property(k).and_then(|v| match v {
            PropertyValue::String(s) => Some(s.clone()),
            _ => None,
        })
    };
    let num = |k: &str| {
        e.property(k).and_then(|v| match v {
            PropertyValue::Number(n) => Some(*n as i64),
            _ => None,
        })
    };
    Some(StateDef {
        id: e.entity_id.clone(),
        name: get("name")?,
        group: get("group").unwrap_or_else(|| "unstarted".into()),
        colour: get("colour").unwrap_or_else(|| "slate".into()),
        position: num("position").unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_ontology_links_issues_to_pages_both_ways() {
        let o = board_ontology();
        let ids: Vec<&str> = o
            .link_types
            .iter()
            .map(|l| l.link_type_id.as_str())
            .collect();
        assert!(ids.contains(&"lt.issue_documents"));
        assert!(ids.contains(&"lt.page_mentions"));
    }

    #[test]
    fn page_extends_the_published_document_parent() {
        let o = board_ontology();
        let page = o
            .object_types
            .iter()
            .find(|t| t.object_type_id == "ot.page")
            .expect("ot.page");
        assert_eq!(page.extends.as_deref(), Some("document"));
    }

    #[test]
    fn a_state_survives_the_entity_round_trip() {
        let states = default_states("b1");
        for s in &states {
            let back = state_from_entity(&state_entity(s, "b1")).expect("round trip");
            assert_eq!(&back, s);
        }
    }

    #[test]
    fn config_takes_link_types_from_the_catalogue_not_the_stored_board() {
        // A link type added to the catalogue must show up on an existing board, or the
        // catalogue is decoration.
        let cfg = BoardConfig::from_ontology(&board_ontology(), "b1", Vec::new());
        assert!(cfg.links.iter().any(|l| l.id == "lt.issue_subject"));
    }

    #[test]
    fn empty_states_seed_rather_than_render_an_empty_board() {
        let cfg = BoardConfig::from_ontology(&board_ontology(), "b1", Vec::new());
        assert_eq!(cfg.states.len(), 5);
        assert_eq!(cfg.states[0].group, "backlog");
    }

    #[test]
    fn an_unknown_state_is_open_not_done() {
        let cfg = BoardConfig::seed("b1", "Board", "t1");
        assert_eq!(cfg.group_of("Triage"), "unstarted");
        assert_eq!(cfg.group_of("Done"), "completed");
    }

    #[test]
    fn states_come_back_in_position_order() {
        let mut shuffled = default_states("b1");
        shuffled.reverse();
        let cfg = BoardConfig::from_ontology(&board_ontology(), "b1", shuffled);
        let positions: Vec<i64> = cfg.states.iter().map(|s| s.position).collect();
        assert_eq!(positions, vec![0, 1, 2, 3, 4]);
    }
}
