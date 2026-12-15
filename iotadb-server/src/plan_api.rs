//! `/plan/v1/*` — the planner over HTTP, behind kleis API keys.
//!
//! | route | scope |
//! |---|---|
//! | `GET  /plan/v1/specs` | `plan:read` |
//! | `POST /plan/v1/specs` | `plan:write` |
//! | `POST /plan/v1/goals` | `plan:write` |
//! | `POST /plan/v1/plans` `{incident_kind, strict?}` | `plan:write` |
//! | `GET  /plan/v1/plans/:id` | `plan:read` |
//! | `POST /plan/v1/plans/:id/approve` `{action_type_id}` | `plan:approve` |
//! | `POST /plan/v1/plans/:id/run` | `plan:run` |
//! | `GET  /plan/v1/runs/:id` | `plan:read` |
//! | `POST /plan/v1/runs/:id/abandon` `{reason}` | `plan:run` |
//!
//! Authentication is `Authorization: Bearer <kleis key>`. A key is accepted only when kleis
//! says it is valid (not revoked, expired, quarantined or tied to an inactive account), it
//! belongs to the tenant this deployment serves, and it carries the route's scope. A refused
//! key gets a bare 401 whatever the reason (the reason goes to stderr), and a valid key
//! without the scope gets 403.
//!
//! The principal recorded as requester, approver and runner is `<tenant>:<owner_sub>` from the
//! key, never a field in the request body. A principal cannot approve a plan it requested.
//!
//! A run is started with 202 and carried out in the background; poll `GET /plan/v1/runs/:id`.
//! A step is performed by the configured [`ActionExecutor`]. Every state change is sealed to
//! disk before the response; if sealing fails the response is 500 and says so.
//!
//! Not here: rate limiting, and a way to list all plans (read one by id).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iotadb::http_stack::{Client, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::ontology::plan::ActionSpec;
use iotadb::ontology::plan_exec::{
    abandon_run, begin_step, finish_step, run, runs_for, start_run, steps_of, ActionExecutor,
    ExecError, Next, StepContext,
};
use iotadb::ontology::plan_store::{
    action_specs, grant_approval, grants_for, plan_incident_as, put_action_spec, put_incident_goal,
    records_for, IncidentGoal, StoreError,
};
use iotadb::Lorelake;
use kleis::{CredentialStore, KeyCheck};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub const SCOPE_READ: &str = "plan:read";
pub const SCOPE_WRITE: &str = "plan:write";
pub const SCOPE_APPROVE: &str = "plan:approve";
pub const SCOPE_RUN: &str = "plan:run";

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn json(status: StatusCode, body: &impl Serialize) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::new(status, bytes).with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
}

fn error(status: StatusCode, msg: impl ToString) -> Response {
    json(status, &serde_json::json!({ "error": msg.to_string() }))
}

fn body_of<T: serde::de::DeserializeOwned>(req: &Request) -> Result<T, Box<Response>> {
    serde_json::from_slice(req.body()).map_err(|e| Box::new(error(StatusCode::BAD_REQUEST, e)))
}

fn param(req: &Request, name: &str) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get(name).map(str::to_string))
}

fn conflict() -> StatusCode {
    StatusCode::from_u16(409).unwrap_or(StatusCode::BAD_REQUEST)
}

fn unprocessable() -> StatusCode {
    StatusCode::from_u16(422).unwrap_or(StatusCode::BAD_REQUEST)
}

fn store_status(e: &StoreError) -> StatusCode {
    match e {
        StoreError::BadInput(_) => StatusCode::BAD_REQUEST,
        StoreError::NotPending { .. } => conflict(),
        StoreError::SelfApproval(_) => StatusCode::FORBIDDEN,
        StoreError::Plan(_) => unprocessable(),
    }
}

fn exec_status(e: &ExecError) -> StatusCode {
    match e {
        ExecError::UnknownPlan(_) | ExecError::UnknownRun(_) => StatusCode::NOT_FOUND,
        ExecError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => conflict(),
    }
}

/// Where a step is sent. Configured by the operator, never by an API caller.
#[derive(Clone, Debug, Deserialize)]
pub struct Target {
    pub url: String,
    /// Name of the environment variable holding the bearer token sent with the step.
    #[serde(default)]
    pub token_env: Option<String>,
}

/// Performs a step by POSTing it to the operator-configured URL for its action.
///
/// The body is the step context as JSON; `Idempotency-Key` carries the step's stable key. Any
/// 2xx is success; anything else, a transport error or a timeout is failure. A timeout means
/// the outcome is unknown, and the recorded failure says so. Redirects are not followed.
pub struct HttpExecutor {
    client: Client,
    targets: BTreeMap<String, (String, Option<String>)>,
    timeout: Duration,
    handle: tokio::runtime::Handle,
}

impl HttpExecutor {
    /// Reads `{"<action_type_id>": {"url": "...", "token_env": "NAME"}}`.
    ///
    /// # Errors
    ///
    /// An unreadable file, bad JSON, a URL that is not http(s), or a `token_env` variable that
    /// is not set.
    pub fn load(
        path: &std::path::Path,
        timeout: Duration,
        handle: tokio::runtime::Handle,
    ) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let table: BTreeMap<String, Target> =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut targets = BTreeMap::new();
        for (action, t) in table {
            if !(t.url.starts_with("https://") || t.url.starts_with("http://")) {
                return Err(format!("{action}: url must be http:// or https://"));
            }
            let token = match &t.token_env {
                Some(name) => Some(
                    std::env::var(name)
                        .map_err(|_| format!("{action}: environment variable {name} is not set"))?,
                ),
                None => None,
            };
            targets.insert(action, (t.url, token));
        }
        Ok(Self {
            client: Client::builder().redirect(false).build(),
            targets,
            timeout,
            handle,
        })
    }
}

impl ActionExecutor for HttpExecutor {
    fn handles(&self, action_type_id: &str) -> bool {
        self.targets.contains_key(action_type_id)
    }

    fn execute(&self, ctx: &StepContext) -> Result<(), String> {
        let (url, token) = self
            .targets
            .get(&ctx.action_type_id)
            .ok_or_else(|| format!("no target configured for {}", ctx.action_type_id))?;
        let body = serde_json::json!({
            "plan_id": ctx.plan_id,
            "run_id": ctx.run_id,
            "step_index": ctx.step_index,
            "action_type_id": ctx.action_type_id,
            "principal": ctx.principal,
            "idempotency_key": ctx.idempotency_key,
        });
        let mut req = self
            .client
            .post(url)
            .header(
                "content-type",
                iotadb::http_stack::header_value("application/json"),
            )
            .header(
                "idempotency-key",
                iotadb::http_stack::header_value(ctx.idempotency_key.as_str()),
            )
            .body(body.to_string());
        if let Some(t) = token {
            req = req.header(
                "authorization",
                iotadb::http_stack::header_value(format!("Bearer {t}").as_str()),
            );
        }
        let timeout = self.timeout;
        let outcome = self
            .handle
            .block_on(async move { tokio::time::timeout(timeout, req.send()).await });
        match outcome {
            Err(_) => Err(format!(
                "no answer within {}s; whether the action ran is unknown",
                timeout.as_secs()
            )),
            Ok(Err(e)) => Err(format!("transport error: {e}")),
            Ok(Ok(resp)) if resp.status().is_success() => Ok(()),
            Ok(Ok(resp)) => Err(format!("target answered {}", resp.status().as_u16())),
        }
    }
}

struct Inner {
    store: Mutex<Lorelake>,
    dir: Option<PathBuf>,
    kleis: Arc<std::sync::Mutex<CredentialStore>>,
    tenant: String,
    executor: Arc<dyn ActionExecutor>,
}

/// The planner API over one store, one kleis credential store and one tenant.
#[derive(Clone)]
pub struct PlanApi {
    inner: Arc<Inner>,
}

#[derive(Deserialize)]
struct PlanRequest {
    incident_kind: String,
    #[serde(default = "yes")]
    strict: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct ApproveRequest {
    action_type_id: String,
}

#[derive(Deserialize)]
struct AbandonRequest {
    reason: String,
}

impl PlanApi {
    /// `dir` is where the store is sealed after every change; `None` keeps it in memory only.
    pub fn new(
        store: Lorelake,
        dir: Option<PathBuf>,
        kleis: CredentialStore,
        tenant: impl Into<String>,
        executor: Arc<dyn ActionExecutor>,
    ) -> Self {
        Self::new_shared(
            store,
            dir,
            Arc::new(std::sync::Mutex::new(kleis)),
            tenant,
            executor,
        )
    }

    /// Like [`PlanApi::new`] over a credential store the caller also holds. kleis takes an exclusive lock on its
    /// directory, so the server opens it once and shares it between this API and the listener faces' guard.
    pub fn new_shared(
        store: Lorelake,
        dir: Option<PathBuf>,
        kleis: Arc<std::sync::Mutex<CredentialStore>>,
        tenant: impl Into<String>,
        executor: Arc<dyn ActionExecutor>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: Mutex::new(store),
                dir,
                kleis,
                tenant: tenant.into(),
                executor,
            }),
        }
    }

    /// The principal behind the request, or the response to send instead.
    fn authorize(&self, req: &Request, scope: &str) -> Result<String, Box<Response>> {
        let unauthorized = || {
            Box::new(
                Response::new(
                    StatusCode::UNAUTHORIZED,
                    b"{\"error\":\"unauthorized\"}".to_vec(),
                )
                .with_header(
                    "content-type",
                    iotadb::http_stack::header_value("application/json"),
                )
                .with_header(
                    "www-authenticate",
                    iotadb::http_stack::header_value("Bearer"),
                ),
            )
        };
        let key = crate::face_auth::bearer(req).ok_or_else(unauthorized)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let check = self
            .inner
            .kleis
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .verify_detailed(key, now);
        let meta = match check {
            KeyCheck::Valid(m) => m,
            other => {
                eprintln!("iotadb-server: plan API refused a key: {}", other.code());
                return Err(unauthorized());
            }
        };
        if meta.tenant != self.inner.tenant {
            eprintln!("iotadb-server: plan API refused a key from another tenant");
            return Err(unauthorized());
        }
        if !meta.scopes.iter().any(|s| s == scope) {
            return Err(Box::new(error(
                StatusCode::FORBIDDEN,
                format!("missing scope {scope}"),
            )));
        }
        let who = if meta.owner_sub.is_empty() {
            meta.id.as_str()
        } else {
            meta.owner_sub.as_str()
        };
        Ok(format!("{}:{who}", meta.tenant))
    }

    /// Seals the store, or says why it could not.
    fn persist(&self, store: &Lorelake) -> Result<(), Box<Response>> {
        let Some(dir) = &self.inner.dir else {
            return Ok(());
        };
        iotadb::seal_to_dir(store, dir).map(|_| ()).map_err(|e| {
            Box::new(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the change is in memory but could not be written to disk: {e}"),
            ))
        })
    }

    pub fn router(&self) -> Router {
        macro_rules! route {
            ($router:expr, $method:expr, $path:expr, $handler:ident) => {{
                let api = self.clone();
                $router.route($method, $path, move |req| {
                    let api = api.clone();
                    async move { api.$handler(req).await }
                })
            }};
        }
        let r = Router::new();
        let r = route!(r, Method::GET, "/plan/v1/specs", list_specs);
        let r = route!(r, Method::POST, "/plan/v1/specs", put_spec);
        let r = route!(r, Method::POST, "/plan/v1/goals", put_goal);
        let r = route!(r, Method::POST, "/plan/v1/plans", make_plan);
        let r = route!(r, Method::GET, "/plan/v1/plans/:id", get_plan);
        let r = route!(r, Method::POST, "/plan/v1/plans/:id/approve", approve);
        let r = route!(r, Method::POST, "/plan/v1/plans/:id/run", start);
        let r = route!(r, Method::GET, "/plan/v1/runs/:id", get_run);
        route!(r, Method::POST, "/plan/v1/runs/:id/abandon", abandon)
    }

    async fn list_specs(&self, req: Request) -> Response {
        if let Err(r) = self.authorize(&req, SCOPE_READ) {
            return *r;
        }
        let store = self.inner.store.lock().await;
        json(StatusCode::OK, &action_specs(&store))
    }

    async fn put_spec(&self, req: Request) -> Response {
        if let Err(r) = self.authorize(&req, SCOPE_WRITE) {
            return *r;
        }
        let spec: ActionSpec = match body_of(&req) {
            Ok(s) => s,
            Err(r) => return *r,
        };
        let mut store = self.inner.store.lock().await;
        if let Err(e) = put_action_spec(&mut store, &spec) {
            return error(store_status(&e), e);
        }
        if let Err(r) = self.persist(&store) {
            return *r;
        }
        json(StatusCode::OK, &serde_json::json!({ "ok": true }))
    }

    async fn put_goal(&self, req: Request) -> Response {
        if let Err(r) = self.authorize(&req, SCOPE_WRITE) {
            return *r;
        }
        let goal: IncidentGoal = match body_of(&req) {
            Ok(g) => g,
            Err(r) => return *r,
        };
        let mut store = self.inner.store.lock().await;
        if let Err(e) = put_incident_goal(&mut store, &goal) {
            return error(store_status(&e), e);
        }
        if let Err(r) = self.persist(&store) {
            return *r;
        }
        json(StatusCode::OK, &serde_json::json!({ "ok": true }))
    }

    async fn make_plan(&self, req: Request) -> Response {
        let principal = match self.authorize(&req, SCOPE_WRITE) {
            Ok(p) => p,
            Err(r) => return *r,
        };
        let body: PlanRequest = match body_of(&req) {
            Ok(b) => b,
            Err(r) => return *r,
        };
        let mut store = self.inner.store.lock().await;
        let record = plan_incident_as(
            &mut store,
            &body.incident_kind,
            body.strict,
            &principal,
            now_millis(),
        );
        let record = match record {
            Ok(r) => r,
            Err(e) => return error(store_status(&e), e),
        };
        if let Err(r) = self.persist(&store) {
            return *r;
        }
        json(StatusCode::OK, &record)
    }

    async fn get_plan(&self, req: Request) -> Response {
        if let Err(r) = self.authorize(&req, SCOPE_READ) {
            return *r;
        }
        let Some(id) = param(&req, "id") else {
            return error(StatusCode::BAD_REQUEST, "missing plan id");
        };
        let store = self.inner.store.lock().await;
        let records = records_for(&store, &id);
        if records.is_empty() {
            return error(StatusCode::NOT_FOUND, format!("no recorded plan {id}"));
        }
        json(
            StatusCode::OK,
            &serde_json::json!({
                "records": records,
                "grants": grants_for(&store, &id),
                "runs": runs_for(&store, &id),
            }),
        )
    }

    async fn approve(&self, req: Request) -> Response {
        let principal = match self.authorize(&req, SCOPE_APPROVE) {
            Ok(p) => p,
            Err(r) => return *r,
        };
        let Some(id) = param(&req, "id") else {
            return error(StatusCode::BAD_REQUEST, "missing plan id");
        };
        let body: ApproveRequest = match body_of(&req) {
            Ok(b) => b,
            Err(r) => return *r,
        };
        let mut store = self.inner.store.lock().await;
        let grant = match grant_approval(
            &mut store,
            &id,
            &body.action_type_id,
            &principal,
            now_millis(),
        ) {
            Ok(g) => g,
            Err(e) => return error(store_status(&e), e),
        };
        if let Err(r) = self.persist(&store) {
            return *r;
        }
        json(StatusCode::OK, &grant)
    }

    async fn start(&self, req: Request) -> Response {
        let principal = match self.authorize(&req, SCOPE_RUN) {
            Ok(p) => p,
            Err(r) => return *r,
        };
        let Some(id) = param(&req, "id") else {
            return error(StatusCode::BAD_REQUEST, "missing plan id");
        };
        let record = {
            let mut store = self.inner.store.lock().await;
            let Some(latest) = records_for(&store, &id).pop() else {
                return error(StatusCode::NOT_FOUND, format!("no recorded plan {id}"));
            };
            if let Some(missing) = latest
                .steps
                .iter()
                .find(|s| !self.inner.executor.handles(&s.action_type_id))
            {
                return error(
                    conflict(),
                    format!("no executor is configured for {}", missing.action_type_id),
                );
            }
            let started = start_run(&mut store, &id, &principal, now_millis());
            if let Err(r) = self.persist(&store) {
                return *r;
            }
            match started {
                Ok(r) => r,
                Err(e) => return error(exec_status(&e), e),
            }
        };
        let api = self.clone();
        let run_id = record.run_id.clone();
        tokio::spawn(async move { api.drive(&run_id).await });
        json(StatusCode::ACCEPTED, &record)
    }

    /// Walks a run to its end: lock, check the step and record intent; unlock, perform it;
    /// lock, record the result and write the effects. The store is never locked while an
    /// action is running.
    async fn drive(&self, run_id: &str) {
        loop {
            let next = {
                let mut store = self.inner.store.lock().await;
                let next = begin_step(&mut store, run_id, now_millis());
                if self.persist(&store).is_err() {
                    eprintln!("iotadb-server: could not persist run {run_id}; stopping it");
                    return;
                }
                next
            };
            let ctx = match next {
                Ok(Next::Step(ctx)) => ctx,
                Ok(Next::Done) | Err(_) => return,
            };
            let executor = self.inner.executor.clone();
            let result = tokio::task::spawn_blocking(move || executor.execute(&ctx))
                .await
                .unwrap_or_else(|e| Err(format!("the executor panicked: {e}")));
            let mut store = self.inner.store.lock().await;
            let after = finish_step(&mut store, run_id, result, now_millis());
            if self.persist(&store).is_err() {
                eprintln!("iotadb-server: could not persist run {run_id}; stopping it");
                return;
            }
            match after {
                Ok(r) if r.status == "running" => {}
                _ => return,
            }
        }
    }

    async fn get_run(&self, req: Request) -> Response {
        if let Err(r) = self.authorize(&req, SCOPE_READ) {
            return *r;
        }
        let Some(id) = param(&req, "id") else {
            return error(StatusCode::BAD_REQUEST, "missing run id");
        };
        let store = self.inner.store.lock().await;
        match run(&store, &id) {
            Some(r) => json(
                StatusCode::OK,
                &serde_json::json!({ "run": r, "steps": steps_of(&store, &id) }),
            ),
            None => error(StatusCode::NOT_FOUND, format!("no run {id}")),
        }
    }

    async fn abandon(&self, req: Request) -> Response {
        let principal = match self.authorize(&req, SCOPE_RUN) {
            Ok(p) => p,
            Err(r) => return *r,
        };
        let Some(id) = param(&req, "id") else {
            return error(StatusCode::BAD_REQUEST, "missing run id");
        };
        let body: AbandonRequest = match body_of(&req) {
            Ok(b) => b,
            Err(r) => return *r,
        };
        if body.reason.trim().is_empty() {
            return error(StatusCode::BAD_REQUEST, "a reason is required");
        }
        let mut store = self.inner.store.lock().await;
        let ended = abandon_run(&mut store, &id, &principal, &body.reason, now_millis());
        if let Err(r) = self.persist(&store) {
            return *r;
        }
        match ended {
            Ok(r) => json(StatusCode::OK, &r),
            Err(e) => error(exec_status(&e), e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    use iotadb::http_stack::Uri;
    use iotadb::ontology::{Entity, Property, PropertyValue};
    use kleis::CreateKeyMeta;
    use serde_json::{json, Value};

    use super::*;

    const TENANT: &str = "acme";
    const SVC: &str = "service:search_indexer";

    static DIRS: AtomicUsize = AtomicUsize::new(0);

    fn scratch_dir(label: &str) -> PathBuf {
        let n = DIRS.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "iotadb-plan-api-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[derive(Default)]
    struct Recorder {
        calls: StdMutex<Vec<StepContext>>,
        refuse: Option<&'static str>,
        fail_on: Option<&'static str>,
    }

    impl ActionExecutor for Recorder {
        fn handles(&self, id: &str) -> bool {
            self.refuse != Some(id)
        }
        fn execute(&self, ctx: &StepContext) -> Result<(), String> {
            self.calls.lock().unwrap().push(ctx.clone());
            if self.fail_on == Some(ctx.action_type_id.as_str()) {
                return Err("upstream refused".into());
            }
            Ok(())
        }
    }

    struct Rig {
        api: PlanApi,
        router: Router,
        keys: BTreeMap<&'static str, String>,
        recorder: Arc<Recorder>,
        dirs: Vec<PathBuf>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            for d in &self.dirs {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn rig_with(recorder: Recorder, persist: bool) -> Rig {
        let kdir = scratch_dir("kleis");
        let mut kleis = CredentialStore::open(&kdir).expect("kleis");
        let mut keys = BTreeMap::new();
        let mut mint = |label: &'static str, tenant: &str, owner: &str, scopes: &[&str]| {
            let meta = CreateKeyMeta {
                owner_sub: owner.into(),
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                ..CreateKeyMeta::default()
            };
            let k = kleis
                .create_with_meta(tenant, owner, label, None, 1, meta)
                .expect("key");
            keys.insert(label, k.key);
            k.id
        };
        mint(
            "planner",
            TENANT,
            "agent-planner",
            &[SCOPE_READ, SCOPE_WRITE],
        );
        mint("approver", TENANT, "oncall", &[SCOPE_READ, SCOPE_APPROVE]);
        mint("runner", TENANT, "runner", &[SCOPE_READ, SCOPE_RUN]);
        mint("reader", TENANT, "reader", &[SCOPE_READ]);
        mint(
            "stranger",
            "other-tenant",
            "x",
            &[SCOPE_READ, SCOPE_WRITE, SCOPE_APPROVE, SCOPE_RUN],
        );
        let revoked = mint("revoked", TENANT, "gone", &[SCOPE_READ]);
        kleis.revoke(TENANT, &revoked).expect("revoke");

        let mut store = Lorelake::default();
        store.put_row(
            "Service",
            SVC,
            &Entity {
                entity_id: SVC.into(),
                schema_id: "Service".into(),
                source_id: "test".into(),
                properties: vec![
                    Property::new("status", PropertyValue::Enum("degraded".into())),
                    Property::new(
                        "has_deployment",
                        PropertyValue::Enum("deploy:v2_4_1".into()),
                    ),
                ],
                confidence: 1.0,
                extracted_at: "2026-11-22T00:00:00Z".into(),
            },
        );
        let sdir = scratch_dir("store");
        let recorder = Arc::new(recorder);
        let api = PlanApi::new(
            store,
            persist.then(|| sdir.clone()),
            kleis,
            TENANT,
            recorder.clone(),
        );
        Rig {
            router: api.router(),
            api,
            keys,
            recorder,
            dirs: vec![kdir, sdir],
        }
    }

    fn rig() -> Rig {
        rig_with(Recorder::default(), true)
    }

    impl Rig {
        async fn call(
            &self,
            method: Method,
            path: &str,
            key: Option<&str>,
            body: Option<Value>,
        ) -> (u16, Value) {
            let uri: Uri = path.parse().expect("uri");
            let mut req = Request::new(method, uri);
            if let Some(k) = key {
                req = req.with_header(
                    "authorization",
                    iotadb::http_stack::header_value(format!("Bearer {k}").as_str()),
                );
            }
            if let Some(b) = body {
                req = req.with_body(b.to_string());
            }
            let resp = self.router.handle(req).await;
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await;
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        fn key(&self, label: &str) -> String {
            self.keys[label].clone()
        }

        /// Specs and goal for the incident, written through the API as the planner.
        async fn seed(&self) {
            let k = self.key("planner");
            let specs = [
                json!({"action_type_id": "action_throttle_egress",
                    "preconditions": [{"subject": SVC, "predicate": "status", "object": "degraded"}],
                    "adds": [{"subject": SVC, "predicate": "egress_rate", "object": "throttled_50pct"}],
                    "retracts": [], "approval": "Autonomous"}),
                json!({"action_type_id": "action_rollback_deployment",
                    "preconditions": [
                        {"subject": SVC, "predicate": "has_deployment", "object": "deploy:v2_4_1"},
                        {"subject": SVC, "predicate": "status", "object": "degraded"}],
                    "adds": [
                        {"subject": SVC, "predicate": "has_deployment", "object": "deploy:v2_4_0"},
                        {"subject": SVC, "predicate": "status", "object": "healthy"}],
                    "retracts": [
                        {"subject": SVC, "predicate": "has_deployment", "object": "deploy:v2_4_1"},
                        {"subject": SVC, "predicate": "status", "object": "degraded"}],
                    "approval": "Required"}),
            ];
            for s in specs {
                let (st, body) = self
                    .call(Method::POST, "/plan/v1/specs", Some(&k), Some(s))
                    .await;
                assert_eq!(st, 200, "{body}");
            }
            let goal = json!({"incident_kind": "HighLatencySpike", "goal": [
                {"subject": SVC, "predicate": "status", "object": "healthy"},
                {"subject": SVC, "predicate": "egress_rate", "object": "throttled_50pct"}]});
            let (st, body) = self
                .call(Method::POST, "/plan/v1/goals", Some(&k), Some(goal))
                .await;
            assert_eq!(st, 200, "{body}");
        }

        async fn plan(&self) -> String {
            let (st, rec) = self
                .call(
                    Method::POST,
                    "/plan/v1/plans",
                    Some(&self.key("planner")),
                    Some(json!({"incident_kind": "HighLatencySpike", "strict": false})),
                )
                .await;
            assert_eq!(st, 200, "{rec}");
            assert_eq!(rec["requested_by"], "acme:agent-planner");
            rec["plan_id"].as_str().expect("plan id").to_string()
        }

        async fn wait_for(&self, run_id: &str, want: &str) -> Value {
            for _ in 0..200 {
                let (st, body) = self
                    .call(
                        Method::GET,
                        &format!("/plan/v1/runs/{run_id}"),
                        Some(&self.key("reader")),
                        None,
                    )
                    .await;
                assert_eq!(st, 200, "{body}");
                if body["run"]["status"] == want {
                    return body;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("run never reached {want}");
        }
    }

    #[tokio::test]
    async fn no_key_a_bad_key_a_revoked_key_and_another_tenants_key_are_all_401() {
        let r = rig();
        for key in [
            None,
            Some("not-a-key".to_string()),
            Some(r.key("revoked")),
            Some(r.key("stranger")),
        ] {
            let (st, _) = r
                .call(Method::GET, "/plan/v1/specs", key.as_deref(), None)
                .await;
            assert_eq!(st, 401, "{key:?}");
        }
    }

    #[tokio::test]
    async fn a_valid_key_without_the_scope_is_403() {
        let r = rig();
        let reader = r.key("reader");
        let (st, _) = r
            .call(
                Method::POST,
                "/plan/v1/plans",
                Some(&reader),
                Some(json!({"incident_kind": "x"})),
            )
            .await;
        assert_eq!(st, 403);
        let (st, _) = r
            .call(
                Method::POST,
                "/plan/v1/plans/p/approve",
                Some(&reader),
                Some(json!({"action_type_id": "a"})),
            )
            .await;
        assert_eq!(st, 403);
        let (st, _) = r
            .call(Method::POST, "/plan/v1/plans/p/run", Some(&reader), None)
            .await;
        assert_eq!(st, 403);
        let (st, _) = r
            .call(
                Method::GET,
                "/plan/v1/specs",
                Some(&r.key("approver")),
                None,
            )
            .await;
        assert_eq!(st, 200, "approver also holds plan:read");
    }

    #[tokio::test]
    async fn plan_approve_run_end_to_end_with_effects_written_back() {
        let r = rig();
        r.seed().await;
        let plan_id = r.plan().await;

        // Throttle is autonomous, so it has no pending approval to grant.
        let (st, _) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/approve"),
                Some(&r.key("approver")),
                Some(json!({"action_type_id": "action_throttle_egress"})),
            )
            .await;
        assert_eq!(st, 409, "throttle needs no approval, so it is not pending");

        // Not approved yet: the run is refused and nothing executes.
        let (st, body) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/run"),
                Some(&r.key("runner")),
                None,
            )
            .await;
        assert_eq!(st, 409, "{body}");
        assert!(r.recorder.calls.lock().unwrap().is_empty());

        let (st, grant) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/approve"),
                Some(&r.key("approver")),
                Some(json!({"action_type_id": "action_rollback_deployment"})),
            )
            .await;
        assert_eq!(st, 200, "{grant}");
        assert_eq!(
            grant["approver"], "acme:oncall",
            "the approver comes from the key"
        );

        let (st, started) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/run"),
                Some(&r.key("runner")),
                None,
            )
            .await;
        assert_eq!(st, 202, "{started}");
        let run_id = started["run_id"].as_str().unwrap().to_string();
        let done = r.wait_for(&run_id, "succeeded").await;
        assert_eq!(done["run"]["principal"], "acme:runner");
        assert_eq!(done["steps"].as_array().unwrap().len(), 2);

        let calls = r.recorder.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].idempotency_key, format!("{run_id}#0"));
        assert!(calls.iter().all(|c| c.principal == "acme:runner"));

        // The plan is spent: the same id cannot run again.
        let (st, _) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/run"),
                Some(&r.key("runner")),
                None,
            )
            .await;
        assert_eq!(st, 409);
        assert_eq!(r.recorder.calls.lock().unwrap().len(), 2);

        // And the goal now holds: planning again needs no steps.
        let (st, again) = r
            .call(
                Method::POST,
                "/plan/v1/plans",
                Some(&r.key("planner")),
                Some(json!({"incident_kind": "HighLatencySpike", "strict": false})),
            )
            .await;
        assert_eq!(st, 200);
        assert_eq!(again["steps"].as_array().unwrap().len(), 0, "{again}");
    }

    #[tokio::test]
    async fn the_requester_cannot_approve_even_with_the_scope() {
        let r = rig();
        // Give the planner's principal the approve scope through a second key of the same owner.
        let nk = {
            let mut k = r.api.inner.kleis.lock().unwrap();
            let meta = CreateKeyMeta {
                owner_sub: "agent-planner".into(),
                scopes: vec![SCOPE_APPROVE.into()],
                ..CreateKeyMeta::default()
            };
            k.create_with_meta(TENANT, "agent-planner", "self", None, 1, meta)
                .unwrap()
        };
        {
            r.seed().await;
            let plan_id = r.plan().await;
            let (st, body) = r
                .call(
                    Method::POST,
                    &format!("/plan/v1/plans/{plan_id}/approve"),
                    Some(&nk.key),
                    Some(json!({"action_type_id": "action_rollback_deployment"})),
                )
                .await;
            assert_eq!(st, 403, "{body}");
        }
    }

    #[tokio::test]
    async fn a_failing_executor_fails_the_run_and_writes_no_effects() {
        let r = rig_with(
            Recorder {
                fail_on: Some("action_rollback_deployment"),
                ..Recorder::default()
            },
            true,
        );
        r.seed().await;
        let plan_id = r.plan().await;
        r.call(
            Method::POST,
            &format!("/plan/v1/plans/{plan_id}/approve"),
            Some(&r.key("approver")),
            Some(json!({"action_type_id": "action_rollback_deployment"})),
        )
        .await;
        let (_, started) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/run"),
                Some(&r.key("runner")),
                None,
            )
            .await;
        let run_id = started["run_id"].as_str().unwrap().to_string();
        let done = r.wait_for(&run_id, "failed").await;
        assert_eq!(done["run"]["detail"], "upstream refused");
        let store = r.api.inner.store.lock().await;
        let svc = store.get_row::<Entity>("Service", SVC).unwrap();
        let has = |n: &str, v: &str| {
            svc.properties
                .iter()
                .any(|p| p.name == n && p.value == PropertyValue::Enum(v.into()))
        };
        assert!(
            has("status", "degraded"),
            "the failed step's effects were not written"
        );
    }

    #[tokio::test]
    async fn a_run_is_refused_up_front_when_an_action_has_no_executor() {
        let r = rig_with(
            Recorder {
                refuse: Some("action_rollback_deployment"),
                ..Recorder::default()
            },
            true,
        );
        r.seed().await;
        let plan_id = r.plan().await;
        r.call(
            Method::POST,
            &format!("/plan/v1/plans/{plan_id}/approve"),
            Some(&r.key("approver")),
            Some(json!({"action_type_id": "action_rollback_deployment"})),
        )
        .await;
        let (st, body) = r
            .call(
                Method::POST,
                &format!("/plan/v1/plans/{plan_id}/run"),
                Some(&r.key("runner")),
                None,
            )
            .await;
        assert_eq!(st, 409, "{body}");
        assert!(r.recorder.calls.lock().unwrap().is_empty(), "no step ran");
    }

    #[tokio::test]
    async fn every_change_is_sealed_and_survives_a_reload() {
        let r = rig();
        r.seed().await;
        let plan_id = r.plan().await;
        let dir = r.dirs[1].clone();
        let reloaded = iotadb::open(64, 256, 4096, &dir).expect("reload");
        assert_eq!(action_specs(&reloaded).len(), 2);
        assert_eq!(records_for(&reloaded, &plan_id).len(), 1);
    }

    #[tokio::test]
    async fn malformed_bodies_and_unknown_ids_are_client_errors() {
        let r = rig();
        let k = r.key("planner");
        let (st, _) = r
            .call(
                Method::POST,
                "/plan/v1/specs",
                Some(&k),
                Some(json!({"nope": 1})),
            )
            .await;
        assert_eq!(st, 400);
        let (st, _) = r
            .call(
                Method::POST,
                "/plan/v1/plans",
                Some(&k),
                Some(json!({"incident_kind": "Unknown"})),
            )
            .await;
        assert_eq!(st, 422);
        let (st, _) = r
            .call(
                Method::GET,
                "/plan/v1/plans/missing",
                Some(&r.key("reader")),
                None,
            )
            .await;
        assert_eq!(st, 404);
        let (st, _) = r
            .call(
                Method::GET,
                "/plan/v1/runs/missing",
                Some(&r.key("reader")),
                None,
            )
            .await;
        assert_eq!(st, 404);
    }

    #[tokio::test]
    async fn the_http_executor_posts_the_step_with_its_key_and_token_and_treats_non_2xx_as_failure()
    {
        use std::sync::Arc as A;
        let seen: A<StdMutex<Vec<(String, String, Value)>>> = A::new(StdMutex::new(Vec::new()));
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let s2 = seen.clone();
        let router = Router::new()
            .route(Method::POST, "/ok", {
                let s = s2.clone();
                move |req| {
                    let s = s.clone();
                    async move {
                        let h = |n: &str| {
                            req.headers()
                                .get(n)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string()
                        };
                        s.lock().unwrap().push((
                            h("idempotency-key"),
                            h("authorization"),
                            serde_json::from_slice(req.body()).unwrap_or(Value::Null),
                        ));
                        Response::new(StatusCode::OK, b"{}".to_vec())
                    }
                }
            })
            .route(Method::POST, "/no", |_req| async {
                Response::new(StatusCode::INTERNAL_SERVER_ERROR, b"x".to_vec())
            });
        tokio::spawn(async move {
            let _ = iotadb::http_stack::serve(("127.0.0.1", port), router).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        let dir = scratch_dir("exec");
        let file = dir.join("executors.json");
        std::env::set_var("IOTADB_TEST_STEP_TOKEN", "s3cret");
        std::fs::write(
            &file,
            json!({
                "a_ok": {"url": format!("http://127.0.0.1:{port}/ok"), "token_env": "IOTADB_TEST_STEP_TOKEN"},
                "a_no": {"url": format!("http://127.0.0.1:{port}/no")},
                "a_dead": {"url": "http://127.0.0.1:1/never"}
            })
            .to_string(),
        )
        .unwrap();
        let ex = HttpExecutor::load(
            &file,
            Duration::from_secs(5),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let ex = A::new(ex);
        let ctx = |a: &str| StepContext {
            plan_id: "p".into(),
            run_id: "r".into(),
            step_index: 3,
            action_type_id: a.into(),
            principal: "acme:runner".into(),
            idempotency_key: "r#3".into(),
        };
        assert!(ex.handles("a_ok") && !ex.handles("other"));
        let run = |a: &'static str| {
            let ex = ex.clone();
            let c = ctx(a);
            async move {
                tokio::task::spawn_blocking(move || ex.execute(&c))
                    .await
                    .unwrap()
            }
        };
        assert_eq!(run("a_ok").await, Ok(()));
        let err = run("a_no").await.unwrap_err();
        assert!(err.contains("500"), "{err}");
        assert!(run("a_dead").await.unwrap_err().contains("transport"));
        assert!(run("other").await.is_err());
        let got = seen.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "r#3");
        assert_eq!(got[0].1, "Bearer s3cret");
        assert_eq!(got[0].2["step_index"], 3);
        assert_eq!(got[0].2["principal"], "acme:runner");
    }

    #[test]
    fn a_non_http_target_or_a_missing_token_variable_is_refused_at_load() {
        let dir = scratch_dir("exec-bad");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let load = |body: Value| {
            let f = dir.join("e.json");
            std::fs::write(&f, body.to_string()).unwrap();
            HttpExecutor::load(&f, Duration::from_secs(1), rt.handle().clone()).err()
        };
        assert!(load(json!({"a": {"url": "file:///etc/passwd"}}))
            .unwrap()
            .contains("http"));
        assert!(
            load(json!({"a": {"url": "http://x", "token_env": "IOTADB_TEST_UNSET_VAR"}}))
                .unwrap()
                .contains("not set")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
