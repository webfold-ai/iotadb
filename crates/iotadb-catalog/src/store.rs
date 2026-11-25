//! The catalog's metadata, in iotadb's store — and readable through iotadb's SQL face.
//!
//! # Where the metadata lives
//!
//! A namespace and a table are **rows** in a [`Lorelake`]: the row id is the name (`warehouse`,
//! namespace, table), the row *body* is a chunk in the content-addressed chunk store, keyed by the
//! BLAKE3 hash of its serialized document. That is the same shape `rel_store` and the lake's
//! `Lorelake` already use for every other row — this is not a second store, and nothing here
//! re-implements one.
//!
//! A table's `metadata` field holds the **Iceberg metadata document itself** (the JSON that is
//! also the object at `metadata-location`). It is therefore content-addressed exactly where the
//! lake wants it: two commits that produce the same document are the same chunk, and the seal can
//! carry it to S3 as `chunks/<hash>` without this crate ever holding a second copy. What this
//! crate does **not** do is PUT that object — publication is the seal's and the S3 loop's job
//! (`iotadb::s3_loop`, driven by `seal_to_dir`'s manifest), and doing it here would give the lake
//! a fifth writer.
//!
//! # Durability
//!
//! Every mutation seals the store (`iotadb::seal_to_dir`) when a directory is configured, before
//! it returns. If the seal fails, the in-memory state is rolled back to what disk holds, so a
//! refused write is not visible — the same guarantee `DurableRel::relate` gives.
//!
//! **The cost, stated:** a write is a snapshot plus a seal, so it is O(store), not O(1). That is the
//! right trade for a catalog whose store is namespaces and tables — a few thousand rows, written by
//! hand — because "the write either happened durably or did not happen" is the property that
//! matters when the alternative is a table pointing at a metadata file that was never committed.
//! Bulk ingestion is not a catalog write; it is the lake's, and the lake has the append paths.
//!
//! # The mirror the psql face reads
//!
//! `iotadb-server`'s Postgres-wire port (`iotadb::resp::pg_serve`) serves `SELECT`s out of a
//! [`SharedSqlDb`] — a named registry of [`SqlTable`]s. The catalog keeps `catalog_namespaces`
//! and `catalog_tables` in that registry, rebuilt after every mutation, so the catalog's own
//! metadata is queryable with `psql` through the psql compatibility iotadb already ships. The
//! registry is a **mirror**, not the source of truth: lose it and the next mutation rebuilds it
//! from the store.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use iotadb::{Lorelake, SharedSqlDb, SqlTable, SqlValue};
use serde::{Deserialize, Serialize};

use crate::error::{CatalogError, CatalogResult};

/// Row kind for a warehouse (which storage profile it is bound to).
pub const KIND_WAREHOUSE: &str = "catalog:warehouse";
/// Row kind for a namespace.
pub const KIND_NAMESPACE: &str = "catalog:namespace";
/// Row kind for a table.
pub const KIND_TABLE: &str = "catalog:table";
/// Row kind for a vended storage credential.
pub const KIND_CREDENTIAL: &str = "catalog:credential";

/// The SQL table the namespace rows are mirrored into.
pub const SQL_NAMESPACES: &str = "catalog_namespaces";
/// The SQL table the table rows are mirrored into.
pub const SQL_TABLES: &str = "catalog_tables";

/// A warehouse: its prefix and the storage profile it writes through.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct WarehouseRow {
    /// The `{prefix}` segment this warehouse answers for.
    pub warehouse: String,
    /// The name of the storage profile in the catalog's configuration.
    pub storage_profile: String,
}

/// A namespace. `parts` is the one-or-more level identifier exactly as the wire spells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct NamespaceRow {
    pub warehouse: String,
    pub parts: Vec<String>,
    /// Properties as `key=value`, sorted — a `Vec` because the row type is a term, and a term's
    /// map is a list of pairs anyway.
    pub properties: Vec<String>,
    pub created_ms: i64,
}

impl NamespaceRow {
    /// The properties as a map.
    #[must_use]
    pub fn properties_map(&self) -> std::collections::HashMap<String, String> {
        self.properties
            .iter()
            .filter_map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect()
    }

    /// Replace the properties from a map, keeping the stored order canonical (sorted).
    pub fn set_properties(&mut self, map: &std::collections::HashMap<String, String>) {
        let mut pairs: Vec<String> = map.iter().map(|(k, v)| format!("{k}={v}")).collect();
        pairs.sort();
        self.properties = pairs;
    }

    /// The wire form of the namespace: parts joined by the unit separator (§ the encoding the
    /// REST path uses).
    #[must_use]
    pub fn wire(&self) -> String {
        self.parts.join("\u{1f}")
    }
}

/// A table: its identifier, where its current metadata document is, and that document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct TableRow {
    pub warehouse: String,
    pub namespace: Vec<String>,
    pub name: String,
    /// `<table location>/metadata/<version>-<uuid>.metadata.json` — the address the document is
    /// published at.
    pub metadata_location: String,
    /// The Iceberg metadata document, verbatim. This is the bytes at `metadata_location`.
    pub metadata: String,
    /// The metadata version, monotonically increasing per table.
    pub version: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

impl TableRow {
    /// The namespace as the wire spells it.
    #[must_use]
    pub fn namespace_wire(&self) -> String {
        self.namespace.join("\u{1f}")
    }
}

/// A vended storage credential: a capability the catalog issued and can check.
///
/// The secret is **not** here — only `sha256(secret)`. A reader of the store learns nothing it can
/// present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct CredentialRow {
    /// The capability id, which is also the `access-key-id` handed to the caller.
    pub id: String,
    /// `sha256(secret)`, hex.
    pub secret_sha256: String,
    /// The storage profile the credential was vended from.
    pub profile: String,
    /// The single location prefix the credential is good for.
    pub prefix: String,
    /// The table it was vended for (`warehouse/namespace/table`), for the audit trail.
    pub table: String,
    pub issued_ms: i64,
    pub expires_ms: i64,
}

fn namespace_key(warehouse: &str, parts: &[String]) -> String {
    format!("{warehouse}\u{1f}{}", parts.join("\u{1f}"))
}

fn table_key(warehouse: &str, namespace: &[String], name: &str) -> String {
    format!("{warehouse}\u{1f}{}\u{1f}{name}", namespace.join("\u{1f}"))
}

/// The catalog's metadata store.
#[derive(Clone)]
pub struct CatalogStore {
    lake: Arc<RwLock<Lorelake>>,
    sql: SharedSqlDb,
    dir: Option<PathBuf>,
}

impl std::fmt::Debug for CatalogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogStore")
            .field("durable", &self.dir.is_some())
            .finish_non_exhaustive()
    }
}

impl CatalogStore {
    /// A store with no disk behind it (tests, and an explicit RAM-only run).
    #[must_use]
    pub fn ephemeral() -> Self {
        Self {
            lake: Arc::new(RwLock::new(Lorelake::new(64, 256, 4096))),
            sql: iotadb::new_sql_db(),
            dir: None,
        }
    }

    /// Open the store in `dir`, creating it if it is empty.
    ///
    /// # Errors
    ///
    /// The directory cannot be read.
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        let lake = iotadb::open(64, 256, 4096, &dir)?;
        Ok(Self {
            lake: Arc::new(RwLock::new(lake)),
            sql: iotadb::new_sql_db(),
            dir: Some(dir),
        })
    }

    /// The SQL registry the psql face reads. Callers do not normally need it; the pg-wire test
    /// takes it so it queries the same registry the server would.
    #[must_use]
    pub fn sql(&self) -> &SharedSqlDb {
        &self.sql
    }

    /// Whether writes are being sealed to disk.
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.dir.is_some()
    }

    /// Apply one mutation atomically: all of it lands, or none of it does.
    fn mutate<T>(&self, f: impl FnOnce(&mut Lorelake) -> CatalogResult<T>) -> CatalogResult<T> {
        let mut lake = self.lake.write().unwrap_or_else(|e| e.into_inner());
        let snapshot = lake.clone();
        let out = match f(&mut lake) {
            Ok(v) => v,
            Err(e) => {
                *lake = snapshot;
                return Err(e);
            }
        };
        if let Some(dir) = &self.dir {
            if let Err(e) = iotadb::seal_to_dir(&lake, dir) {
                *lake = snapshot;
                return Err(CatalogError::Internal(format!(
                    "the metadata write could not be made durable: {e}"
                )));
            }
        }
        Ok(out)
    }

    fn read<T>(&self, f: impl FnOnce(&Lorelake) -> T) -> T {
        let lake = self.lake.read().unwrap_or_else(|e| e.into_inner());
        f(&lake)
    }

    // ── warehouses ──────────────────────────────────────────────────────────

    /// Record (or update) the warehouse → storage-profile binding.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn put_warehouse(&self, row: &WarehouseRow) -> CatalogResult<()> {
        self.mutate(|lake| {
            lake.put_row(KIND_WAREHOUSE, &row.warehouse, row);
            Ok(())
        })
    }

    /// The warehouse row, if this prefix is served.
    #[must_use]
    pub fn warehouse(&self, warehouse: &str) -> Option<WarehouseRow> {
        self.read(|lake| lake.get_row::<WarehouseRow>(KIND_WAREHOUSE, warehouse))
    }

    // ── namespaces ──────────────────────────────────────────────────────────

    /// Create or replace a namespace row.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn put_namespace(&self, row: &NamespaceRow) -> CatalogResult<()> {
        let id = namespace_key(&row.warehouse, &row.parts);
        self.mutate(|lake| {
            lake.put_row(KIND_NAMESPACE, &id, row);
            Ok(())
        })
    }

    /// One namespace.
    #[must_use]
    pub fn namespace(&self, warehouse: &str, parts: &[String]) -> Option<NamespaceRow> {
        let id = namespace_key(warehouse, parts);
        self.read(|lake| lake.get_row::<NamespaceRow>(KIND_NAMESPACE, &id))
    }

    /// The namespaces of a warehouse, optionally only those directly under `parent`.
    ///
    /// Ordered by their parts, so a listing is stable across reads — a client that pages through
    /// it sees each namespace once.
    #[must_use]
    pub fn namespaces(&self, warehouse: &str, parent: Option<&[String]>) -> Vec<NamespaceRow> {
        let mut out = self.read(|lake| {
            let mut out: Vec<NamespaceRow> = lake
                .rows
                .iter()
                .filter(|((kind, _), _)| kind == KIND_NAMESPACE)
                .filter_map(|((_, id), _)| lake.get_row::<NamespaceRow>(KIND_NAMESPACE, id))
                .filter(|row| row.warehouse == warehouse)
                .collect();
            out.sort_by(|a, b| a.parts.cmp(&b.parts));
            out
        });
        if let Some(parent) = parent {
            out.retain(|row| {
                row.parts.len() == parent.len() + 1 && row.parts[..parent.len()] == *parent
            });
        }
        out
    }

    /// Whether any namespace sits under `parts` — the check a drop has to fail on.
    #[must_use]
    pub fn has_child_namespaces(&self, warehouse: &str, parts: &[String]) -> bool {
        self.namespaces(warehouse, Some(parts))
            .into_iter()
            .next()
            .is_some()
    }

    /// Drop a namespace row.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn delete_namespace(&self, warehouse: &str, parts: &[String]) -> CatalogResult<bool> {
        let id = namespace_key(warehouse, parts);
        self.mutate(|lake| {
            let before = lake
                .rows
                .get(&(KIND_NAMESPACE.to_string(), id.clone()))
                .is_some();
            lake.rows.remove(&(KIND_NAMESPACE.to_string(), id));
            Ok(before)
        })
    }

    // ── tables ──────────────────────────────────────────────────────────────

    /// Create or replace a table row.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn put_table(&self, row: &TableRow) -> CatalogResult<()> {
        let id = table_key(&row.warehouse, &row.namespace, &row.name);
        self.mutate(|lake| {
            lake.put_row(KIND_TABLE, &id, row);
            Ok(())
        })
    }

    /// One table.
    #[must_use]
    pub fn table(&self, warehouse: &str, namespace: &[String], name: &str) -> Option<TableRow> {
        let id = table_key(warehouse, namespace, name);
        self.read(|lake| lake.get_row::<TableRow>(KIND_TABLE, &id))
    }

    /// The tables of one namespace, ordered by name.
    #[must_use]
    pub fn tables(&self, warehouse: &str, namespace: &[String]) -> Vec<TableRow> {
        let mut out = self.read(|lake| {
            lake.rows
                .iter()
                .filter(|((kind, _), _)| kind == KIND_TABLE)
                .filter_map(|((_, id), _)| lake.get_row::<TableRow>(KIND_TABLE, id))
                .filter(|row| row.warehouse == warehouse && row.namespace == namespace)
                .collect::<Vec<TableRow>>()
        });
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Every table of a warehouse, across namespaces, ordered by (namespace, name). The register
    /// route searches this for the metadata document it is asked to adopt.
    #[must_use]
    pub fn tables_in_warehouse(&self, warehouse: &str) -> Vec<TableRow> {
        let mut out = self.read(|lake| {
            lake.rows
                .iter()
                .filter(|((kind, _), _)| kind == KIND_TABLE)
                .filter_map(|((_, id), _)| lake.get_row::<TableRow>(KIND_TABLE, id))
                .filter(|row| row.warehouse == warehouse)
                .collect::<Vec<TableRow>>()
        });
        out.sort_by(|a, b| {
            (a.namespace.clone(), a.name.clone()).cmp(&(b.namespace.clone(), b.name.clone()))
        });
        out
    }

    /// Move a table row from one identifier to another, keeping its body.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn rename_table(
        &self,
        warehouse: &str,
        from: &[String],
        from_name: &str,
        to: &[String],
        to_name: &str,
    ) -> CatalogResult<()> {
        let from_id = table_key(warehouse, from, from_name);
        let to_id = table_key(warehouse, to, to_name);
        self.mutate(|lake| {
            let mut row = lake
                .get_row::<TableRow>(KIND_TABLE, &from_id)
                .ok_or_else(|| {
                    CatalogError::NoSuchTable(format!("{}/{from_name}", from.join(".")))
                })?;
            row.namespace = to.to_vec();
            row.name = to_name.to_string();
            lake.rows.remove(&(KIND_TABLE.to_string(), from_id));
            lake.put_row(KIND_TABLE, &to_id, &row);
            Ok(())
        })
    }

    /// Drop a table row.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn delete_table(
        &self,
        warehouse: &str,
        namespace: &[String],
        name: &str,
    ) -> CatalogResult<bool> {
        let id = table_key(warehouse, namespace, name);
        self.mutate(|lake| {
            let before = lake
                .rows
                .get(&(KIND_TABLE.to_string(), id.clone()))
                .is_some();
            lake.rows.remove(&(KIND_TABLE.to_string(), id));
            Ok(before)
        })
    }

    // ── vended credentials ──────────────────────────────────────────────────

    /// Record an issued credential.
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn put_credential(&self, row: &CredentialRow) -> CatalogResult<()> {
        self.mutate(|lake| {
            lake.put_row(KIND_CREDENTIAL, &row.id, row);
            Ok(())
        })
    }

    /// The credential row for an id, if it was issued.
    #[must_use]
    pub fn credential(&self, id: &str) -> Option<CredentialRow> {
        self.read(|lake| lake.get_row::<CredentialRow>(KIND_CREDENTIAL, id))
    }

    /// Revoke a credential (a row removal is a monotone write: it can only take effect once).
    ///
    /// # Errors
    ///
    /// The write could not be made durable.
    pub fn revoke_credential(&self, id: &str) -> CatalogResult<bool> {
        self.mutate(|lake| {
            let before = lake
                .rows
                .get(&(KIND_CREDENTIAL.to_string(), id.to_string()))
                .is_some();
            lake.rows
                .remove(&(KIND_CREDENTIAL.to_string(), id.to_string()));
            Ok(before)
        })
    }

    // ── the psql mirror ─────────────────────────────────────────────────────

    /// Rebuild the two SQL tables from the store.
    ///
    /// Called after every mutation. Cheap by construction: the rows are an in-memory index and the
    /// bodies are already parsed chunks, so this is O(rows), and the registry is a mirror that can
    /// always be thrown away and rebuilt.
    pub async fn mirror(&self) -> CatalogResult<()> {
        let (namespace_rows, table_rows) = self.read(|lake| {
            let mut namespaces: Vec<NamespaceRow> = lake
                .rows
                .iter()
                .filter(|((kind, _), _)| kind == KIND_NAMESPACE)
                .filter_map(|((_, id), _)| lake.get_row::<NamespaceRow>(KIND_NAMESPACE, id))
                .collect();
            namespaces.sort_by(|a, b| {
                (a.warehouse.clone(), a.parts.clone()).cmp(&(b.warehouse.clone(), b.parts.clone()))
            });
            let mut tables: Vec<TableRow> = lake
                .rows
                .iter()
                .filter(|((kind, _), _)| kind == KIND_TABLE)
                .filter_map(|((_, id), _)| lake.get_row::<TableRow>(KIND_TABLE, id))
                .collect();
            tables.sort_by(|a, b| {
                (a.warehouse.clone(), a.namespace.clone(), a.name.clone()).cmp(&(
                    b.warehouse.clone(),
                    b.namespace.clone(),
                    b.name.clone(),
                ))
            });
            (namespaces, tables)
        });

        let mut namespaces_sql = SqlTable::new(vec![
            "warehouse".into(),
            "namespace".into(),
            "properties".into(),
        ]);
        for row in &namespace_rows {
            namespaces_sql.insert(vec![
                SqlValue::Str(row.warehouse.clone()),
                SqlValue::Str(crate::ident::encode_namespace(&row.parts)),
                SqlValue::Str(row.properties.join(",")),
            ]);
        }

        let mut tables_sql = SqlTable::new(vec![
            "warehouse".into(),
            "namespace".into(),
            "name".into(),
            "metadata_location".into(),
            "version".into(),
        ]);
        for row in &table_rows {
            tables_sql.insert(vec![
                SqlValue::Str(row.warehouse.clone()),
                SqlValue::Str(crate::ident::encode_namespace(&row.namespace)),
                SqlValue::Str(row.name.clone()),
                SqlValue::Str(row.metadata_location.clone()),
                SqlValue::Num(row.version),
            ]);
        }

        let mut db = self.sql.lock().await;
        db.put(SQL_NAMESPACES.to_string(), namespaces_sql);
        db.put(SQL_TABLES.to_string(), tables_sql);
        Ok(())
    }

    /// The raw rows of one kind, for a test or an operator that wants the store, not the mirror.
    #[must_use]
    pub fn row_ids(&self, kind: &str) -> Vec<String> {
        self.read(|lake| {
            let mut ids: Vec<String> = lake
                .rows
                .iter()
                .filter(|((k, _), _)| k == kind)
                .map(|((_, id), _)| id.clone())
                .collect();
            ids.sort();
            ids
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_row_survives_the_round_trip_through_the_store() {
        let store = CatalogStore::ephemeral();
        let mut row = NamespaceRow {
            warehouse: "wh".into(),
            parts: vec!["main".into(), "sub".into()],
            properties: Vec::new(),
            created_ms: 7,
        };
        let mut props = std::collections::HashMap::new();
        props.insert("owner".to_string(), "ann".to_string());
        row.set_properties(&props);
        store.put_namespace(&row).unwrap();
        let back = store
            .namespace("wh", &["main".to_string(), "sub".to_string()])
            .expect("the row is there");
        assert_eq!(back, row);
        assert_eq!(
            back.properties_map().get("owner").map(String::as_str),
            Some("ann")
        );
    }

    #[test]
    fn namespaces_are_scoped_to_their_warehouse_and_parent() {
        let store = CatalogStore::ephemeral();
        for (warehouse, parts) in [
            ("wh", vec!["main"]),
            ("wh", vec!["main", "sub"]),
            ("wh", vec!["other"]),
            ("other", vec!["main"]),
        ] {
            store
                .put_namespace(&NamespaceRow {
                    warehouse: warehouse.into(),
                    parts: parts.iter().map(|s| (*s).to_string()).collect(),
                    properties: Vec::new(),
                    created_ms: 0,
                })
                .unwrap();
        }
        let all = store.namespaces("wh", None);
        assert_eq!(all.len(), 3);
        let under_main = store.namespaces("wh", Some(&["main".to_string()]));
        assert_eq!(under_main.len(), 1);
        assert_eq!(
            under_main[0].parts,
            vec!["main".to_string(), "sub".to_string()]
        );
        assert!(store.has_child_namespaces("wh", &["main".to_string()]));
        assert!(!store.has_child_namespaces("wh", &["other".to_string()]));
    }

    #[test]
    fn a_rename_moves_the_row_and_leaves_one_behind() {
        let store = CatalogStore::ephemeral();
        let row = TableRow {
            warehouse: "wh".into(),
            namespace: vec!["main".into()],
            name: "t".into(),
            metadata_location: "s3://b/wh/main/t/metadata/00000-x.metadata.json".into(),
            metadata: "{}".into(),
            version: 0,
            created_ms: 0,
            updated_ms: 0,
        };
        store.put_table(&row).unwrap();
        store
            .rename_table("wh", &["main".into()], "t", &["main".into()], "u")
            .unwrap();
        assert!(store.table("wh", &["main".into()], "t").is_none());
        let moved = store.table("wh", &["main".into()], "u").expect("moved");
        assert_eq!(moved.metadata_location, row.metadata_location);
    }
}
