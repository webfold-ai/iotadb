//! Operating roles constrain HTTP routes and disable non-HTTP faces outside `all`.
use iotadb::http_stack::{BoxHandler, Method, Request, Response, StatusCode};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeRole {
    All,
    Ingest,
    Query,
    Coordinator,
    S3Gateway,
}
impl NodeRole {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "all" => Ok(Self::All),
            "ingest" => Ok(Self::Ingest),
            "query" => Ok(Self::Query),
            "coordinator" => Ok(Self::Coordinator),
            "s3-gateway" => Ok(Self::S3Gateway),
            _ => Err("IOTADB_NODE_ROLE must be all|ingest|query|coordinator|s3-gateway"),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Ingest => "ingest",
            Self::Query => "query",
            Self::Coordinator => "coordinator",
            Self::S3Gateway => "s3-gateway",
        }
    }
    pub fn allows(self, method: Method, path: &str) -> bool {
        if method == Method::GET && matches!(path, "/metrics" | "/version" | "/readyz") {
            return true;
        }
        let search =
            path == "/lake/search" || (path.starts_with("/lake/") && path.ends_with("/search"));
        match self {
            Self::All => true,
            Self::Query | Self::Coordinator => {
                (search && matches!(method, Method::GET | Method::POST))
                    || (path == "/lake/reload" && method == Method::POST)
                    || (method == Method::GET
                        && (matches!(path, "/lake/stats" | "/lake/domains" | "/lake/pages")
                            || (path.starts_with("/lake/")
                                && (path.ends_with("/stats") || path.ends_with("/catalog")))
                            || path.starts_with("/ontology/v1/")))
                    || (method == Method::POST
                        && (path == "/lake/transform" || path.starts_with("/ontology/v1/")))
            }
            Self::S3Gateway => path == "/s3" || path.starts_with("/s3/"),
            Self::Ingest => {
                !path.starts_with("/lake/") && !matches!(method, Method::GET | Method::HEAD)
            }
        }
    }
}
pub fn gate(role: NodeRole) -> impl Fn(BoxHandler) -> BoxHandler + Send + Sync + 'static {
    move |inner| {
        Arc::new(move |req: Request| {
            let path = req.uri().path_and_query().split('?').next().unwrap_or("");
            if role.allows(req.method().clone(), path) {
                inner(req)
            } else {
                Box::pin(async {
                    Response::new(
                        StatusCode::NOT_FOUND,
                        b"route disabled for node role".to_vec(),
                    )
                })
            }
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn role_matrix_and_invalid_config() {
        assert!(NodeRole::parse("invalid").is_err());
        for name in ["all", "ingest", "query", "coordinator", "s3-gateway"] {
            assert!(NodeRole::parse(name).is_ok());
        }
        for role in [NodeRole::Query, NodeRole::Coordinator] {
            assert!(role.allows(Method::POST, "/lake/crawl_shard/search"));
            assert!(role.allows(Method::POST, "/lake/reload"));
            assert!(!role.allows(Method::PUT, "/s3/bucket/key"));
            assert!(!role.allows(Method::POST, "/rel/edge"));
        }
        assert!(NodeRole::S3Gateway.allows(Method::PUT, "/s3/b/k"));
        assert!(!NodeRole::S3Gateway.allows(Method::GET, "/lake/search"));
        assert!(NodeRole::Ingest.allows(Method::POST, "/posting/index"));
        assert!(!NodeRole::Ingest.allows(Method::POST, "/lake/search"));
        assert!(NodeRole::All.allows(Method::GET, "/anything"));
    }
}
