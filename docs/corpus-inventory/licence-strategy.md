# Licence strategy: attaching rights to sources

How the `licence` column in `australian-sources.md` should become a Statement field in the ontology. The schema is the authority, so this note follows it.

## Where the field lives

The schemas already carry rights as plain strings:

- `schemas/dataset.json`: `license` (string or null). "Licence string/URI as published."
- `schemas/document.json`: `rights` (string or null). "Licence/rights statement as published."

Both sit under the `x-provenance-columns` convention in `schemas/org.json`. Every non-key field `f` gets a sibling `f_source` and `f_as_of`. A licence is therefore a Statement with three parts: the value, where it came from, and when it was read. No new field is needed for the basic case.

```
dataset:data-gov-au:<id>
  license         = "CC-BY-4.0"
  license_source  = "data.gov.au package licence field"
  license_as_of   = "<date the licence was read>"
```

## Two licences per record

Some records carry two licences: the catalogue metadata and the content it points to. Crossref and OpenAlex metadata are CC0, but the linked papers have their own rights. The schema has only one licence field per entity, so:

- Put the licence of the resource itself in `license` (Dataset) or `rights` (Document).
- Record the catalogue's metadata licence in `license_source`, for example "Crossref metadata CC0".

If we later need both values stored as fields, that is a schema change to `schemas/`. That is out of scope for this inventory, so it is flagged as a follow-up, not made here.

## Classes and examples

The `licence` enum in the inventory uses these classes. One example per class follows. Values in quotes are the strings the ingest would write. Nothing here is verified against a live source.

| Class | Example `license` value | Notes |
|---|---|---|
| `CC-BY` | `"CC-BY-4.0"` | Default for most AU federal and state portals. Attribution is required. Record the version, because some datasets are CC BY 3.0 AU. |
| `CC0` | `"CC0-1.0"` | Crossref, DataCite, OpenAlex, ROR and ORCID metadata. Dedication, no attribution needed. |
| `CC-BY-SA` | `"CC-BY-SA-4.0"` | Not used by any row in this inventory. Share-alike means derived outputs must carry the same licence. Quarantine any mix with other classes. |
| `ODC-BY` | `"ODC-BY-1.0"` | Not used by any row in this inventory. Database licence, attribution required. Kept for completeness. |
| `OGL` | `"OGL-UK-3.0"` | Not used by any row in this inventory. The UK Open Government Licence. AU portals use CC BY instead. Listed so an AU source that cites OGL is not misread. |
| `GFDL` | `"GFDL-1.3"` | Not used by any row in this inventory. Copyleft. Kept for completeness. |
| `public-domain` | `"public-domain"` | PubMed metadata (NLM) and some historic material. No restriction. Still record the source. |
| `custom` | `"custom"` plus the terms URL in `license_source` | Terms of use, not a licence. Examples: ABN Lookup, ASIC Connect, SSRN, CNKI, AEMO NEMWEB. Treat as restricted until a human reads the terms. |
| `mixed` | `"mixed"` plus a per-record field | Aggregators (data.gov.au, CSIRO DAP, OpenAlex-linked full text, figshare, GBIF). The licence is set per record and must be read from that record, never assumed from the portal. |
| `unknown` | `null` for `license`, with `license_source` = "unknown" | Not confirmed in this inventory. Quarantine. Do not redistribute. |

## Default handling for uncertain licences

1. A record whose class is `unknown` or `custom` is **quarantined by default**. Store the metadata and the source URL, do not store or redistribute the content, and set `license` to null.
2. A `mixed` record takes the licence from its own record. If the record has no licence field, treat it as `unknown`.
3. A `CC-BY` record needs its attribution string stored with it. The attribution comes from the publisher, not from our own name.
4. Personal information (for example `person:*` records, tenant data, linked health data) is never released by licence alone. Licence and PII-handling rules are separate gates. Both must pass.

## Caveats

- Licence strings were taken from memory of publisher policies. None were checked against the current publisher pages. Every row marked `UNVERIFIED` in `australian-sources.md` has an unverified licence as well as an unverified URL.
- AU open-data defaults are generally CC BY 4.0 or CC BY 3.0 AU. The exact version matters for attribution text, so confirm it per source.
- `custom` and `unknown` are conservative defaults, not legal conclusions. Anyone relying on a licence should read the publisher's terms.
