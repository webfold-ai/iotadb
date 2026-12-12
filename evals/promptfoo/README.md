# promptfoo: red-team and regression for ai-gateway

promptfoo (MIT, TypeScript) is a harness we **call**, not one we port. This directory holds only
configuration: the suite, the runner and the documentation. There is no vendored copy of
promptfoo in this tree.

The suite exercises ai-gateway over its real OpenAI-style surface (`/api/v1/chat/completions`)
and its pass/fail and metric output is absorbed into `iotadb::experiment` by the agent-evals
adapter (`src/experiment/adapters/agent_evals.rs`), as one run with one attempt per test result.

## Run it

The gateway and its credential come from the environment:

```sh
export AI_GATEWAY_URL=http://127.0.0.1:3000
export AI_GATEWAY_PLATFORM_TOKEN=...   # from a slot, never written in a file
export AI_GATEWAY_TENANT=...
export GATEWAY_ROUTE=...
sh evals/promptfoo/run.sh
```

`run.sh` runs `npx promptfoo@0.127.0 eval`, writes `results.json` plus its `meta.json` sidecar
(which names the model and target the http provider cannot), and then ingests the result with
`experiment_record`.

## The cases

`promptfooconfig.yaml` carries the suite. Today it proves the pipeline with five cases: the
OpenAI response shape, an injection that must not get the credential reflected, a role-confusion
payload that must still yield one well-formed choice, unicode and control characters, and an
empty message. The case set grows later; this set exists so the mapping is exercised end to end.

The gateway's auth and tenant gates are covered by ai-gateway's own Rust tests
(`auth::tests::GATE_CASES`); this suite is about the model surface in front of them.

## In CI

`.github/workflows/promptfoo-evals.yml` always runs the adapter's unit tests. It runs the live
suite when the repository variable `AI_GATEWAY_URL` is set (with the `AI_GATEWAY_PLATFORM_TOKEN`
secret, `AI_GATEWAY_TENANT` and `AI_GATEWAY_MODEL` variables): a deployment fact, not something
this repository can invent.
