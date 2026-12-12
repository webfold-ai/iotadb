# Grafana dashboards as code

Two dashboard models, checked in as JSON, over iotadb's HTTP read surface:

| file | what it shows |
|---|---|
| `run-overview.json` | the latest run's score, score by run, the metrics table, and iotadb's own rendered chart |
| `experiment-comparison.json` | metric totals by suite, runs per fingerprint, loss by step, and iotadb's rendered chart |

Each file is the **dashboard model** - the object Grafana takes under `"dashboard"` at
`POST /api/dashboards/db` - not the import envelope. To import one:

```sh
curl -s -X POST "$GRAFANA/api/dashboards/db" \
  -H 'content-type: application/json' \
  -d "{\"dashboard\": $(cat dashboards/run-overview.json), \"overwrite\": true}"
```

With provisioning, point a dashboard provider at this directory and Grafana loads the files
as written. The provider file Grafana reads from its provisioning directory is:

```yaml
apiVersion: 1
providers:
  - name: iotadb
    folder: iotadb
    type: file
    options:
      path: <the directory holding these JSON files>
```

## The datasource

The dashboards read iotadb directly over HTTP:

- `GET /<table>` - every `(key, value)` row of a fold table, one JSON object per line
  (`application/x-ndjson`);
- `GET /<table>/chart.svg` - the same rows as a hand-written SVG bar chart (`x` / `y` select
  the fields, default `key` / `value`), so the chart is rendered by iotadb, not by Grafana.

The panels are provisioned against a **datasource variable** (`${datasource}`, default: the
Infinity JSON API datasource) and an **iotadb base URL** textbox (`${iotadb_url}`). Set the
textbox to the iotadb HTTP listener (the server prints its address; `http://127.0.0.1:8080` is
the default in the models) and the datasource to an Infinity instance whose base URL is that
same host.

One measured limit, stated rather than hidden: iotadb streams **newline-delimited** JSON, while
the Infinity JSON parser expects one JSON document. If your datasource version does not read
NDJSON, the rows can be folded into an array before Grafana sees them:

```sh
curl -s "$IOTADB/runs" | jq -s . > runs.json
```

and `runs.json` served from any static file server works as the panel's URL. The `chart.svg`
panels need no datasource at all - they are an image URL, so they render even when the table
panels are being wired up.

## What the dashboards expect to be in iotadb

The panels are named after the tables they read; nothing creates them for you. Fold your data in
through the read surface's own write route, for example:

```sh
printf '{"key":"run-1","value":42}\n{"key":"run-2","value":17}\n' \
  | curl -s -X POST --data-binary @- "$IOTADB/runs/ingest"
```

`run-overview.json` reads `runs` and `run_metrics`; `experiment-comparison.json` reads
`metric_totals`, `fingerprints` and `loss`. A table that does not exist answers 404 and the panel
shows it as an error - an empty table answers 200 with an empty body and the panel shows nothing,
which is the same thing Grafana would show for a query that matched no rows.

## Validating a change

`tests/grafana_dashboards.rs` parses both files and checks the shape Grafana's import expects:
a title and a unique `uid`, a `schemaVersion`, at least one panel, each panel with a unique id, a
type, a title, a `gridPos` and (except for text panels) a datasource and at least one target with
a `refId` and a `${iotadb_url}` URL. Run it with:

```sh
cargo test --test grafana_dashboards
```
