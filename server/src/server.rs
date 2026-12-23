use std::convert::Infallible;

use axum::{extract::Request, middleware::Next, response::Response};
use opentelemetry_http::HeaderExtractor;
use tower_sessions::{cookie::SameSite, SessionManagerLayer};
use tracing::{instrument, Instrument};

use drua_core::audit::primitives::{InteractionOutcome, InteractionType};
use drua_core::audit::Audit;
use drua_core::auth::AuthSubject;
use drua_core::primitives::ProjectId;

use crate::AppState;

/// Connects ingress → server spans by extracting W3C traceparent.
async fn trace_context_middleware(request: Request, next: Next) -> Response {
    let span = drua_tracing_utils::request_span(&HeaderExtractor(request.headers()));
    next.run(request).instrument(span).await
}

/// Records an audit entry for every mutating HTTP request. Seeds an
/// [`EventContext`] propagated via [`WithEventContext`] so downstream
/// handlers can enrich it; persists fire-and-forget on response.
#[instrument(name = "web.audit.middleware", skip_all)]
async fn audit_middleware(request: Request, next: Next) -> Response {
    use axum::http::Method;
    use es_entity::context::{EventContext, WithEventContext};

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let is_git_proxy = path.starts_with("/git/");
    // Git-proxy GETs (`info/refs`) are policy decisions worth auditing
    // — keep the middleware-managed EventContext + persistence on
    // them. Other read-only HTTP paths skip audit by design.
    if !is_git_proxy
        && (method == Method::GET || method == Method::HEAD || method == Method::OPTIONS)
    {
        return next.run(request).await;
    }
    // MCP gateway spawns its own tokio tasks so the EventContext does
    // not propagate. The gateway handles audit internally.
    // Use exact match — `/mcp-creds/…` routes must NOT be skipped.
    if path == "/mcp" || path.starts_with("/mcp/") {
        return next.run(request).await;
    }

    let auth = request.extensions().get::<AuthSubject>().cloned();
    let app_state = request.extensions().get::<AppState>().cloned();

    // The `!Send` EventContext must not live across an `.await`.
    let seed_data = {
        let ctx = EventContext::current();
        ctx.data()
    };

    async {
        Audit::record_interaction_type(InteractionType::ApiCall);
        Audit::record_entrypoint(format!("api: {} {}", method, path));
        Audit::record_metadata(serde_json::json!({ "method": method.as_str(), "path": path }));
        if let Some(ref auth) = auth {
            Audit::record_subject(auth);
        }
        if let Some(project_id) = extract_project_id_from_path(&path) {
            Audit::record_project_id(project_id);
        }

        let start = std::time::Instant::now();
        let response = next.run(request).await;
        Audit::record_duration(start);

        // Don't overwrite a more specific outcome already recorded by a handler.
        let status = response.status();
        let fallback = if status.is_success() || status.is_redirection() {
            InteractionOutcome::Success
        } else if status == axum::http::StatusCode::UNAUTHORIZED
            || status == axum::http::StatusCode::FORBIDDEN
        {
            InteractionOutcome::Error {
                message: "unauthorized".to_string(),
            }
        } else {
            InteractionOutcome::Error {
                message: status.to_string(),
            }
        };
        Audit::record_outcome_if_unset(fallback);

        if let Some(state) = app_state {
            state.app.audit().record_from_context();
        }

        response
    }
    .with_event_context(seed_data)
    .await
}

pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub secure_cookies: bool,
}

/// `mcp_service` is the pre-built MCP gateway service (from
/// [`McpGateway::service`]); it is mounted at `/mcp`.
pub fn build_app<M>(config: &ServerConfig, app_state: AppState, mcp_service: M) -> axum::Router
where
    M: tower_service::Service<axum::extract::Request, Error = Infallible>
        + Clone
        + Send
        + Sync
        + 'static,
    M::Response: axum::response::IntoResponse,
    M::Future: Send + 'static,
{
    let session_layer = SessionManagerLayer::new(app_state.session_store.clone())
        .with_same_site(SameSite::Lax)
        .with_secure(config.secure_cookies);

    let router = crate::router()
        .nest_service("/mcp", mcp_service)
        .with_state(app_state.clone());
    with_request_middleware(router)
        .layer(axum::Extension(app_state))
        .layer(session_layer)
}

fn with_request_middleware(router: axum::Router) -> axum::Router {
    router
        .layer(axum::middleware::from_fn(audit_middleware))
        .layer(axum::middleware::from_fn(crate::auth::auth_middleware))
        // Axum runs the outermost layer first. Auth already starts its own span.
        .layer(axum::middleware::from_fn(trace_context_middleware))
}

/// Matches `/projects/{uuid}/…` or `/api/v1/projects/{uuid}/…`.
fn extract_project_id_from_path(path: &str) -> Option<ProjectId> {
    let segments: Vec<&str> = path.split('/').collect();
    segments
        .iter()
        .position(|s| *s == "projects")
        .and_then(|i| segments.get(i + 1))
        .and_then(|s| s.parse::<uuid::Uuid>().ok())
        .map(ProjectId::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};
    use tower::ServiceExt;

    #[tokio::test]
    async fn missing_or_invalid_traceparent_keeps_auth_as_a_local_root() {
        let (_guard, exporter) = drua_tracing_utils::test_tracer();
        let app = with_request_middleware(Router::new().route("/", get(|| async {})));
        for builder in [
            Request::get("/"),
            Request::get("/").header("traceparent", "invalid"),
        ] {
            let req = builder.body(Body::empty()).unwrap();
            let response = app.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
        }
        let spans = exporter.get_finished_spans().unwrap();
        let auth: Vec<_> = spans
            .iter()
            .filter(|s| s.name == "web.auth.middleware")
            .collect();
        assert_eq!(auth.len(), 2);
        assert_ne!(
            auth[0].span_context.trace_id(),
            auth[1].span_context.trace_id()
        );
        assert!(auth
            .iter()
            .all(|s| s.parent_span_id == opentelemetry::trace::SpanId::INVALID));
    }

    #[tokio::test]
    async fn auth_continues_the_incoming_trace() {
        let (_guard, exporter) = drua_tracing_utils::test_tracer();
        let app = with_request_middleware(Router::new().route("/", get(|| async {})));
        let req = Request::builder()
            .uri("/")
            .header(
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let spans = exporter.get_finished_spans().unwrap();
        let auth = spans
            .iter()
            .find(|s| s.name == "web.auth.middleware")
            .unwrap();
        assert_eq!(
            auth.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
    }
}
