use axum::{extract::Request, middleware::Next, response::Response};
use opentelemetry_http::HeaderExtractor;
use tracing::Instrument;

pub async fn trace_context_middleware(request: Request, next: Next) -> Response {
    let span = drua_tracing_utils::request_span(&HeaderExtractor(request.headers()));
    next.run(request).instrument(span).await
}
