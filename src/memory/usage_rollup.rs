//! usage_rollup — per-model / per-provider / per-folder usage aggregation
//! over iotadb's count face.
//!
//! **Webfold refactor:** the stats TypeScript package's `db.ts` (2,190
//! LoC) runs `SELECT ... GROUP BY timestamp, model, provider` against a
//! SQLite `messages` table, plus 15+ indexes. This module replaces that
//! with iotadb's `fold_count`/`read_count` — one iotadb `Lorelake` per
//! store dir, one dimension per rollup axis, one key per coordinate.
//!
//! ## The isomorph
//!
//! `stats/db.ts`'s rollup is `GROUP BY (dim, key)` over the parsed
//! usage rows. iotadb's count face is a `(dim, key) → B/U accumulator`
//! (`fold_count` + `read_count` + `merge_counts`). Same semantic — one
//! scalar per `(dim, key)`, order-free merge (commutative fold) — no
//! SQL, no Bun:sqlite, no second DB file.
//!
//! ## The five dimensions
//!
//! Each `UsageRecord` folds into 5 count coordinates:
//! 1. `"model"` → `model` string
//! 2. `"provider"` → `provider` string
//! 3. `"folder"` → project folder
//! 4. `"agent_type"` → main / subagent / advisor
//! 5. `"hour"` → the `(hour, model)` pair, for the burn curve
//!
//! Each coordinate carries the input/output token sum (the B/U fold's
//! `+` applicative). The `store` call is one `fold_count` per dim; the
//! `read` is one `read_count` per dim/key — O(1) on hashtrinity's `Table`.

use std::path::{Path, PathBuf};

use crate::Lorelake;

use crate::memory::session_log::UsageRecord;

/// The count dimensions.
pub mod dims {
    pub const MODEL: &str = "model";
    pub const PROVIDER: &str = "provider";
    pub const FOLDER: &str = "folder";
    pub const AGENT_TYPE: &str = "agent_type";
    /// Combined `hour:provider:model` — the time-series coordinate.
    pub const HOUR_MODEL: &str = "hour_model";
    pub const HOUR_PROVIDER: &str = "hour_provider";
}

/// The usage rollup store — one iotadb `Lorelake`, 6 count dims.
pub struct UsageRollup {
    store: Lorelake,
    dir: PathBuf,
}

impl UsageRollup {
    /// Open (or create) a usage rollup store rooted at `dir`.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let rollup_dir = dir.join("usage");
        std::fs::create_dir_all(&rollup_dir).map_err(|e| format!("iotadb usage mkdirs: {e}"))?;
        let store = match crate::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &rollup_dir) {
            Ok(Some(s)) => s,
            Ok(None) => Lorelake::with_ontology_defaults(),
            Err(e) => return Err(format!("iotadb load_from_dir: {e}")),
        };
        Ok(UsageRollup {
            store,
            dir: rollup_dir,
        })
    }

    /// Fold one `UsageRecord` into all 6 dims. Each is one `fold_count`
    /// on iotadb's count face — a B/U accumulator keyed by `(dim, key)`.
    pub fn record(&mut self, r: &UsageRecord) {
        let hour = r.timestamp / 3600;
        // Per-model input/output tokens.
        self.store
            .fold_count(dims::MODEL, &r.model, r.input_tokens as f64);
        self.store
            .fold_count(dims::MODEL, &r.model, r.output_tokens as f64);
        // Per-provider.
        self.store
            .fold_count(dims::PROVIDER, &r.provider, r.input_tokens as f64);
        self.store
            .fold_count(dims::PROVIDER, &r.provider, r.output_tokens as f64);
        // Per-folder (project).
        self.store
            .fold_count(dims::FOLDER, &r.folder, r.input_tokens as f64);
        self.store
            .fold_count(dims::FOLDER, &r.folder, r.output_tokens as f64);
        // Per-agent-type.
        self.store
            .fold_count(dims::AGENT_TYPE, &r.agent_type, r.input_tokens as f64);
        self.store
            .fold_count(dims::AGENT_TYPE, &r.agent_type, r.output_tokens as f64);
        // Per-hour time series (the TS version's `ModelTimeSeriesPoint`).
        let hour_model = format!("{}:{}", hour, r.model);
        self.store
            .fold_count(dims::HOUR_MODEL, &hour_model, r.input_tokens as f64);
        let hour_provider = format!("{}:{}", hour, r.provider);
        self.store
            .fold_count(dims::HOUR_PROVIDER, &hour_provider, r.input_tokens as f64);
    }

    /// Fold a batch of records (the incremental sync face).
    pub fn record_batch(&mut self, records: &[UsageRecord]) {
        for r in records {
            self.record(r);
        }
    }

    /// Read one count coordinate (O(1) on hashtrinity's `Table`).
    pub fn read(&self, dim: &str, key: &str) -> Option<f64> {
        self.store.read_count(dim, key).map(|s| s.sum)
    }

    /// The store dir (for seal/load).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Seal to disk (iotadb's own layout).
    pub fn seal(&self) -> Result<(), String> {
        crate::seal_to_dir(&self.store, &self.dir).map_err(|e| format!("iotadb seal: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_rollup_counts() {
        let dir = std::env::temp_dir().join(format!("usage_rollup_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rollup = UsageRollup::open(&dir).unwrap();

        let r = UsageRecord {
            model: "claude-opus-4-8".into(),
            provider: "anthropic".into(),
            input_tokens: 100,
            output_tokens: 50,
            timestamp: 1_000_000,
            ..Default::default()
        };
        rollup.record(&r);
        rollup.record(&r); // two calls — the B/U fold adds

        assert_eq!(rollup.read(dims::MODEL, "claude-opus-4-8"), Some(300.0));
        assert_eq!(rollup.read(dims::PROVIDER, "anthropic"), Some(300.0));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
