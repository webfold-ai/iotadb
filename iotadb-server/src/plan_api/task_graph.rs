//! HTTP and stateless MCP share one scope check, one principal mapping and one
//! Telos coordinator. This module holds no task state or eligibility rules.
use super::{body_of, conflict, error, json, param, PlanApi, SCOPE_READ, SCOPE_WRITE};
use conduit_mcp::{CallError, Describe, Routed, ServerInfo, Tool, ToolResult};
use iotadb::http_stack::{Request, Response, StatusCode};
use kleis::KeyMeta;
use serde_json::{json, Value};
use telos_harness::workspace::{
    plan_graph::{PlanCommand, TaskView},
    Actor, Coordinator, Scope,
};

#[derive(Clone, Copy)]
enum Operation {
    Create,
    Decompose,
    Status,
    Claim,
    Complete,
}

const OPERATIONS: [Operation; 5] = [
    Operation::Create,
    Operation::Decompose,
    Operation::Status,
    Operation::Claim,
    Operation::Complete,
];

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Decompose => "decompose",
            Self::Status => "status",
            Self::Claim => "claim",
            Self::Complete => "complete",
        }
    }
    fn named(name: &str) -> Option<Self> {
        OPERATIONS.into_iter().find(|op| op.name() == name)
    }
    fn allowed(self, key: &KeyMeta) -> bool {
        let need = if matches!(self, Self::Status) {
            SCOPE_READ
        } else {
            SCOPE_WRITE
        };
        key.scopes.iter().any(|s| s == need)
    }
    fn command(self, mut args: Value) -> Result<PlanCommand, CallError> {
        let obj = args
            .as_object_mut()
            .ok_or_else(|| CallError::InvalidArguments("expected an object".into()))?;
        let tag = if matches!(self, Self::Status) {
            "get"
        } else {
            self.name()
        };
        if obj.insert("action".into(), Value::from(tag)).is_some() {
            return Err(CallError::InvalidArguments(
                "action is set by the operation".into(),
            ));
        }
        serde_json::from_value(args).map_err(|e| CallError::InvalidArguments(e.to_string()))
    }
    fn tool(self) -> Tool {
        let spec = json!({"type":"object","required":["id","title"],"additionalProperties":false,
            "properties":{"id":{"type":"string"},"title":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}}}});
        let (description, required, properties) = match self {
            Self::Create => ("Create a root task.", vec!["task"], json!({"task":spec})),
            Self::Decompose => (
                "Add children atomically under a task.",
                vec!["parent", "children"],
                json!({"parent":{"type":"string"},"children":{"type":"array","items":spec}}),
            ),
            Self::Status => (
                "Read effective blockers and the current owner.",
                vec!["id"],
                json!({"id":{"type":"string"}}),
            ),
            Self::Claim => (
                "Claim a ready task as the authenticated principal.",
                vec!["id"],
                json!({"id":{"type":"string"}}),
            ),
            Self::Complete => (
                "Complete a task owned by the authenticated principal.",
                vec!["id"],
                json!({"id":{"type":"string"}}),
            ),
        };
        Tool::new(
            format!("plan_task_{}", self.name()),
            description,
            json!({"type":"object","required":required,"properties":properties,"additionalProperties":false}),
        )
    }
}

struct Catalog<'a>(&'a KeyMeta);
impl Describe for Catalog<'_> {
    fn info(&self) -> ServerInfo {
        ServerInfo::new("iotadb-plan", env!("CARGO_PKG_VERSION"))
    }
    fn tools(&self) -> Vec<Tool> {
        OPERATIONS
            .into_iter()
            .filter(|op| op.allowed(self.0))
            .map(Operation::tool)
            .collect()
    }
}

struct Failure(StatusCode, String);

impl Failure {
    fn storage() -> Self {
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plan storage unavailable".into(),
        )
    }
    fn native(e: telos_harness::workspace::Error) -> Self {
        let detail = e.0;
        let code = match detail.as_str() {
            "only the claimant may complete this task" => StatusCode::FORBIDDEN,
            "task is complete"
            | "task is already claimed"
            | "task id has a different definition"
            | "parent is completed or belongs to another actor" => conflict(),
            "empty decomposition"
            | "tasks require distinct nonempty ids and nonempty titles"
            | "cycle in task dependencies" => StatusCode::BAD_REQUEST,
            d if d.starts_with("unknown task ") => StatusCode::NOT_FOUND,
            d if d.starts_with("unfinished dependencies: ") => conflict(),
            _ => return Self::storage(),
        };
        Self(code, detail)
    }
}

impl PlanApi {
    async fn run_task(&self, key: KeyMeta, command: PlanCommand) -> Result<Vec<TaskView>, Failure> {
        let dir = self
            .inner
            .dir
            .as_ref()
            .ok_or_else(|| {
                Failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "durable plan directory required".into(),
                )
            })?
            .join("task-graphs");
        let principal = if key.owner_sub.is_empty() {
            format!("key:{}", key.id)
        } else {
            format!("subject:{}", key.owner_sub)
        };
        let scope = Scope {
            tenant: key.tenant,
            repo: "plan/v1/tasks".into(),
        };
        let actor = Actor {
            task: "plan/v1/tasks".into(),
            agent: principal,
        };
        tokio::task::spawn_blocking(move || {
            Coordinator::new(dir, scope)?.plan_tasks(&actor, command)
        })
        .await
        .map_err(|_| Failure::storage())?
        .map_err(Failure::native)
    }
    pub(super) async fn task_http(&self, req: Request) -> Response {
        let key = match self.verified_key(&req) {
            Ok(k) => k,
            Err(r) => return *r,
        };
        let Some(op) = param(&req, "operation")
            .as_deref()
            .and_then(Operation::named)
        else {
            return error(StatusCode::NOT_FOUND, "unknown task operation");
        };
        if !op.allowed(&key) {
            return error(StatusCode::FORBIDDEN, "missing plan scope");
        }
        let args = match body_of(&req) {
            Ok(v) => v,
            Err(r) => return *r,
        };
        let cmd = match op.command(args) {
            Ok(c) => c,
            Err(_) => return error(StatusCode::BAD_REQUEST, "invalid task arguments"),
        };
        match self.run_task(key, cmd).await {
            Ok(tasks) => json(StatusCode::OK, &json!({"tasks":tasks})),
            Err(Failure(code, msg)) => error(code, msg),
        }
    }

    pub(super) async fn task_mcp(&self, req: Request) -> Response {
        let key = match self.verified_key(&req) {
            Ok(k) => k,
            Err(r) => return *r,
        };
        if !OPERATIONS.iter().any(|op| op.allowed(&key)) {
            return error(StatusCode::FORBIDDEN, "missing plan scope");
        }
        let rpc = match body_of(&req) {
            Ok(v) => v,
            Err(r) => return *r,
        };
        match conduit_mcp::route_value(&Catalog(&key), &rpc) {
            Routed::Reply(reply) => json(StatusCode::OK, &reply),
            Routed::Silent => Response::new(StatusCode::ACCEPTED, Vec::<u8>::new()),
            Routed::Call {
                id,
                name,
                arguments,
            } => {
                let op = name.strip_prefix("plan_task_").and_then(Operation::named);
                let outcome = match op {
                    None => Err(CallError::UnknownTool(name)),
                    Some(op) if !op.allowed(&key) => {
                        return error(StatusCode::FORBIDDEN, "missing plan scope")
                    }
                    Some(op) => match op.command(arguments) {
                        Err(err) => Err(err),
                        Ok(cmd) => match self.run_task(key, cmd).await {
                            Ok(tasks) => {
                                let v = json!({"tasks":tasks});
                                Ok(ToolResult::text(v.to_string()).with_structured(v))
                            }
                            Err(Failure(code, msg)) => Ok(ToolResult::error(msg)
                                .with_structured(json!({"status":code.as_u16()}))),
                        },
                    },
                };
                json(StatusCode::OK, &conduit_mcp::call_response(id, outcome))
            }
        }
    }
}
