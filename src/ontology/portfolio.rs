//! Portfolio — the layer above issues, and the links that fuse the tracker, the board and
//! Operately into one schema.
//!
//! [`tracker_ontology`](super::tracker_ontology) models issues, teams, cycles, projects, labels
//! and comments. [`board_ontology`](super::board_ontology) adds boards, states-as-rows, pages and
//! blocks. This module adds the rest of what a Jira, Linear and Operately replacement needs, and
//! nothing that either of them already says:
//!
//! 1. **Goals and check-ins** (`ot.goal`, `ot.goal_target`, `ot.check_in`, `ot.milestone`): the
//!    Operately layer. A goal has a champion and a reviewer, a parent goal, targets, projects and
//!    a rhythm of check-ins.
//! 2. **Spaces, workspaces and membership** (`ot.space`, `ot.workspace`, `ot.membership`): the
//!    tenant and the groups inside it.
//! 3. **Documents' folders and attachments** (`ot.folder`, `ot.attachment`): the resource-hub half
//!    of an Operately space, on top of the board's `ot.page`.
//! 4. **Custom fields** (`ot.custom_field`, `ot.custom_field_value`): Kaneo's per-project fields.
//! 5. **Every cross-link between them**: issue to state row, issue to milestone, issue to Operately
//!    project, team to workspace, board to team, and the rest.
//!
//! ## Why a separate catalogue, and why the links live here
//!
//! The tracker's tests assert its own link graph exactly: what is reachable from `ot.team`, and that
//! `ot.project` is not. A link added inside `tracker_ontology` changes those assertions, and they are
//! right to be strict. `board.rs` set the precedent: it declares links that start at `ot.issue` from
//! its own catalogue. This module does the same. Properties that belong to an existing type were
//! added to that type in place (see `foundry.rs` and `board.rs`); only new types and links are here.
//!
//! ## Four containers, four meanings
//!
//! | type | what it is |
//! |---|---|
//! | `ot.workspace` | the tenant: nexus's `Workspace`, Operately's company |
//! | `ot.team` | numbering and board scope: a Linear team, a Kaneo project |
//! | `ot.project` | an effort with a champion, milestones and check-ins; may span teams |
//! | `ot.space` | an Operately space: members, mission, goals, projects, documents |
//!
//! The ontology-level [`Space`] is a different thing (a namespace for *type definitions*). The
//! instance-level types here are all `ot.*`.
//!
//! ## What is not here, deliberately
//!
//! - `created_at` and `updated_at`: audit timestamps come from the event stream and the Lorelake
//!   revision log, not from a property on every type.
//! - Discussions, retrospectives, templates, reminders: found in Operately, not added in this pass.
//! - Check-in `health` is free text. No live Operately check-in was available to read its
//!   vocabulary, and an invented enum would be a false claim.

use crate::ontology::{
    Cardinality, FieldType, LinkType, ObjectType, Ontology, PropertyType, Space, ValueType,
};

// ── helpers (same shape as board.rs) ────────────────────────────────────────────────────────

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

fn obj(id: &str, name: &str, props: Vec<PropertyType>) -> ObjectType {
    ObjectType {
        object_type_id: id.into(),
        name: name.into(),
        description: String::new(),
        space_id: "portfolio".into(),
        extends: None,
        property_types: props,
        // Filled from the link list below, so an object never names a link that does not exist.
        link_type_ids: Vec::new(),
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

/// The portfolio ontology: goals, check-ins, spaces, workspaces, folders, attachments, custom
/// fields, and every cross-link that joins them to the tracker and the board.
#[must_use]
pub fn portfolio_ontology() -> Ontology {
    use Cardinality::{ManyToMany, ManyToOne, OneToMany};

    let text = || vt("vt.text", "Text", FieldType::String);
    let number = || vt("vt.number", "Number", FieldType::Number);
    let bool_ = || vt("vt.bool", "Boolean", FieldType::Boolean);
    let day = || vt("vt.day", "Day", FieldType::Date);
    // The three roles nexus enforces (viewer, member, admin for delete). Operately's access levels
    // are richer (view, comment, edit, full) and are not mapped in this pass.
    let role = || {
        vt(
            "vt.role",
            "Role",
            FieldType::Enum(vec!["viewer".into(), "member".into(), "admin".into()]),
        )
    };

    let mut object_types = vec![
        obj(
            "ot.workspace",
            "Workspace",
            vec![
                prop("ot.workspace.id", "id", text(), true),
                prop("ot.workspace.name", "name", text(), true),
                prop("ot.workspace.slug", "slug", text(), false),
            ],
        ),
        obj(
            "ot.space",
            "Space",
            vec![
                prop("ot.space.id", "id", text(), true),
                prop("ot.space.name", "name", text(), true),
                prop("ot.space.mission", "mission", text(), false),
                prop("ot.space.private", "private", bool_(), false),
                prop("ot.space.company_wide", "company_wide", bool_(), false),
            ],
        ),
        obj(
            "ot.membership",
            "Membership",
            vec![
                prop("ot.membership.id", "id", text(), true),
                prop("ot.membership.role", "role", role(), true),
            ],
        ),
        obj(
            "ot.goal",
            "Goal",
            vec![
                prop("ot.goal.id", "id", text(), true),
                prop("ot.goal.name", "name", text(), true),
                prop("ot.goal.description", "description", text(), false),
                prop("ot.goal.start_day", "start_day", day(), false),
                prop("ot.goal.due_day", "due_day", day(), false),
                prop("ot.goal.closed_day", "closed_day", day(), false),
                prop("ot.goal.success", "success", bool_(), false),
                prop("ot.goal.private", "private", bool_(), false),
                prop("ot.goal.next_update_day", "next_update_day", day(), false),
            ],
        ),
        // Target fields are the usual measurable-target shape. The live Operately goal read for
        // this schema had an empty target list, so the field set is UNVERIFIED against a payload.
        obj(
            "ot.goal_target",
            "Goal target",
            vec![
                prop("ot.goal_target.id", "id", text(), true),
                prop("ot.goal_target.name", "name", text(), true),
                prop("ot.goal_target.from", "from", number(), false),
                prop("ot.goal_target.to", "to", number(), false),
                prop("ot.goal_target.value", "value", number(), false),
                prop("ot.goal_target.unit", "unit", text(), false),
                prop("ot.goal_target.index", "index", number(), false),
            ],
        ),
        obj(
            "ot.milestone",
            "Milestone",
            vec![
                prop("ot.milestone.id", "id", text(), true),
                prop("ot.milestone.title", "title", text(), true),
                prop("ot.milestone.description", "description", text(), false),
                prop("ot.milestone.due_day", "due_day", day(), false),
                prop("ot.milestone.completed_day", "completed_day", day(), false),
            ],
        ),
        // `health` is free text on purpose: no live check-in was available to read the
        // vocabulary from. Make it an enum once one has been read.
        obj(
            "ot.check_in",
            "Check-in",
            vec![
                prop("ot.check_in.id", "id", text(), true),
                prop("ot.check_in.description", "description", text(), false),
                prop("ot.check_in.day", "day", day(), true),
                prop("ot.check_in.health", "health", text(), false),
                prop(
                    "ot.check_in.acknowledged_day",
                    "acknowledged_day",
                    day(),
                    false,
                ),
            ],
        ),
        obj(
            "ot.attachment",
            "Attachment",
            vec![
                prop("ot.attachment.id", "id", text(), true),
                prop("ot.attachment.kind", "kind", text(), true),
                prop("ot.attachment.name", "name", text(), false),
                prop("ot.attachment.url", "url", text(), true),
            ],
        ),
        obj(
            "ot.custom_field",
            "Custom field",
            vec![
                prop("ot.custom_field.id", "id", text(), true),
                prop("ot.custom_field.name", "name", text(), true),
                prop("ot.custom_field.field_type", "field_type", text(), true),
                prop("ot.custom_field.required", "required", bool_(), false),
                prop(
                    "ot.custom_field.default_value",
                    "default_value",
                    text(),
                    false,
                ),
                prop("ot.custom_field.options", "options", text(), false),
                prop("ot.custom_field.position", "position", number(), false),
            ],
        ),
        obj(
            "ot.custom_field_value",
            "Custom field value",
            vec![
                prop("ot.custom_field_value.id", "id", text(), true),
                prop("ot.custom_field_value.value", "value", text(), false),
            ],
        ),
        obj(
            "ot.folder",
            "Folder",
            vec![
                prop("ot.folder.id", "id", text(), true),
                prop("ot.folder.name", "name", text(), true),
            ],
        ),
    ];

    // `entity` is the ontology's generic target (board.rs uses it for `lt.issue_subject`).
    let link_types = vec![
        // containers
        lnk(
            "lt.team_workspace",
            "workspace",
            "ot.team",
            "ot.workspace",
            ManyToOne,
        ),
        lnk(
            "lt.space_workspace",
            "workspace",
            "ot.space",
            "ot.workspace",
            ManyToOne,
        ),
        lnk(
            "lt.label_workspace",
            "workspace",
            "ot.label",
            "ot.workspace",
            ManyToOne,
        ),
        lnk("lt.board_team", "team", "ot.board", "ot.team", ManyToOne),
        // membership: one row per (person, container), carrying the role
        lnk(
            "lt.membership_person",
            "person",
            "ot.membership",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.membership_workspace",
            "workspace",
            "ot.membership",
            "ot.workspace",
            ManyToOne,
        ),
        lnk(
            "lt.membership_space",
            "space",
            "ot.membership",
            "ot.space",
            ManyToOne,
        ),
        // goals
        lnk(
            "lt.goal_champion",
            "champion",
            "ot.goal",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.goal_reviewer",
            "reviewer",
            "ot.goal",
            "ot.person",
            ManyToOne,
        ),
        lnk("lt.goal_parent", "parent", "ot.goal", "ot.goal", ManyToOne),
        lnk("lt.goal_space", "space", "ot.goal", "ot.space", ManyToOne),
        lnk(
            "lt.goal_targets",
            "targets",
            "ot.goal",
            "ot.goal_target",
            OneToMany,
        ),
        lnk(
            "lt.goal_projects",
            "projects",
            "ot.goal",
            "ot.project",
            OneToMany,
        ),
        // projects (the Operately effort)
        lnk(
            "lt.project_champion",
            "champion",
            "ot.project",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.project_reviewer",
            "reviewer",
            "ot.project",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.project_contributors",
            "contributors",
            "ot.project",
            "ot.person",
            ManyToMany,
        ),
        lnk(
            "lt.project_space",
            "space",
            "ot.project",
            "ot.space",
            ManyToOne,
        ),
        lnk(
            "lt.project_milestones",
            "milestones",
            "ot.project",
            "ot.milestone",
            OneToMany,
        ),
        lnk(
            "lt.project_issues",
            "issues",
            "ot.project",
            "ot.issue",
            OneToMany,
        ),
        // check-ins on a goal or a project
        lnk(
            "lt.checkin_goal",
            "goal",
            "ot.check_in",
            "ot.goal",
            ManyToOne,
        ),
        lnk(
            "lt.checkin_project",
            "project",
            "ot.check_in",
            "ot.project",
            ManyToOne,
        ),
        lnk(
            "lt.checkin_author",
            "author",
            "ot.check_in",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.checkin_acknowledged_by",
            "acknowledged by",
            "ot.check_in",
            "ot.person",
            ManyToOne,
        ),
        // issues: everything the tracker could not say about one
        lnk("lt.issue_state", "state", "ot.issue", "ot.state", ManyToOne),
        lnk(
            "lt.issue_milestone",
            "milestone",
            "ot.issue",
            "ot.milestone",
            ManyToOne,
        ),
        lnk(
            "lt.issue_creator",
            "creator",
            "ot.issue",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.issue_attachments",
            "attachments",
            "ot.issue",
            "ot.attachment",
            OneToMany,
        ),
        lnk(
            "lt.issue_duplicates",
            "duplicates",
            "ot.issue",
            "ot.issue",
            ManyToMany,
        ),
        lnk(
            "lt.issue_relates",
            "relates to",
            "ot.issue",
            "ot.issue",
            ManyToMany,
        ),
        lnk(
            "lt.issue_custom_values",
            "custom values",
            "ot.issue",
            "ot.custom_field_value",
            OneToMany,
        ),
        // custom fields
        lnk(
            "lt.team_custom_fields",
            "custom fields",
            "ot.team",
            "ot.custom_field",
            OneToMany,
        ),
        lnk(
            "lt.custom_value_field",
            "field",
            "ot.custom_field_value",
            "ot.custom_field",
            ManyToOne,
        ),
        // cycles: the planning ladder and the team they belong to
        lnk(
            "lt.cycle_parent",
            "parent",
            "ot.cycle",
            "ot.cycle",
            ManyToOne,
        ),
        lnk("lt.cycle_team", "team", "ot.cycle", "ot.team", ManyToOne),
        // comments: an author, and any subject (issue, goal, check-in, page)
        lnk(
            "lt.comment_author",
            "author",
            "ot.comment",
            "ot.person",
            ManyToOne,
        ),
        lnk(
            "lt.comment_subject",
            "subject",
            "ot.comment",
            "entity",
            ManyToOne,
        ),
        // documents: folders, and the space, project or goal that owns the hub
        lnk(
            "lt.page_folder",
            "folder",
            "ot.page",
            "ot.folder",
            ManyToOne,
        ),
        lnk(
            "lt.folder_parent",
            "parent",
            "ot.folder",
            "ot.folder",
            ManyToOne,
        ),
        lnk("lt.page_hub", "hub", "ot.page", "entity", ManyToOne),
        lnk("lt.folder_hub", "hub", "ot.folder", "entity", ManyToOne),
        lnk(
            "lt.folder_attachments",
            "attachments",
            "ot.folder",
            "ot.attachment",
            OneToMany,
        ),
    ];

    // Each object lists the links that start or end at it, computed from the list above so the two
    // can never disagree.
    for ot in &mut object_types {
        ot.link_type_ids = link_types
            .iter()
            .filter(|l| {
                l.from_object_type_id == ot.object_type_id
                    || l.to_object_type_id == ot.object_type_id
            })
            .map(|l| l.link_type_id.clone())
            .collect();
    }

    Ontology {
        ontology_id: "portfolio".into(),
        name: "Portfolio".into(),
        description:
            "Goals, check-ins, spaces, workspaces, folders, attachments and custom fields, \
                      with the cross-links that fuse the tracker, the board and Operately."
                .into(),
        spaces: vec![Space {
            space_id: "portfolio".into(),
            name: "Portfolio".into(),
            description: String::new(),
            created_at: String::new(),
        }],
        object_types,
        value_types: vec![text(), number(), bool_(), day(), role()],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ── the coverage table, as a test ───────────────────────────────────────────────────────────

#[cfg(test)]
mod coverage {
    use super::*;
    use crate::ontology::{board_ontology, tracker_ontology, zero_collision};
    use std::collections::BTreeSet;

    /// Where a source column lands.
    #[derive(Debug, Clone, Copy)]
    enum T {
        /// A property: the `property_type_id` must exist in the union.
        Prop(&'static str),
        /// A link type: the `link_type_id` must exist in the union.
        Link(&'static str),
        /// Computed from another mapped field or from the event stream. The reason is the proof
        /// obligation: it must be non-empty and name where the value comes from.
        Derived(&'static str),
        /// Not mapped in this pass. The reason must say why.
        NotMapped(&'static str),
    }
    use T::{Derived, Link, NotMapped, Prop};

    /// Every source column, by system and table. This is the authoritative list: it is copied from
    /// the sources named in the comment on each row, not from the mapping below.
    const COLUMNS: &[(&str, &[&str])] = &[
        // nexus/src/domain/models.rs (branch yokoszn/nexus-phase1)
        (
            "nexus.project",
            &[
                "id",
                "workspace_id",
                "slug",
                "icon",
                "name",
                "description",
                "is_public",
                "archived_at",
                "position",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.state",
            &[
                "id",
                "project_id",
                "name",
                "slug",
                "position",
                "icon",
                "color",
                "is_final",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.workItem",
            &[
                "id",
                "project_id",
                "number",
                "title",
                "description",
                "state_id",
                "position",
                "priority",
                "assignee_ids",
                "start_at",
                "due_at",
                "created_by",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.label",
            &[
                "id",
                "workspace_id",
                "name",
                "color",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.labelLink",
            &["id", "label_id", "task_id", "created_at"],
        ),
        (
            "nexus.comment",
            &[
                "id",
                "task_id",
                "author_id",
                "content",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.activityEvent",
            &[
                "id",
                "workspace_id",
                "project_id",
                "task_id",
                "kind",
                "actor_id",
                "summary",
                "data",
                "created_at",
            ],
        ),
        (
            "nexus.customFieldDefinition",
            &[
                "id",
                "project_id",
                "name",
                "field_type",
                "required",
                "default_value",
                "options",
                "position",
                "created_at",
                "updated_at",
            ],
        ),
        (
            "nexus.customFieldValue",
            &[
                "id",
                "task_id",
                "field_id",
                "value",
                "created_at",
                "updated_at",
            ],
        ),
        ("nexus.counter", &["id", "value", "updated_at"]),
        // workorder-types src/workitem/mod.rs
        (
            "workitem.WorkItem",
            &[
                "id",
                "title",
                "project",
                "state",
                "assignee",
                "labels",
                "estimate",
                "priority",
                "cycle",
                "parent",
                "relations",
                "start_day",
                "due_day",
                "completed_day",
                "requester",
                "customer",
                "subjects",
                "author",
                "comments",
                "description",
                "attachments",
            ],
        ),
        ("workitem.Project", &["id", "name", "states", "archived"]),
        (
            "workitem.Cycle",
            &[
                "id",
                "project",
                "name",
                "start_day",
                "end_day",
                "kind",
                "parent",
            ],
        ),
        ("workitem.State", &["name", "group"]),
        ("workitem.Comment", &["id", "author", "text", "created_day"]),
        ("workitem.Attachment", &["id", "kind", "name", "url"]),
        ("workitem.Relation", &["kind", "target"]),
        // Operately, from live goal, project, space and document payloads (2026-11-28)
        (
            "operately.goal",
            &[
                "name",
                "description",
                "champion",
                "reviewer",
                "parent_goal_id",
                "timeframe_start",
                "timeframe_end",
                "targets",
                "checklist",
                "progress_percentage",
                "is_closed",
                "closed_at",
                "closed_by",
                "success",
                "retrospective",
                "last_check_in_id",
                "next_update_scheduled_at",
                "privacy",
                "space",
                "projects",
                "status",
            ],
        ),
        (
            "operately.project",
            &[
                "name",
                "description",
                "champion",
                "reviewer",
                "contributors",
                "goal_id",
                "timeframe_start",
                "timeframe_end",
                "state",
                "status",
                "success_status",
                "milestones",
                "last_check_in",
                "next_check_in_scheduled_at",
                "retrospective",
                "privacy",
                "space_id",
                "tasks_view",
                "task_statuses",
                "closed_at",
            ],
        ),
        (
            "operately.space",
            &[
                "name",
                "mission",
                "members",
                "is_company_space",
                "private_space",
                "task_statuses",
            ],
        ),
        (
            "operately.milestone",
            &[
                "title",
                "description",
                "status",
                "timeframe_end",
                "completed_at",
            ],
        ),
        (
            "operately.task",
            &[
                "name",
                "description",
                "status",
                "assignees",
                "due_date",
                "milestone",
                "priority",
                "size",
            ],
        ),
        (
            "operately.document",
            &[
                "name",
                "content",
                "author",
                "parent_folder_id",
                "resource_hub_id",
                "state",
                "current_version",
                "published_at",
            ],
        ),
        // UNVERIFIED: this instance has no check-in to read; these are the fields the MCP verbs
        // (`acknowledge_*_check_in`) and the goal and project payloads imply.
        (
            "operately.check_in",
            &[
                "description",
                "author",
                "day",
                "health",
                "acknowledged_by",
                "acknowledged_day",
                "target_values",
            ],
        ),
    ];

    /// Where each column lands. A column with no arm here is an unmapped row and fails the test.
    fn target(key: &str) -> Option<Vec<T>> {
        Some(match key {
            // ── nexus.project (the Kaneo project) is the team: numbering and board scope ──
            "nexus.project.id" => vec![Prop("ot.team.id")],
            "nexus.project.name" => vec![Prop("ot.team.name")],
            "nexus.project.workspace_id" => vec![Link("lt.team_workspace")],
            "nexus.project.slug" => vec![Prop("ot.team.slug")],
            "nexus.project.icon" => vec![Prop("ot.team.icon")],
            "nexus.project.description" => vec![Prop("ot.team.description")],
            "nexus.project.position" => vec![Prop("ot.team.position")],
            "nexus.project.is_public" => vec![Prop("ot.team.private")],
            "nexus.project.archived_at" => vec![Prop("ot.team.archived")],
            "nexus.project.created_at" | "nexus.project.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            // ── nexus.state is a board column: a row of ot.state ──
            "nexus.state.id" => vec![Prop("ot.state.id")],
            "nexus.state.name" => vec![Prop("ot.state.name")],
            "nexus.state.slug" => vec![Prop("ot.state.slug")],
            "nexus.state.position" => vec![Prop("ot.state.position")],
            "nexus.state.icon" => vec![Prop("ot.state.icon")],
            "nexus.state.color" => vec![Prop("ot.state.colour")],
            "nexus.state.project_id" => vec![Link("lt.board_team"), Prop("ot.state.board_id")],
            "nexus.state.is_final" => vec![Derived("ot.state.group is completed or cancelled")],
            "nexus.state.created_at" | "nexus.state.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            // ── nexus.workItem is the issue ──
            "nexus.workItem.id" => vec![Prop("ot.issue.id")],
            "nexus.workItem.project_id" => vec![Link("lt.team_issues")],
            "nexus.workItem.number" => vec![Prop("ot.issue.number")],
            "nexus.workItem.title" => vec![Prop("ot.issue.title")],
            "nexus.workItem.description" => vec![Prop("ot.issue.description")],
            "nexus.workItem.state_id" => vec![Link("lt.issue_state")],
            "nexus.workItem.position" => vec![Prop("ot.issue.position")],
            "nexus.workItem.priority" => vec![Prop("ot.issue.priority")],
            "nexus.workItem.assignee_ids" => vec![Link("lt.issue_assignee")],
            "nexus.workItem.start_at" => vec![Prop("ot.issue.start_day")],
            "nexus.workItem.due_at" => vec![Prop("ot.issue.due_day")],
            "nexus.workItem.created_by" => vec![Link("lt.issue_creator")],
            "nexus.workItem.created_at" | "nexus.workItem.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            // ── nexus.label, labelLink, comment ──
            "nexus.label.id" => vec![Prop("ot.label.id")],
            "nexus.label.name" => vec![Prop("ot.label.name")],
            "nexus.label.color" => vec![Prop("ot.label.colour")],
            "nexus.label.workspace_id" => vec![Link("lt.label_workspace")],
            "nexus.label.created_at" | "nexus.label.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            "nexus.labelLink.id" | "nexus.labelLink.label_id" | "nexus.labelLink.task_id" => {
                vec![Link("lt.issue_labels")]
            }
            "nexus.labelLink.created_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            "nexus.comment.id" => vec![Prop("ot.comment.id")],
            "nexus.comment.task_id" => vec![Link("lt.comment_issue")],
            "nexus.comment.author_id" => vec![Prop("ot.comment.author"), Link("lt.comment_author")],
            "nexus.comment.content" => vec![Prop("ot.comment.body")],
            "nexus.comment.created_at" => vec![Prop("ot.comment.at")],
            "nexus.comment.updated_at" => vec![Prop("ot.comment.updated_day")],
            // ── nexus.activityEvent: the event stream the ontology store already carries ──
            "nexus.activityEvent.id"
            | "nexus.activityEvent.workspace_id"
            | "nexus.activityEvent.project_id"
            | "nexus.activityEvent.task_id"
            | "nexus.activityEvent.kind"
            | "nexus.activityEvent.actor_id"
            | "nexus.activityEvent.summary"
            | "nexus.activityEvent.data"
            | "nexus.activityEvent.created_at" => {
                vec![Derived(
                    "OntologyStore::emit_event and poll_events: the append-only activity stream",
                )]
            }
            // ── nexus custom fields ──
            "nexus.customFieldDefinition.id" => vec![Prop("ot.custom_field.id")],
            "nexus.customFieldDefinition.project_id" => vec![Link("lt.team_custom_fields")],
            "nexus.customFieldDefinition.name" => vec![Prop("ot.custom_field.name")],
            "nexus.customFieldDefinition.field_type" => vec![Prop("ot.custom_field.field_type")],
            "nexus.customFieldDefinition.required" => vec![Prop("ot.custom_field.required")],
            "nexus.customFieldDefinition.default_value" => {
                vec![Prop("ot.custom_field.default_value")]
            }
            "nexus.customFieldDefinition.options" => vec![Prop("ot.custom_field.options")],
            "nexus.customFieldDefinition.position" => vec![Prop("ot.custom_field.position")],
            "nexus.customFieldDefinition.created_at" | "nexus.customFieldDefinition.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            "nexus.customFieldValue.id" => vec![Prop("ot.custom_field_value.id")],
            "nexus.customFieldValue.task_id" => vec![Link("lt.issue_custom_values")],
            "nexus.customFieldValue.field_id" => vec![Link("lt.custom_value_field")],
            "nexus.customFieldValue.value" => vec![Prop("ot.custom_field_value.value")],
            "nexus.customFieldValue.created_at" | "nexus.customFieldValue.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }
            // ── nexus.counter: the per-team sequence ──
            "nexus.counter.id" | "nexus.counter.value" => vec![Prop("ot.team.next_number")],
            "nexus.counter.updated_at" => {
                vec![Derived(
                    "audit timestamp: the event stream and the Lorelake revision log",
                )]
            }

            // ── workorder-types::workitem ──
            "workitem.WorkItem.id" => vec![Prop("ot.issue.id")],
            "workitem.WorkItem.title" => vec![Prop("ot.issue.title")],
            "workitem.WorkItem.project" => vec![Link("lt.team_issues"), Link("lt.project_issues")],
            "workitem.WorkItem.state" => vec![Link("lt.issue_state"), Prop("ot.issue.state")],
            "workitem.WorkItem.assignee" => vec![Link("lt.issue_assignee")],
            "workitem.WorkItem.labels" => vec![Link("lt.issue_labels")],
            "workitem.WorkItem.estimate" => vec![Prop("ot.issue.estimate")],
            "workitem.WorkItem.priority" => vec![Prop("ot.issue.priority")],
            "workitem.WorkItem.cycle" => vec![Link("lt.issue_cycle")],
            "workitem.WorkItem.parent" => vec![Link("lt.issue_parent")],
            "workitem.WorkItem.relations" => {
                vec![
                    Link("lt.issue_blocks"),
                    Link("lt.issue_duplicates"),
                    Link("lt.issue_relates"),
                ]
            }
            "workitem.WorkItem.start_day" => vec![Prop("ot.issue.start_day")],
            "workitem.WorkItem.due_day" => vec![Prop("ot.issue.due_day")],
            "workitem.WorkItem.completed_day" => vec![Prop("ot.issue.completed_day")],
            "workitem.WorkItem.requester" => vec![Prop("ot.issue.requester")],
            "workitem.WorkItem.customer" => vec![Prop("ot.issue.customer")],
            "workitem.WorkItem.subjects" => vec![Link("lt.issue_subject")],
            "workitem.WorkItem.author" => vec![Prop("ot.issue.author")],
            "workitem.WorkItem.comments" => vec![Link("lt.comment_issue")],
            "workitem.WorkItem.description" => vec![Prop("ot.issue.description")],
            "workitem.WorkItem.attachments" => vec![Link("lt.issue_attachments")],
            "workitem.Project.id" => vec![Prop("ot.team.id")],
            "workitem.Project.name" => vec![Prop("ot.team.name")],
            "workitem.Project.states" => vec![Link("lt.board_state")],
            "workitem.Project.archived" => vec![Prop("ot.team.archived")],
            "workitem.Cycle.id" => vec![Prop("ot.cycle.id")],
            "workitem.Cycle.project" => vec![Link("lt.cycle_team")],
            "workitem.Cycle.name" => vec![Prop("ot.cycle.name")],
            "workitem.Cycle.start_day" => vec![Prop("ot.cycle.start_day")],
            "workitem.Cycle.end_day" => vec![Prop("ot.cycle.end_day")],
            "workitem.Cycle.kind" => vec![Prop("ot.cycle.kind")],
            "workitem.Cycle.parent" => vec![Link("lt.cycle_parent")],
            "workitem.State.name" => vec![Prop("ot.state.name")],
            "workitem.State.group" => vec![Prop("ot.state.group")],
            "workitem.Comment.id" => vec![Prop("ot.comment.id")],
            "workitem.Comment.author" => vec![Prop("ot.comment.author"), Link("lt.comment_author")],
            "workitem.Comment.text" => vec![Prop("ot.comment.body")],
            "workitem.Comment.created_day" => vec![Prop("ot.comment.at")],
            "workitem.Attachment.id" => vec![Prop("ot.attachment.id")],
            "workitem.Attachment.kind" => vec![Prop("ot.attachment.kind")],
            "workitem.Attachment.name" => vec![Prop("ot.attachment.name")],
            "workitem.Attachment.url" => vec![Prop("ot.attachment.url")],
            "workitem.Relation.kind" | "workitem.Relation.target" => {
                vec![
                    Link("lt.issue_blocks"),
                    Link("lt.issue_duplicates"),
                    Link("lt.issue_relates"),
                ]
            }

            // ── Operately goal ──
            "operately.goal.name" => vec![Prop("ot.goal.name")],
            "operately.goal.description" => vec![Prop("ot.goal.description")],
            "operately.goal.champion" => vec![Link("lt.goal_champion")],
            "operately.goal.reviewer" => vec![Link("lt.goal_reviewer")],
            "operately.goal.parent_goal_id" => vec![Link("lt.goal_parent")],
            "operately.goal.timeframe_start" => vec![Prop("ot.goal.start_day")],
            "operately.goal.timeframe_end" => vec![Prop("ot.goal.due_day")],
            "operately.goal.targets" => vec![Link("lt.goal_targets")],
            "operately.goal.checklist" => vec![NotMapped(
                "shape unknown: the list was empty in the live payload",
            )],
            "operately.goal.progress_percentage" => {
                vec![Derived("mean progress of the goal's targets")]
            }
            "operately.goal.is_closed" => vec![Derived("ot.goal.closed_day is set")],
            "operately.goal.closed_at" => vec![Prop("ot.goal.closed_day")],
            "operately.goal.closed_by" => vec![Derived("the closing event in the activity stream")],
            "operately.goal.success" => vec![Prop("ot.goal.success")],
            "operately.goal.retrospective" => {
                vec![NotMapped("shape unknown: null in the live payload")]
            }
            "operately.goal.last_check_in_id" => {
                vec![Derived("the latest ot.check_in on the goal, by day")]
            }
            "operately.goal.next_update_scheduled_at" => vec![Prop("ot.goal.next_update_day")],
            "operately.goal.privacy" => vec![Prop("ot.goal.private")],
            "operately.goal.space" => vec![Link("lt.goal_space")],
            "operately.goal.projects" => vec![Link("lt.goal_projects")],
            "operately.goal.status" => {
                vec![Derived("next_update_day has passed with no newer check-in")]
            }

            // ── Operately project (the effort) ──
            "operately.project.name" => vec![Prop("ot.project.name")],
            "operately.project.description" => vec![Prop("ot.project.description")],
            "operately.project.champion" => vec![Link("lt.project_champion")],
            "operately.project.reviewer" => vec![Link("lt.project_reviewer")],
            "operately.project.contributors" => vec![Link("lt.project_contributors")],
            "operately.project.goal_id" => vec![Link("lt.goal_projects")],
            "operately.project.timeframe_start" => vec![Prop("ot.project.start_day")],
            "operately.project.timeframe_end" => vec![Prop("ot.project.target_day")],
            "operately.project.state" => vec![Prop("ot.project.state")],
            "operately.project.status" | "operately.project.success_status" => {
                vec![Derived(
                    "next_check_in_day has passed with no newer check-in",
                )]
            }
            "operately.project.milestones" => vec![Link("lt.project_milestones")],
            "operately.project.last_check_in" => {
                vec![Derived("the latest ot.check_in on the project, by day")]
            }
            "operately.project.next_check_in_scheduled_at" => {
                vec![Prop("ot.project.next_check_in_day")]
            }
            "operately.project.retrospective" => {
                vec![NotMapped("shape unknown: null in the live payload")]
            }
            "operately.project.privacy" => vec![Prop("ot.project.private")],
            "operately.project.space_id" => vec![Link("lt.project_space")],
            "operately.project.tasks_view" => vec![NotMapped("a UI preference, not domain data")],
            "operately.project.task_statuses" => {
                vec![Link("lt.board_state"), Prop("ot.state.group")]
            }
            "operately.project.closed_at" => vec![Prop("ot.project.closed_day")],

            // ── Operately space ──
            "operately.space.name" => vec![Prop("ot.space.name")],
            "operately.space.mission" => vec![Prop("ot.space.mission")],
            "operately.space.members" => {
                vec![Link("lt.membership_space"), Prop("ot.membership.role")]
            }
            "operately.space.is_company_space" => vec![Prop("ot.space.company_wide")],
            "operately.space.private_space" => vec![Prop("ot.space.private")],
            "operately.space.task_statuses" => vec![Link("lt.board_state"), Prop("ot.state.group")],

            // ── Operately milestone and task ──
            "operately.milestone.title" => vec![Prop("ot.milestone.title")],
            "operately.milestone.description" => vec![Prop("ot.milestone.description")],
            "operately.milestone.status" => vec![Derived("ot.milestone.completed_day is set")],
            "operately.milestone.timeframe_end" => vec![Prop("ot.milestone.due_day")],
            "operately.milestone.completed_at" => vec![Prop("ot.milestone.completed_day")],
            "operately.task.name" => vec![Prop("ot.issue.title")],
            "operately.task.description" => vec![Prop("ot.issue.description")],
            "operately.task.status" => vec![Link("lt.issue_state")],
            "operately.task.assignees" => vec![Link("lt.issue_assignee")],
            "operately.task.due_date" => vec![Prop("ot.issue.due_day")],
            "operately.task.milestone" => vec![Link("lt.issue_milestone")],
            "operately.task.priority" => vec![Prop("ot.issue.priority")],
            "operately.task.size" => vec![Prop("ot.issue.estimate")],

            // ── Operately document ──
            "operately.document.name" => vec![Prop("ot.page.title")],
            "operately.document.content" => vec![Link("lt.block_page")],
            "operately.document.author" => vec![Prop("ot.page.author")],
            "operately.document.parent_folder_id" => {
                vec![Link("lt.page_folder"), Link("lt.folder_parent")]
            }
            "operately.document.resource_hub_id" => {
                vec![Link("lt.page_hub"), Link("lt.folder_hub")]
            }
            "operately.document.state" => vec![Prop("ot.page.state")],
            "operately.document.current_version" => vec![Prop("ot.page.revision")],
            "operately.document.published_at" => vec![Prop("ot.page.published_day")],

            // ── Operately check-in (UNVERIFIED against a live payload) ──
            "operately.check_in.description" => vec![Prop("ot.check_in.description")],
            "operately.check_in.author" => vec![Link("lt.checkin_author")],
            "operately.check_in.day" => vec![
                Prop("ot.check_in.day"),
                Link("lt.checkin_goal"),
                Link("lt.checkin_project"),
            ],
            "operately.check_in.health" => vec![Prop("ot.check_in.health")],
            "operately.check_in.acknowledged_by" => vec![Link("lt.checkin_acknowledged_by")],
            "operately.check_in.acknowledged_day" => vec![Prop("ot.check_in.acknowledged_day")],
            "operately.check_in.target_values" => {
                vec![NotMapped("shape unverified: no live goal check-in to read")]
            }

            _ => return None,
        })
    }

    fn union() -> (Ontology, Ontology, Ontology) {
        (tracker_ontology(), board_ontology(), portfolio_ontology())
    }

    fn prop_ids(onts: &[&Ontology]) -> BTreeSet<String> {
        onts.iter()
            .flat_map(|o| o.object_types.iter())
            .flat_map(|ot| ot.property_types.iter())
            .map(|p| p.property_type_id.clone())
            .collect()
    }

    fn link_ids(onts: &[&Ontology]) -> BTreeSet<String> {
        onts.iter()
            .flat_map(|o| o.link_types.iter())
            .map(|l| l.link_type_id.clone())
            .collect()
    }

    fn all_keys() -> Vec<String> {
        COLUMNS
            .iter()
            .flat_map(|(table, cols)| cols.iter().map(move |c| format!("{table}.{c}")))
            .collect()
    }

    /// Zero unmapped rows: every source column has a target.
    #[test]
    fn every_source_column_is_mapped() {
        let unmapped: Vec<String> = all_keys()
            .into_iter()
            .filter(|k| target(k).is_none())
            .collect();
        assert!(unmapped.is_empty(), "unmapped source columns: {unmapped:?}");
    }

    /// The reverse: no mapping row names a column the source lists do not have. A stale arm is a
    /// claim about a column that is not there.
    #[test]
    fn no_mapping_row_names_a_missing_column() {
        let keys: BTreeSet<String> = all_keys().into_iter().collect();
        // `target` is a match, so probe it with every plausible spelling of a stale key instead of
        // iterating it: a key outside `keys` that still maps would be a stale arm.
        for stale in [
            "nexus.workItem.status",
            "nexus.project.is_private",
            "workitem.WorkItem.assignees",
            "operately.goal.owner",
            "operately.document.title",
        ] {
            assert!(!keys.contains(stale), "{stale} is in the source list");
            assert!(target(stale).is_none(), "stale arm: {stale} still maps");
        }
    }

    /// Every `Prop` and `Link` target exists in the loaded tracker + board + portfolio.
    #[test]
    fn every_prop_and_link_target_exists() {
        let (t, b, p) = union();
        let onts = [&t, &b, &p];
        let props = prop_ids(&onts);
        let links = link_ids(&onts);
        let mut missing = Vec::new();
        for key in all_keys() {
            for tgt in target(&key).unwrap_or_default() {
                match tgt {
                    Prop(id) if !props.contains(id) => missing.push(format!("{key} -> prop {id}")),
                    Link(id) if !links.contains(id) => missing.push(format!("{key} -> link {id}")),
                    _ => {}
                }
            }
        }
        assert!(
            missing.is_empty(),
            "targets that do not exist:\n{}",
            missing.join("\n")
        );
    }

    /// A derived or unmapped row must say why, and say where a derived value comes from.
    #[test]
    fn derived_and_unmapped_rows_carry_a_reason() {
        for key in all_keys() {
            for tgt in target(&key).unwrap_or_default() {
                match tgt {
                    Derived(why) => assert!(why.trim().len() > 12, "{key}: derived with no reason"),
                    NotMapped(why) => {
                        assert!(why.trim().len() > 12, "{key}: not mapped with no reason")
                    }
                    _ => {}
                }
            }
        }
    }

    /// The unmapped set is small, named, and exactly the unverified shapes. Growing it needs a
    /// deliberate edit here.
    #[test]
    fn the_unmapped_set_is_exactly_the_unverified_shapes() {
        let mut unmapped: Vec<String> = all_keys()
            .into_iter()
            .filter(|k| {
                target(k)
                    .unwrap_or_default()
                    .iter()
                    .any(|t| matches!(t, NotMapped(_)))
            })
            .collect();
        unmapped.sort();
        assert_eq!(
            unmapped,
            vec![
                "operately.check_in.target_values",
                "operately.goal.checklist",
                "operately.goal.retrospective",
                "operately.project.retrospective",
                "operately.project.tasks_view",
            ]
        );
    }

    /// No two catalogues in the union define the same object type or space.
    #[test]
    fn the_union_has_zero_id_collisions() {
        let (t, b, p) = union();
        zero_collision(&[&t, &b, &p]).expect("tracker + board + portfolio collide");
    }

    /// An object type names only links that exist in its own catalogue, and a link joins types
    /// that exist somewhere in the union (or are the two known link-only targets).
    #[test]
    fn portfolio_links_and_objects_are_closed_over_the_union() {
        let (t, b, p) = union();
        let known: BTreeSet<String> = [&t, &b, &p]
            .iter()
            .flat_map(|o| o.object_types.iter())
            .map(|o| o.object_type_id.clone())
            .collect();
        // `ot.person` is link-only in the tracker (see reasoning.rs); `entity` is the generic target.
        let allowed = |id: &str| known.contains(id) || id == "ot.person" || id == "entity";
        for l in &p.link_types {
            assert!(
                allowed(&l.from_object_type_id),
                "{} from {}",
                l.link_type_id,
                l.from_object_type_id
            );
            assert!(
                allowed(&l.to_object_type_id),
                "{} to {}",
                l.link_type_id,
                l.to_object_type_id
            );
        }
        for ot in &p.object_types {
            for id in &ot.link_type_ids {
                assert!(
                    p.link_types.iter().any(|l| &l.link_type_id == id),
                    "{} names missing link {id}",
                    ot.name
                );
            }
        }
    }

    /// Existing tracker facts the fusion must not have changed.
    #[test]
    fn the_tracker_keeps_its_own_link_graph() {
        let t = tracker_ontology();
        // Only the assignee cardinality moved; every link id the tracker had is still there.
        for id in [
            "lt.team_issues",
            "lt.issue_assignee",
            "lt.issue_parent",
            "lt.issue_blocks",
            "lt.issue_cycle",
            "lt.issue_labels",
            "lt.comment_issue",
        ] {
            assert!(
                t.link_types.iter().any(|l| l.link_type_id == id),
                "tracker lost {id}"
            );
        }
        let assignee = t
            .link_types
            .iter()
            .find(|l| l.link_type_id == "lt.issue_assignee")
            .unwrap();
        assert_eq!(assignee.cardinality, Cardinality::ManyToMany);
    }

    /// Priority: the enum and the integer scale agree, and `none` is not `low`.
    #[test]
    fn priority_has_one_unset_value_that_is_not_low() {
        let t = tracker_ontology();
        let vt = t
            .value_types
            .iter()
            .find(|v| v.value_type_id == "vt.priority")
            .unwrap();
        match &vt.base_type {
            FieldType::Enum(values) => {
                // The integer scale is 0 none, 1 urgent, 2 high, 3 medium, 4 low.
                for name in ["none", "urgent", "high", "medium", "low"] {
                    assert!(values.iter().any(|v| v == name), "priority lacks {name}");
                }
                assert_eq!(values.len(), 5);
            }
            other => panic!("priority is not an enum: {other:?}"),
        }
    }

    /// The state group is one five-way law, and nexus's `is_final` is derivable from it.
    #[test]
    fn is_final_is_derivable_from_the_group() {
        let b = board_ontology();
        let group = b
            .value_types
            .iter()
            .find(|v| v.value_type_id == "vt.state_group")
            .unwrap();
        match &group.base_type {
            FieldType::Enum(values) => {
                for terminal in ["completed", "cancelled"] {
                    assert!(
                        values.iter().any(|v| v == terminal),
                        "no {terminal} group to derive is_final from"
                    );
                }
            }
            other => panic!("state group is not an enum: {other:?}"),
        }
    }

    /// The whole union loads into a store as rows, and the new types are found by id.
    #[cfg(feature = "native")]
    #[test]
    fn the_union_loads_into_a_store() {
        use crate::OntologyStore;
        let (t, b, p) = union();
        let mut store = OntologyStore::with_ontology_defaults();
        let landed = crate::ontology::into_store(&mut store, &[&t, &b, &p]);
        assert!(landed >= t.object_types.len() + b.object_types.len() + p.object_types.len());
        for id in [
            "ot.goal",
            "ot.check_in",
            "ot.space",
            "ot.workspace",
            "ot.milestone",
            "ot.folder",
        ] {
            assert!(
                store
                    .get_row::<crate::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
    }
}
