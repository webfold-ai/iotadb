//! The fused-schema additions: everything the fused nexus UI design (Kaneo basis + Operately
//! capabilities) and the Kaneo 2.50 / Operately deltas mark as a gap, plus templates and mail.
//!
//! Properties of types that live in other catalogues (`ot.team`, `ot.issue`, `ot.project`) were
//! added to those types in `foundry.rs`; properties of portfolio types were added in place in the
//! parent module. This file holds only the new types and links.
//!
//! Conventions:
//! - timestamps are `vt.timestamp` (RFC 3339 text); `vt.day` stays for calendar days.
//! - a property that names a credential holds a *reference* or a *hash*, never the value: its id
//!   must end in `_ref` or `_hash` (enforced by a test in the parent module).
//! - "owner is A XOR B" cannot be a schema constraint; each such type carries an `owner_kind`
//!   enum and one link per allowed owner, and the writer validates that exactly one is set.

use super::{lnk, obj, prop, vt};
use crate::ontology::{
    Cardinality::{self, ManyToMany, ManyToOne, OneToMany},
    FieldType, LinkType, ObjectType, PropertyType, ValueType,
};

fn text() -> ValueType {
    vt("vt.text", "Text", FieldType::String)
}
fn number() -> ValueType {
    vt("vt.number", "Number", FieldType::Number)
}
fn flag() -> ValueType {
    vt("vt.bool", "Boolean", FieldType::Boolean)
}
fn day() -> ValueType {
    vt("vt.day", "Day", FieldType::Date)
}
fn at() -> ValueType {
    vt("vt.timestamp", "Timestamp", FieldType::String)
}
fn list() -> ValueType {
    vt(
        "vt.text_list",
        "Text list",
        FieldType::Array(vec![FieldType::String]),
    )
}
fn en(id: &str, name: &str, values: &[&str]) -> ValueType {
    vt(
        id,
        name,
        FieldType::Enum(values.iter().map(|s| (*s).to_string()).collect()),
    )
}

/// `vt.health`: the same definition foundry registers (upsert by id).
pub(super) fn health() -> ValueType {
    en(
        "vt.health",
        "Health",
        &[
            "on_track",
            "caution",
            "off_track",
            "pending",
            "paused",
            "closed",
        ],
    )
}
/// The lifecycle every template kind shares: create = draft, publish, archive (never delete).
pub(super) fn template_state() -> ValueType {
    en(
        "vt.template_state",
        "Template state",
        &["draft", "published", "archived"],
    )
}

fn t(id: &str, name: &str, fields: &[(&str, ValueType, bool)]) -> ObjectType {
    let props: Vec<PropertyType> = fields
        .iter()
        .map(|(suffix, v, req)| prop(&format!("{id}.{suffix}"), suffix, v.clone(), *req))
        .collect();
    obj(id, name, props)
}

fn l(id: &str, name: &str, from: &str, to: &str, card: Cardinality) -> LinkType {
    lnk(id, name, from, to, card)
}

#[allow(clippy::too_many_lines)]
pub(super) fn object_types() -> Vec<ObjectType> {
    let id = || ("id", text(), true);
    vec![
        // ── S0: check-ins, schedule, targets, retrospective ─────────────────────────────────
        t(
            "ot.check_in_schedule",
            "Check-in schedule",
            &[
                id(),
                (
                    "cadence",
                    en(
                        "vt.cadence",
                        "Cadence",
                        &["weekly", "biweekly", "monthly", "quarterly"],
                    ),
                    true,
                ),
                ("weekday", number(), false),
                ("next_day", day(), false),
                ("paused", flag(), false),
            ],
        ),
        t(
            "ot.check_in_target_value",
            "Check-in target value",
            &[
                id(),
                ("value", number(), true),
                ("previous_value", number(), false),
            ],
        ),
        t(
            "ot.goal_check",
            "Goal check",
            &[
                id(),
                ("text", text(), true),
                ("done", flag(), false),
                ("done_day", day(), false),
                ("position", number(), false),
            ],
        ),
        t(
            "ot.retrospective",
            "Retrospective",
            &[
                id(),
                ("success", flag(), false),
                ("went_well", text(), false),
                ("could_be_better", text(), false),
                ("learned", text(), false),
                ("closed_day", day(), false),
                ("acknowledged_at", at(), false),
            ],
        ),
        // ── Kaneo 2.50 ──────────────────────────────────────────────────────────────────────
        t(
            "ot.time_entry",
            "Time entry",
            &[
                id(),
                ("started_at", at(), true),
                ("ended_at", at(), false),
                ("duration_seconds", number(), false),
                ("description", text(), false),
                ("running", flag(), false),
            ],
        ),
        t(
            "ot.person_profile",
            "Person profile",
            &[
                id(),
                ("locale", text(), false),
                ("notification_locale", text(), false),
                ("timezone", text(), false),
            ],
        ),
        t(
            "ot.notification",
            "Notification",
            &[
                id(),
                ("kind", text(), true),
                ("title", text(), false),
                ("body", text(), false),
                ("read", flag(), true),
                ("read_at", at(), false),
                ("created_at", at(), false),
            ],
        ),
        t(
            "ot.notification_rule",
            "Notification rule",
            &[
                id(),
                (
                    "channel",
                    en(
                        "vt.notify_channel",
                        "Notification channel",
                        &["inbox", "email", "chat", "webhook"],
                    ),
                    true,
                ),
                ("event_kind", text(), true),
                ("enabled", flag(), true),
            ],
        ),
        t(
            "ot.invitation",
            "Invitation",
            &[
                id(),
                ("email", text(), true),
                ("role", super::role(), true),
                (
                    "status",
                    en(
                        "vt.invitation_status",
                        "Invitation status",
                        &["pending", "accepted", "declined", "expired", "revoked"],
                    ),
                    true,
                ),
                ("project_access", access(), false),
                ("token_hash", text(), false),
                ("expires_at", at(), false),
            ],
        ),
        t(
            "ot.integration",
            "Integration",
            &[
                id(),
                ("provider", text(), true),
                (
                    "kind",
                    en(
                        "vt.integration_kind",
                        "Integration kind",
                        &["code_host", "chat", "webhook"],
                    ),
                    true,
                ),
                ("name", text(), false),
                ("enabled", flag(), false),
                ("config_ref", text(), false),
                ("secret_ref", text(), false),
            ],
        ),
        t(
            "ot.sync_rule",
            "Sync rule",
            &[
                id(),
                (
                    "direction",
                    en(
                        "vt.sync_direction",
                        "Sync direction",
                        &["inbound", "outbound", "both"],
                    ),
                    true,
                ),
                ("event_kind", text(), false),
                ("filter", text(), false),
                ("state_map", text(), false),
                ("enabled", flag(), false),
            ],
        ),
        t(
            "ot.webhook_delivery",
            "Webhook delivery",
            &[
                id(),
                ("event_kind", text(), true),
                ("status_code", number(), false),
                ("success", flag(), false),
                ("attempted_at", at(), false),
            ],
        ),
        t(
            "ot.import_run",
            "Import run",
            &[
                id(),
                ("source", text(), true),
                (
                    "status",
                    en(
                        "vt.run_status",
                        "Run status",
                        &["queued", "running", "succeeded", "failed", "cancelled"],
                    ),
                    true,
                ),
                ("created", number(), false),
                ("skipped", number(), false),
                ("failed", number(), false),
                ("error", text(), false),
                ("started_at", at(), false),
                ("finished_at", at(), false),
            ],
        ),
        t(
            "ot.audit_event",
            "Audit event",
            &[
                id(),
                ("action", text(), true),
                ("target_kind", text(), false),
                ("target_id", text(), false),
                ("data", text(), false),
                ("at", at(), true),
            ],
        ),
        t(
            "ot.saved_filter",
            "Saved filter",
            &[
                id(),
                ("name", text(), true),
                ("query", text(), true),
                ("shared", flag(), false),
            ],
        ),
        t(
            "ot.calendar_feed",
            "Calendar feed",
            &[
                id(),
                (
                    "scope",
                    en(
                        "vt.feed_scope",
                        "Feed scope",
                        &["user", "project", "workspace"],
                    ),
                    true,
                ),
                // the feed URL secret is shown once at creation; only its hash is stored
                ("token_hash", text(), true),
                ("created_at", at(), false),
                ("last_used_at", at(), false),
                ("revoked", flag(), false),
            ],
        ),
        // ── Instance scope (no workspace): see the module note in the parent ────────────────
        t(
            "ot.instance_role",
            "Instance role",
            &[id(), ("name", text(), true), ("permissions", list(), false)],
        ),
        t(
            "ot.instance_setting",
            "Instance setting",
            &[
                id(),
                ("key", text(), true),
                ("value", text(), false),
                ("secret_ref", text(), false),
            ],
        ),
        t(
            "ot.instance_webhook",
            "Instance webhook",
            &[
                id(),
                ("url", text(), true),
                ("events", list(), false),
                ("secret_ref", text(), false),
                ("enabled", flag(), false),
            ],
        ),
        // ── Operately gaps ──────────────────────────────────────────────────────────────────
        t(
            "ot.task_board",
            "Task board",
            &[
                id(),
                ("name", text(), true),
                ("statuses", list(), false),
                (
                    "view",
                    en("vt.board_view", "Board view", &["kanban", "list"]),
                    false,
                ),
                ("kanban_state", text(), false),
                (
                    "owner_kind",
                    en("vt.board_owner", "Board owner", &["space", "project"]),
                    true,
                ),
                ("default", flag(), false),
            ],
        ),
        t(
            "ot.kpi",
            "KPI",
            &[
                id(),
                ("name", text(), true),
                ("unit", text(), false),
                ("target", number(), false),
                (
                    "direction",
                    en("vt.kpi_direction", "KPI direction", &["up", "down"]),
                    false,
                ),
                ("archived", flag(), false),
            ],
        ),
        t(
            "ot.kpi_entry",
            "KPI entry",
            &[
                id(),
                ("day", day(), true),
                ("value", number(), true),
                ("note", text(), false),
            ],
        ),
        t(
            "ot.kpi_annotation",
            "KPI annotation",
            &[id(), ("day", day(), true), ("text", text(), true)],
        ),
        t(
            "ot.kpi_entry_edit",
            "KPI entry edit",
            &[
                id(),
                ("old_value", number(), false),
                ("new_value", number(), true),
                ("edited_at", at(), false),
                ("reason", text(), false),
            ],
        ),
        t(
            "ot.inline_thread",
            "Inline thread",
            &[
                id(),
                (
                    "status",
                    en("vt.thread_status", "Thread status", &["open", "resolved"]),
                    true,
                ),
                ("resolved_day", day(), false),
            ],
        ),
        t(
            "ot.thread_anchor",
            "Thread anchor",
            &[
                id(),
                ("block_id", text(), false),
                ("start", number(), false),
                ("end", number(), false),
                ("quote", text(), false),
                (
                    "state",
                    en("vt.anchor_state", "Anchor state", &["ok", "lost"]),
                    true,
                ),
            ],
        ),
        t(
            "ot.work_map_settings",
            "Work map settings",
            &[
                id(),
                (
                    "view",
                    en("vt.work_map_view", "Work map view", &["tree", "timeline"]),
                    false,
                ),
                ("group_by", text(), false),
                ("show_closed", flag(), false),
                ("collapsed", list(), false),
            ],
        ),
        t(
            "ot.resource_hub",
            "Resource hub",
            &[id(), ("name", text(), true), ("position", number(), false)],
        ),
        t(
            "ot.message_board",
            "Message board",
            &[
                id(),
                ("name", text(), false),
                ("owner_kind", owner_kind(), true),
            ],
        ),
        t(
            "ot.discussion",
            "Discussion",
            &[
                id(),
                ("title", text(), true),
                ("body", text(), false),
                (
                    "state",
                    en(
                        "vt.discussion_state",
                        "Discussion state",
                        &["draft", "published"],
                    ),
                    true,
                ),
                ("published_day", day(), false),
                ("pinned", flag(), false),
            ],
        ),
        // ── Templates ───────────────────────────────────────────────────────────────────────
        t(
            "ot.project_template",
            "Project template",
            &[
                id(),
                ("name", text(), true),
                ("description", text(), false),
                ("category", text(), false),
                ("state", template_state(), true),
                ("version", number(), true),
            ],
        ),
        t(
            "ot.template_task",
            "Template task",
            &[
                id(),
                ("title", text(), true),
                ("description", text(), false),
                ("priority", text(), false),
                ("offset_days", number(), false),
                ("position", number(), false),
            ],
        ),
        t(
            "ot.template_milestone",
            "Template milestone",
            &[
                id(),
                ("title", text(), true),
                ("description", text(), false),
                ("offset_days", number(), false),
                ("position", number(), false),
            ],
        ),
        t(
            "ot.template_person",
            "Template person slot",
            &[
                id(),
                (
                    "role",
                    en(
                        "vt.template_role",
                        "Template role",
                        &["champion", "reviewer", "contributor", "member"],
                    ),
                    true,
                ),
                ("label", text(), false),
            ],
        ),
        t(
            "ot.template_resource",
            "Template resource",
            &[
                id(),
                (
                    "kind",
                    en(
                        "vt.template_resource_kind",
                        "Template resource kind",
                        &["doc", "folder", "link"],
                    ),
                    true,
                ),
                ("name", text(), true),
                ("content", text(), false),
                ("url", text(), false),
                ("position", number(), false),
            ],
        ),
        t(
            "ot.template_discussion",
            "Template discussion",
            &[id(), ("title", text(), true), ("body", text(), false)],
        ),
        t(
            "ot.curated_template",
            "Curated template",
            &[
                id(),
                ("type", text(), true),
                ("state", template_state(), true),
                ("slug", text(), true),
                ("category", text(), false),
                ("title", text(), true),
                ("summary", text(), false),
                ("definition", text(), true),
                ("preview_data", text(), false),
                ("language", text(), false),
                ("version", number(), true),
            ],
        ),
        t(
            "ot.email_template",
            "Email template",
            &[
                id(),
                ("key", text(), true),
                ("locale", text(), true),
                ("subject", text(), true),
                ("body_html", text(), false),
                ("body_text", text(), false),
                ("variables", list(), false),
                ("state", template_state(), true),
                ("version", number(), true),
            ],
        ),
        t(
            "ot.template_version",
            "Template version",
            &[
                id(),
                ("version", number(), true),
                // the full definition as it was at this version, so an edit is auditable and
                // restorable without reading the event stream
                ("snapshot", text(), true),
                ("change_note", text(), false),
                ("at", at(), false),
            ],
        ),
        // ── Mail (Stalwart) ─────────────────────────────────────────────────────────────────
        t(
            "ot.mail_provider",
            "Mail provider",
            &[
                id(),
                ("name", text(), true),
                ("base_url", text(), true),
                ("jmap_account", text(), false),
                ("domain", text(), false),
                // a reference to where the secret lives, never the secret itself
                ("webhook_secret_ref", text(), false),
                ("enabled", flag(), false),
                ("last_checked_at", at(), false),
            ],
        ),
        t(
            "ot.mail_account",
            "Mail account",
            &[
                id(),
                ("address", text(), true),
                (
                    "scope",
                    en(
                        "vt.mail_scope",
                        "Mail scope",
                        &["workspace", "project", "person"],
                    ),
                    true,
                ),
                ("display_name", text(), false),
                ("jmap_id", text(), false),
                ("enabled", flag(), false),
            ],
        ),
        t(
            "ot.mail_message",
            "Mail message",
            &[
                id(),
                ("message_id", text(), true),
                ("in_reply_to", text(), false),
                ("references", list(), false),
                (
                    "direction",
                    en(
                        "vt.mail_direction",
                        "Mail direction",
                        &["inbound", "outbound"],
                    ),
                    true,
                ),
                (
                    "status",
                    en(
                        "vt.mail_status",
                        "Mail status",
                        &[
                            "received",
                            "queued",
                            "sent",
                            "delivered",
                            "bounced",
                            "failed",
                            "rejected",
                        ],
                    ),
                    true,
                ),
                ("subject", text(), false),
                ("from_address", text(), false),
                ("to_addresses", list(), false),
                ("cc_addresses", list(), false),
                ("jmap_id", text(), false),
                ("body_ref", text(), false),
                ("received_at", at(), false),
                ("sent_at", at(), false),
                ("delivered_at", at(), false),
                ("bounce_reason", text(), false),
            ],
        ),
        t(
            "ot.mail_delivery_event",
            "Mail delivery event",
            &[
                id(),
                (
                    "kind",
                    en(
                        "vt.mail_event",
                        "Mail event",
                        &["delivered", "deferred", "bounced", "complaint"],
                    ),
                    true,
                ),
                ("at", at(), true),
                ("detail", text(), false),
            ],
        ),
    ]
}

/// `all` vs `selected` project access for a member or an invitation.
pub(super) fn access() -> ValueType {
    en("vt.project_access", "Project access", &["all", "selected"])
}

fn owner_kind() -> ValueType {
    en("vt.owner_kind", "Owner kind", &["space", "project", "goal"])
}

#[allow(clippy::too_many_lines)]
pub(super) fn link_types() -> Vec<LinkType> {
    vec![
        // S0
        l(
            "lt.comment_check_in",
            "check-in",
            "ot.comment",
            "ot.check_in",
            ManyToOne,
        ),
        l(
            "lt.checkin_schedule_goal",
            "goal",
            "ot.check_in_schedule",
            "ot.goal",
            ManyToOne,
        ),
        l(
            "lt.checkin_schedule_project",
            "project",
            "ot.check_in_schedule",
            "ot.project",
            ManyToOne,
        ),
        l(
            "lt.checkin_target_values",
            "target values",
            "ot.check_in",
            "ot.check_in_target_value",
            OneToMany,
        ),
        l(
            "lt.target_value_target",
            "target",
            "ot.check_in_target_value",
            "ot.goal_target",
            ManyToOne,
        ),
        l(
            "lt.goal_checks",
            "checks",
            "ot.goal",
            "ot.goal_check",
            OneToMany,
        ),
        l(
            "lt.retrospective_project",
            "project",
            "ot.retrospective",
            "ot.project",
            ManyToOne,
        ),
        l(
            "lt.retrospective_goal",
            "goal",
            "ot.retrospective",
            "ot.goal",
            ManyToOne,
        ),
        l(
            "lt.retrospective_author",
            "author",
            "ot.retrospective",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.retrospective_acknowledged_by",
            "acknowledged by",
            "ot.retrospective",
            "ot.person",
            ManyToOne,
        ),
        // Kaneo 2.50
        l(
            "lt.time_entry_issue",
            "issue",
            "ot.time_entry",
            "ot.issue",
            ManyToOne,
        ),
        l(
            "lt.time_entry_person",
            "person",
            "ot.time_entry",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.profile_person",
            "person",
            "ot.person_profile",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.notification_person",
            "recipient",
            "ot.notification",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.notification_workspace",
            "workspace",
            "ot.notification",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.notification_subject",
            "subject",
            "ot.notification",
            "entity",
            ManyToOne,
        ),
        l(
            "lt.notification_mail",
            "mail",
            "ot.notification",
            "ot.mail_message",
            ManyToOne,
        ),
        l(
            "lt.notification_rule_person",
            "person",
            "ot.notification_rule",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.notification_rule_workspace",
            "workspace",
            "ot.notification_rule",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.invitation_workspace",
            "workspace",
            "ot.invitation",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.invitation_inviter",
            "inviter",
            "ot.invitation",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.invitation_projects",
            "projects",
            "ot.invitation",
            "ot.team",
            ManyToMany,
        ),
        l(
            "lt.membership_projects",
            "projects",
            "ot.membership",
            "ot.team",
            ManyToMany,
        ),
        l(
            "lt.integration_workspace",
            "workspace",
            "ot.integration",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.integration_team",
            "project",
            "ot.integration",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.sync_rule_integration",
            "integration",
            "ot.sync_rule",
            "ot.integration",
            ManyToOne,
        ),
        l(
            "lt.sync_rule_team",
            "project",
            "ot.sync_rule",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.delivery_integration",
            "integration",
            "ot.webhook_delivery",
            "ot.integration",
            ManyToOne,
        ),
        l(
            "lt.import_run_workspace",
            "workspace",
            "ot.import_run",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.import_run_team",
            "project",
            "ot.import_run",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.import_run_actor",
            "actor",
            "ot.import_run",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.audit_workspace",
            "workspace",
            "ot.audit_event",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.audit_actor",
            "actor",
            "ot.audit_event",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.saved_filter_person",
            "owner",
            "ot.saved_filter",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.saved_filter_team",
            "project",
            "ot.saved_filter",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.saved_filter_workspace",
            "workspace",
            "ot.saved_filter",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.feed_person",
            "person",
            "ot.calendar_feed",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.feed_team",
            "project",
            "ot.calendar_feed",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.feed_workspace",
            "workspace",
            "ot.calendar_feed",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.instance_role_people",
            "people",
            "ot.instance_role",
            "ot.person",
            ManyToMany,
        ),
        // Operately
        l(
            "lt.task_board_space",
            "space",
            "ot.task_board",
            "ot.space",
            ManyToOne,
        ),
        l(
            "lt.task_board_project",
            "project",
            "ot.task_board",
            "ot.project",
            ManyToOne,
        ),
        l(
            "lt.space_default_board",
            "default board",
            "ot.space",
            "ot.task_board",
            ManyToOne,
        ),
        l("lt.kpi_space", "space", "ot.kpi", "ot.space", ManyToOne),
        l("lt.kpi_owner", "owner", "ot.kpi", "ot.person", ManyToOne),
        l(
            "lt.kpi_entries",
            "entries",
            "ot.kpi",
            "ot.kpi_entry",
            OneToMany,
        ),
        l(
            "lt.kpi_annotations",
            "annotations",
            "ot.kpi",
            "ot.kpi_annotation",
            OneToMany,
        ),
        l(
            "lt.kpi_entry_edits",
            "edits",
            "ot.kpi_entry",
            "ot.kpi_entry_edit",
            OneToMany,
        ),
        l(
            "lt.kpi_entry_author",
            "author",
            "ot.kpi_entry",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.kpi_annotation_author",
            "author",
            "ot.kpi_annotation",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.kpi_edit_author",
            "author",
            "ot.kpi_entry_edit",
            "ot.person",
            ManyToOne,
        ),
        l("lt.kpi_goals", "goals", "ot.kpi", "ot.goal", ManyToMany),
        l(
            "lt.kpi_goal_targets",
            "targets",
            "ot.kpi",
            "ot.goal_target",
            ManyToMany,
        ),
        l("lt.kpi_issues", "issues", "ot.kpi", "ot.issue", ManyToMany),
        l(
            "lt.thread_page",
            "page",
            "ot.inline_thread",
            "ot.page",
            ManyToOne,
        ),
        l(
            "lt.thread_anchor",
            "anchor",
            "ot.inline_thread",
            "ot.thread_anchor",
            ManyToOne,
        ),
        l(
            "lt.thread_resolved_by",
            "resolved by",
            "ot.inline_thread",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.comment_thread",
            "thread",
            "ot.comment",
            "ot.inline_thread",
            ManyToOne,
        ),
        l(
            "lt.work_map_settings_person",
            "person",
            "ot.work_map_settings",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.work_map_settings_space",
            "space",
            "ot.work_map_settings",
            "ot.space",
            ManyToOne,
        ),
        l(
            "lt.resource_hub_space",
            "space",
            "ot.resource_hub",
            "ot.space",
            ManyToOne,
        ),
        l(
            "lt.resource_hub_project",
            "project",
            "ot.resource_hub",
            "ot.project",
            ManyToOne,
        ),
        l(
            "lt.page_resource_hub",
            "resource hub",
            "ot.page",
            "ot.resource_hub",
            ManyToOne,
        ),
        l(
            "lt.folder_resource_hub",
            "resource hub",
            "ot.folder",
            "ot.resource_hub",
            ManyToOne,
        ),
        l(
            "lt.message_board_space",
            "space",
            "ot.message_board",
            "ot.space",
            ManyToOne,
        ),
        l(
            "lt.message_board_project",
            "project",
            "ot.message_board",
            "ot.project",
            ManyToOne,
        ),
        l(
            "lt.message_board_goal",
            "goal",
            "ot.message_board",
            "ot.goal",
            ManyToOne,
        ),
        l(
            "lt.discussion_board",
            "board",
            "ot.discussion",
            "ot.message_board",
            ManyToOne,
        ),
        l(
            "lt.discussion_author",
            "author",
            "ot.discussion",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.discussion_subscribers",
            "subscribers",
            "ot.discussion",
            "ot.person",
            ManyToMany,
        ),
        l(
            "lt.comment_discussion",
            "discussion",
            "ot.comment",
            "ot.discussion",
            ManyToOne,
        ),
        // Templates
        l(
            "lt.project_template_workspace",
            "workspace",
            "ot.project_template",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.project_template_author",
            "author",
            "ot.project_template",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.project_template_source",
            "duplicated from",
            "ot.project_template",
            "ot.project_template",
            ManyToOne,
        ),
        l(
            "lt.project_template_tasks",
            "tasks",
            "ot.project_template",
            "ot.template_task",
            OneToMany,
        ),
        l(
            "lt.project_template_milestones",
            "milestones",
            "ot.project_template",
            "ot.template_milestone",
            OneToMany,
        ),
        l(
            "lt.project_template_people",
            "people",
            "ot.project_template",
            "ot.template_person",
            OneToMany,
        ),
        l(
            "lt.project_template_resources",
            "resources",
            "ot.project_template",
            "ot.template_resource",
            OneToMany,
        ),
        l(
            "lt.project_template_discussions",
            "discussions",
            "ot.project_template",
            "ot.template_discussion",
            OneToMany,
        ),
        l(
            "lt.template_task_milestone",
            "milestone",
            "ot.template_task",
            "ot.template_milestone",
            ManyToOne,
        ),
        l(
            "lt.template_task_assignees",
            "assignees",
            "ot.template_task",
            "ot.template_person",
            ManyToMany,
        ),
        l(
            "lt.template_task_parent",
            "parent",
            "ot.template_task",
            "ot.template_task",
            ManyToOne,
        ),
        l(
            "lt.template_resource_parent",
            "parent",
            "ot.template_resource",
            "ot.template_resource",
            ManyToOne,
        ),
        l(
            "lt.project_from_template",
            "template",
            "ot.project",
            "ot.project_template",
            ManyToOne,
        ),
        l(
            "lt.project_from_curated",
            "curated template",
            "ot.project",
            "ot.curated_template",
            ManyToOne,
        ),
        l(
            "lt.curated_template_source",
            "duplicated from",
            "ot.curated_template",
            "ot.curated_template",
            ManyToOne,
        ),
        l(
            "lt.curated_template_author",
            "author",
            "ot.curated_template",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.email_template_workspace",
            "workspace",
            "ot.email_template",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.email_template_source",
            "duplicated from",
            "ot.email_template",
            "ot.email_template",
            ManyToOne,
        ),
        l(
            "lt.email_template_author",
            "author",
            "ot.email_template",
            "ot.person",
            ManyToOne,
        ),
        // one version history, three template kinds
        l(
            "lt.project_template_versions",
            "versions",
            "ot.project_template",
            "ot.template_version",
            OneToMany,
        ),
        l(
            "lt.curated_template_versions",
            "versions",
            "ot.curated_template",
            "ot.template_version",
            OneToMany,
        ),
        l(
            "lt.email_template_versions",
            "versions",
            "ot.email_template",
            "ot.template_version",
            OneToMany,
        ),
        l(
            "lt.template_version_previous",
            "previous",
            "ot.template_version",
            "ot.template_version",
            ManyToOne,
        ),
        l(
            "lt.template_version_author",
            "author",
            "ot.template_version",
            "ot.person",
            ManyToOne,
        ),
        // Mail
        l(
            "lt.mail_provider_workspace",
            "workspace",
            "ot.mail_provider",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.mail_account_provider",
            "provider",
            "ot.mail_account",
            "ot.mail_provider",
            ManyToOne,
        ),
        l(
            "lt.mail_account_workspace",
            "workspace",
            "ot.mail_account",
            "ot.workspace",
            ManyToOne,
        ),
        l(
            "lt.mail_account_team",
            "project",
            "ot.mail_account",
            "ot.team",
            ManyToOne,
        ),
        l(
            "lt.mail_account_person",
            "person",
            "ot.mail_account",
            "ot.person",
            ManyToOne,
        ),
        l(
            "lt.mail_message_account",
            "account",
            "ot.mail_message",
            "ot.mail_account",
            ManyToOne,
        ),
        l(
            "lt.mail_message_issue",
            "issue",
            "ot.mail_message",
            "ot.issue",
            ManyToOne,
        ),
        l(
            "lt.mail_message_comment",
            "comment",
            "ot.mail_message",
            "ot.comment",
            ManyToOne,
        ),
        l(
            "lt.mail_message_parent",
            "in reply to",
            "ot.mail_message",
            "ot.mail_message",
            ManyToOne,
        ),
        l(
            "lt.mail_message_template",
            "template",
            "ot.mail_message",
            "ot.email_template",
            ManyToOne,
        ),
        l(
            "lt.mail_message_template_version",
            "template version",
            "ot.mail_message",
            "ot.template_version",
            ManyToOne,
        ),
        l(
            "lt.mail_event_message",
            "message",
            "ot.mail_delivery_event",
            "ot.mail_message",
            ManyToOne,
        ),
    ]
}
