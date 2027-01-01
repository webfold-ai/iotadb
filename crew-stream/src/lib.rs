//! Sparse DRISL deliveries for an existing packed ref. The owner supplies the
//! authorized scope, parent head, next feed revision, root and recipe. Publish
//! with seal_to_dir before acknowledging the delivery. Empty updates are valid.
pub mod seal;
use anyhow::{ensure, Result};
use iotadb::{
    tree::{packed, ProjectionReport},
    Lorelake,
};
use std::collections::BTreeMap;
use time::OffsetDateTime;
use url::Url;
use wirefold::content::{
    dasl, fisl,
    projection::{self, Context},
    Cid,
};

/// Inline UTF-8 inputs for small projections. None is a tombstone.
pub type Edits = Vec<(String, Option<String>)>;
pub struct Lease<'a> {
    pub scope: &'a str,
    pub head: &'a str,
    pub revision: u64,
    /// Transformation identity including configuration.
    pub recipe: &'a [u8],
}
impl Lease<'_> {
    fn context(&self) -> Context {
        Context {
            scope: dasl(format!("iotadb.packed.edits.v1/{}", self.scope).as_bytes()),
            source: dasl(self.head.as_bytes()),
            recipe: dasl(self.recipe),
            cursor: self.revision,
        }
    }
    pub fn seal(&self, changes: &Edits) -> Result<(Cid, Vec<u8>)> {
        validate(changes)?;
        projection::seal(self.context(), changes)
    }
    /// Locations are untrusted. Supply exact operator-approved endpoints and a
    /// bounded, no-redirect transport. Never infer an expected root from discovery.
    pub fn apply(
        &self,
        lake: &mut Lorelake,
        root: Cid,
        locations: &[u8],
        approved: &[Url],
        clock: impl Fn() -> OffsetDateTime,
        fetch: impl FnMut(&Url, usize) -> Result<Option<Vec<u8>>>,
        mut produce: impl FnMut(&str, &str) -> Result<Vec<u8>>,
    ) -> Result<ProjectionReport> {
        let context = self.context();
        let edits: Edits = projection::restore(
            root,
            context,
            locations,
            fisl::Format::Json,
            approved,
            clock,
            fetch,
        )?;
        validate(&edits)?;
        let changes: BTreeMap<_, _> = edits
            .iter()
            .map(|(k, v)| {
                let pin = v
                    .as_ref()
                    .map(|s| -> Result<[u8; 32]> { Ok(dasl(s.as_bytes()).hash().try_into()?) })
                    .transpose()?;
                Ok((k.clone(), pin))
            })
            .collect::<Result<_>>()?;
        let inputs: BTreeMap<_, _> = edits.into_iter().collect();
        packed::project(
            lake,
            self.scope,
            self.head,
            context.recipe.hash().try_into()?,
            &changes,
            |k| {
                let value = inputs
                    .get(k)
                    .and_then(Option::as_deref)
                    .ok_or_else(|| anyhow::anyhow!("missing changed input"))?;
                produce(k, value)
            },
        )
        .map_err(|e| anyhow::anyhow!("packed projection failed: {e:?}"))
    }
}
fn validate(rows: &Edits) -> Result<()> {
    ensure!(rows.len() <= 4096, "too many changes");
    ensure!(
        rows.windows(2).all(|w| w[0].0 < w[1].0),
        "unordered or duplicate keys"
    );
    ensure!(
        rows.iter().all(|(k, _)| (1..=192).contains(&k.len())
            && k.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))),
        "invalid key"
    );
    Ok(())
}
