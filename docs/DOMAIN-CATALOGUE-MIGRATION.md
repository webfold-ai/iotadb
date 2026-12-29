# Explicit application catalogue ownership

Application catalogue definitions now live in `webfold-ai/domain-ontologies`.
iotaDB retains schema types, storage, indexing, import/export, graph traversal,
reflection, namespacing, union operations and the generic catalogue registry.
`iotadb::catalogue` automatically installs only its reflected-model catalogue.

At the application composition root, install the existing domain vocabulary:

```rust
// Requires the matching domain-ontologies revision.
domain_ontologies::install_catalogues()?;
let (ontology, provenance) = iotadb::catalogue::all();
```

Builder imports move from `iotadb::ontology` to domain-ontologies' `tracker`,
`board`, `portfolio`, `civic`, `geopolity`, `infra`, `agent_sessions` and
`trust_safety` modules. Quality/benchmark snapshots and their typed instance
loaders move to `domain_ontologies::development`. The generic codegraph and room
lineage loaders remain in iotaDB. The `ontology_reflect` binary and its bundled
catalogue assets move to domain-ontologies; its command-line syntax is unchanged.

This is an intentional API/default-registration change. Land the matching
catalogue commit and update affected application imports/initialization before
updating their iotaDB pin. An application that does not need those catalogues no
longer compiles or registers them implicitly. No database-to-application
back-dependency or second durable store is introduced.

All catalogue/type/property/link identities are preserved at the new owner,
including board state slug/icon and page state/revision/publication-day fields.
Original catalogue tests move with those definitions; generic engine tests stay
in iotaDB. Existing persisted rows are not rewritten by this source migration.
