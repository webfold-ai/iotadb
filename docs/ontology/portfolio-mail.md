# Portfolio ontology: mail types (Stalwart)

Written for the Stalwart worker (`build-stalwart`) so both sides agree on the type list. All types live in
`src/ontology/portfolio/fused.rs`, catalogue `portfolio`. Nothing here stores a secret value: the provider
holds a *reference* (`webhook_secret_ref`, a name resolved by the deployment's secret store), and a test
(`credential_properties_hold_references_not_values`) fails any property whose id contains secret, token,
password, credential or api_key unless it ends in `_ref` or `_hash`.

## Types

| type | purpose | key properties |
|---|---|---|
| `ot.mail_provider` | the Stalwart server a workspace talks to | `base_url`, `jmap_account`, `domain`, `webhook_secret_ref`, `enabled`, `last_checked_at` |
| `ot.mail_account` | a mailbox or inbound alias | `address`, `scope` (workspace / project / person), `display_name`, `jmap_id`, `enabled` |
| `ot.mail_message` | one message, inbound or outbound | `message_id`, `in_reply_to`, `references[]`, `direction` (inbound / outbound), `status` (received, queued, sent, delivered, bounced, failed, rejected), `subject`, `from_address`, `to_addresses[]`, `cc_addresses[]`, `jmap_id`, `body_ref`, `received_at`, `sent_at`, `delivered_at`, `bounce_reason` |
| `ot.mail_delivery_event` | one Stalwart webhook delivery report | `kind` (delivered, deferred, bounced, complaint), `at`, `detail` |
| `ot.email_template` | outbound template (see below) | `key`, `locale`, `subject`, `body_html`, `body_text`, `variables[]`, `state`, `version` |

`body_ref` is a JMAP blob id; the body is not copied into iotaDB.

## Links

- `lt.mail_provider_workspace`, `lt.mail_account_provider`, `lt.mail_account_workspace`
- `lt.mail_account_team` (an inbound alias per Kaneo project, `ot.team`), `lt.mail_account_person`
- `lt.mail_message_account`
- threading: `lt.mail_message_issue` (the task thread), `lt.mail_message_comment` (the comment an inbound reply
  became), `lt.mail_message_parent` (resolved `In-Reply-To`)
- `lt.mail_event_message`
- outbound provenance: `lt.mail_message_template` and `lt.mail_message_template_version` (the exact version sent)
- `lt.notification_mail`: the notification an email was sent for

## Contract notes for the worker

1. A message is deduplicated on `ot.mail_message.message_id`. The schema does not enforce uniqueness; the writer must.
2. Threading order: `In-Reply-To` / `References` -> `lt.mail_message_parent` -> inherit its `lt.mail_message_issue`;
   else match the recipient alias to `lt.mail_account_team` and open a new issue.
3. Status moves `queued -> sent -> delivered | bounced | failed` from `ot.mail_delivery_event` rows; the message keeps
   the last status and the events keep history.
4. Inbound mail has `direction = inbound`, `status = received`.

## Email templates

`ot.email_template` is keyed by `(key, locale)` and optionally scoped by `lt.email_template_workspace` (no link =
instance default). Lifecycle `draft -> published -> archived`; never deleted. Edit = write an `ot.template_version`
(`lt.email_template_versions`, chained by `lt.template_version_previous`) holding the full snapshot, then bump
`version`. Duplicate = copy plus `lt.email_template_source`. The same lifecycle and version chain are shared by
`ot.project_template` and `ot.curated_template`.

## Not covered

Attachments on mail, spam verdicts, DKIM/SPF state and mailbox quotas are not modelled: the worker spec did not
need them. Add them when it does.
