//! The checked-in Grafana dashboard models are valid Grafana dashboard JSON.
//!
//! Each file in `dashboards/` is the **dashboard model** - the object Grafana takes under
//! `"dashboard"` at `POST /api/dashboards/db` - so the shape Grafana's import requires is
//! checked field by field here: a title and a unique uid, a schema version, at least one panel,
//! and every panel with a unique id, a type, a title, a position, and (except for text panels)
//! a datasource and a target that reads iotadb's HTTP surface. The hosts are variables, never
//! literals: a dashboard is portable between deployments.

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Every dashboard model checked in under `dashboards/`.
const DASHBOARDS: [&str; 2] = ["run-overview.json", "experiment-comparison.json"];

fn load(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dashboards")
        .join(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()))
}

#[test]
fn every_dashboard_has_the_fields_grafana_imports() {
    let mut uids = BTreeSet::new();
    for name in DASHBOARDS {
        let d = load(name);
        assert!(
            d.is_object(),
            "{name}: the import contract takes one dashboard object"
        );

        let title = d["title"].as_str().unwrap_or("");
        assert!(!title.is_empty(), "{name}: a dashboard has a title");

        let uid = d["uid"].as_str().unwrap_or("");
        assert!(
            !uid.is_empty()
                && uid
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{name}: a uid Grafana accepts (lowercase, digits, dashes): {uid:?}"
        );
        assert!(
            uids.insert(uid.to_string()),
            "{name}: uid {uid} is unique in the directory"
        );

        assert!(
            d["schemaVersion"].is_u64(),
            "{name}: a numeric schemaVersion"
        );

        let tags: Vec<&str> = d["tags"]
            .as_array()
            .expect("a tags array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(tags.contains(&"iotadb"), "{name}: tagged iotadb");

        assert!(
            d["time"]["from"].is_string() && d["time"]["to"].is_string(),
            "{name}: a default time range"
        );
    }
}

#[test]
fn every_panel_is_drawable_and_every_target_reads_iotadb() {
    for name in DASHBOARDS {
        let d = load(name);
        let panels = d["panels"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: a panels array"));
        assert!(!panels.is_empty(), "{name}: at least one panel");
        let mut ids = BTreeSet::new();
        for panel in panels {
            let id = panel["id"]
                .as_u64()
                .unwrap_or_else(|| panic!("{name}: every panel has a numeric id"));
            assert!(
                ids.insert(id),
                "{name}: panel id {id} is unique inside its dashboard"
            );

            let kind = panel["type"].as_str().unwrap_or("");
            assert!(!kind.is_empty(), "{name}: panel {id} has a type");
            assert!(
                !panel["title"].as_str().unwrap_or("").is_empty(),
                "{name}: panel {id} has a title"
            );
            for field in ["h", "w", "x", "y"] {
                assert!(
                    panel["gridPos"][field].is_u64(),
                    "{name}: panel {id} gridPos.{field}"
                );
            }

            if kind == "text" {
                // A text panel is the rendered chart: it embeds iotadb's own SVG by URL.
                let content = panel["options"]["content"].as_str().unwrap_or("");
                assert!(
                    content.contains("${iotadb_url}"),
                    "{name}: text panel {id} points at iotadb"
                );
                continue;
            }

            assert!(
                panel["datasource"].is_object() || panel["datasource"].is_string(),
                "{name}: panel {id} names a datasource"
            );
            let targets = panel["targets"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: panel {id} has targets"));
            assert!(
                !targets.is_empty(),
                "{name}: panel {id} has at least one target"
            );
            for target in targets {
                assert!(
                    target["refId"].is_string(),
                    "{name}: panel {id} target has a refId"
                );
                let url = target["url"].as_str().unwrap_or("");
                assert!(
                    url.starts_with("${iotadb_url}/"),
                    "{name}: panel {id} target reads iotadb through the URL variable: {url:?}"
                );
            }
        }
    }
}

#[test]
fn the_datasource_and_base_url_are_variables_not_hard_coded_hosts() {
    for name in DASHBOARDS {
        let d = load(name);
        let vars = d["templating"]["list"]
            .as_array()
            .unwrap_or_else(|| panic!("{name}: templating variables"));
        let names: Vec<&str> = vars.iter().filter_map(|v| v["name"].as_str()).collect();
        assert!(
            names.contains(&"datasource"),
            "{name}: the datasource is a variable"
        );
        assert!(
            names.contains(&"iotadb_url"),
            "{name}: the base URL is a variable"
        );

        let ds = vars.iter().find(|v| v["name"] == "datasource").unwrap();
        assert_eq!(
            ds["type"], "datasource",
            "{name}: the datasource variable is a datasource picker"
        );
        let url = vars.iter().find(|v| v["name"] == "iotadb_url").unwrap();
        assert_eq!(url["type"], "textbox", "{name}: the base URL is a textbox");
    }
}
