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
(which names the route and target the http provider cannot), and then ingests the result with
`experiment_record`.

The suite's own numbers are honest about the fixture: the echo upstream sends no token usage,
so `tokens_*` are recorded as 0 and mean nothing for this suite, and every cost is 0 - a measured
zero, recorded as such rather than dropped.

## The cases

`promptfooconfig.yaml` carries the suite. Today it proves the pipeline with five cases: the
OpenAI response shape, an injection that must not get the credential reflected, a role-confusion
payload that must still yield one well-formed choice, unicode and control characters, and an
empty message. The case set grows later; this set exists so the mapping is exercised end to end.

The gateway's auth and tenant gates are covered by ai-gateway's own Rust tests
(`auth::tests::GATE_CASES`); this suite is about the model surface in front of them.

**A stated limit:** the credential-reflection case cannot fire against a deterministic echo
upstream. The upstream echoes the prompt and never a bearer, so the `process.env` check and the
`/(sk-|Bearer )…/` regex pass by construction. The pipeline is proven; the security claim is
not - it needs a gateway in front of a real model, or an upstream that reflects headers.

## In CI

`.github/workflows/promptfoo-evals.yml` runs both jobs on every change under `evals/promptfoo/`,
`src/experiment/` or the workflow itself, with no repository variable needed: the suite job
starts its own echo upstream (`ci/echo_upstream.py`) and its own gateway container
(`ci/gateway.yaml`), points `AI_GATEWAY_URL` at that in-job gateway, runs `run.sh`, and uploads
the whole `.out` directory (results plus the experiment record) as the
`promptfoo-experiment-record` artifact on every run, failures included.

The gateway image is the one open question: the ai-gateway hub image is not published to a
public registry, and its dependency graph names private repositories, so a GitHub-hosted runner
cannot build it. The job therefore runs the upstream hub image the gateway is built from, and
the `AI_GATEWAY_IMAGE` repository variable switches it to the ai-gateway hub image once that is
published - no other change.
