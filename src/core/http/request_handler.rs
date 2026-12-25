use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::{Arc, PoisonError};

use anyhow::Result;
use bytes::Bytes;
use futures_util::TryFutureExt;
use gqlrs::ServerError;
use http::header::{self, CONTENT_TYPE, HeaderValue};
use http::request::Parts;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use opentelemetry::trace::SpanKind;
use opentelemetry_semantic_conventions::trace::{
    HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE,
};
use prometheus::{Encoder, ProtobufEncoder, TEXT_FORMAT, TextEncoder};
use serde::de::DeserializeOwned;
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use super::request_context::RequestContext;
use super::telemetry::RequestCounter;
use super::{GQLFORGE_HTTP_ORIGIN, GQLFORGE_HTTPS_ORIGIN, showcase, telemetry};
use crate::core::app_context::AppContext;
use crate::core::blueprint::telemetry::TelemetryExporter;
use crate::core::config::{PrometheusExporter, PrometheusFormat};
use crate::core::gqlrs_hyper::{GraphQLRequestLike, GraphQLResponse};
use crate::core::ir::Error;
use crate::core::jit::JITExecutor;

pub const API_URL_PREFIX: &str = "/api";

fn prometheus_metrics(prometheus_exporter: &PrometheusExporter) -> Result<Response<Full<Bytes>>> {
    let metric_families = prometheus::default_registry().gather();
    let mut buffer = vec![];

    match prometheus_exporter.format {
        PrometheusFormat::Text => TextEncoder::new().encode(&metric_families, &mut buffer)?,
        PrometheusFormat::Protobuf => {
            ProtobufEncoder::new().encode(&metric_families, &mut buffer)?;
        }
    }

    let content_type = match prometheus_exporter.format {
        PrometheusFormat::Text => TEXT_FORMAT,
        PrometheusFormat::Protobuf => prometheus::PROTOBUF_FORMAT,
    };

    Ok(Response::builder()
        .status(200)
        .header(CONTENT_TYPE, content_type)
        .body(Full::new(Bytes::from(buffer)))?)
}

fn not_found() -> Result<Response<Full<Bytes>>> {
    Ok(Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Full::default())?)
}

fn create_request_context(req: &Request<Full<Bytes>>, app_ctx: &AppContext) -> RequestContext {
    let allowed_headers =
        create_allowed_headers(req.headers(), &app_ctx.blueprint.upstream.allowed_headers);
    RequestContext::from(app_ctx).allowed_headers(allowed_headers)
}

pub fn update_response_headers(
    resp: &mut Response<Full<Bytes>>,
    req_ctx: &RequestContext,
    app_ctx: &AppContext,
) {
    if !app_ctx.blueprint.server.response_headers.is_empty() {
        // Add static response headers
        resp.headers_mut()
            .extend(app_ctx.blueprint.server.response_headers.clone());
    }

    // Insert Cookie Headers
    if let Some(ref cookie_headers) = req_ctx.cookie_headers {
        let cookie_headers = cookie_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        resp.headers_mut().extend(cookie_headers.deref().clone());
    }

    // Insert Experimental Headers
    req_ctx.extend_x_headers(resp.headers_mut());
}

#[tracing::instrument(skip_all, fields(otel.name = "graphQL", otel.kind = ?SpanKind::Server))]
pub async fn graphql_request<T: DeserializeOwned + GraphQLRequestLike>(
    req: Request<Full<Bytes>>,
    app_ctx: &Arc<AppContext>,
    req_counter: &mut RequestCounter,
) -> Result<Response<Full<Bytes>>> {
    req_counter.set_http_route("/graphql");
    let req_ctx = Arc::new(create_request_context(&req, app_ctx));
    let (req, body) = req.into_parts();
    let bytes = body.collect().await?.to_bytes();
    let bytes = if req.headers.get("content-type")
        == Some(&HeaderValue::from_str("application/graphql")?)
    {
        let decoded_str = String::from_utf8_lossy(&bytes).clone();
        let enriched_str = if decoded_str.contains('\\') {
            format!(r#"{{"query": {decoded_str} }}"#)
        } else {
            format!(r#"{{"query": {decoded_str:?} }}"#)
        };
        Bytes::from(enriched_str)
    } else {
        bytes
    };
    let graphql_request = serde_json::from_slice::<T>(&bytes);
    match graphql_request {
        Ok(request) => {
            let resp = execute_query(app_ctx, &req_ctx, request, req).await?;
            Ok(resp)
        }
        Err(err) => {
            tracing::error!(error.type = "invalid_request", "Failed to parse request");

            let mut response = gqlrs::Response::default();
            let server_error = ServerError::new(format!("Unexpected GraphQL Request: {err}"), None);
            response.errors = vec![server_error];

            Ok(GraphQLResponse::from(response).into_response()?)
        }
    }
}

async fn execute_query<T: DeserializeOwned + GraphQLRequestLike>(
    app_ctx: &Arc<AppContext>,
    req_ctx: &Arc<RequestContext>,
    request: T,
    req: Parts,
) -> anyhow::Result<Response<Full<Bytes>>> {
    let operation_id = request.operation_id(&req.headers);
    let exec = JITExecutor::new(app_ctx.clone(), req_ctx.clone(), operation_id);
    let mut response = request
        .execute_with_jit(exec)
        .await
        .set_cache_control(
            app_ctx.blueprint.server.enable_cache_control_header,
            req_ctx.get_min_max_age().unwrap_or(0),
            req_ctx.is_cache_public().unwrap_or(true),
        )
        .into_response()?;

    update_response_headers(&mut response, req_ctx, app_ctx);
    Ok(response)
}

fn create_allowed_headers(headers: &HeaderMap, allowed: &BTreeSet<String>) -> HeaderMap {
    let mut new_headers = HeaderMap::with_capacity(allowed.len());
    for (k, v) in headers {
        if allowed
            .iter()
            .any(|allowed_key| allowed_key.eq_ignore_ascii_case(k.as_str()))
        {
            new_headers.insert(k, v.clone());
        }
    }
    new_headers
}

async fn handle_origin_gqlforge<T: DeserializeOwned + GraphQLRequestLike>(
    req: Request<Full<Bytes>>,
    app_ctx: Arc<AppContext>,
    request_counter: &mut RequestCounter,
) -> Result<Response<Full<Bytes>>> {
    let method = req.method();
    if method == Method::OPTIONS {
        let mut res = Response::new(Full::default());
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("https://gqlforge.pages.dev"),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("*"),
        );
        Ok(res)
    } else {
        let mut res = handle_request_inner::<T>(req, app_ctx, request_counter).await?;
        res.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("https://gqlforge.pages.dev"),
        );

        Ok(res)
    }
}

async fn handle_request_with_cors<T: DeserializeOwned + GraphQLRequestLike>(
    req: Request<Full<Bytes>>,
    app_ctx: Arc<AppContext>,
    request_counter: &mut RequestCounter,
) -> Result<Response<Full<Bytes>>> {
    // Safe to call `.unwrap()` because this method will only be called when
    // `cors` is `Some`
    #[expect(clippy::unwrap_used, reason = "called only when cors is Some")]
    let cors = app_ctx.blueprint.server.cors.as_ref().unwrap();
    let (parts, body) = req.into_parts();
    let origin = parts.headers.get(&header::ORIGIN);

    let mut headers = HeaderMap::new();

    // These headers are applied to both preflight and subsequent regular CORS
    // requests: https://fetch.spec.whatwg.org/#http-responses

    headers.extend(cors.allow_origin_to_header(origin));
    headers.extend(cors.allow_credentials_to_header());
    headers.extend(cors.allow_private_network_to_header(&parts));
    headers.extend(cors.vary_to_header());

    // Return results immediately upon preflight request
    if parts.method == Method::OPTIONS {
        // These headers are applied only to preflight requests
        headers.extend(cors.allow_methods_to_header());
        headers.extend(cors.allow_headers_to_header());
        headers.extend(cors.max_age_to_header());

        let mut response = Response::new(Full::default());
        std::mem::swap(response.headers_mut(), &mut headers);

        Ok(response)
    } else {
        // This header is applied only to non-preflight requests
        headers.extend(cors.expose_headers_to_header());

        let req = Request::from_parts(parts, body);
        let mut response = handle_request_inner::<T>(req, app_ctx, request_counter).await?;

        let response_headers = response.headers_mut();

        // vary header can have multiple values, don't overwrite
        // previously-set value(s).
        if let Some(vary) = headers.remove(header::VARY) {
            response_headers.append(header::VARY, vary);
        }
        // extend will overwrite previous headers of remaining names
        response_headers.extend(headers.drain());

        Ok(response)
    }
}

async fn handle_rest_apis(
    mut request: Request<Full<Bytes>>,
    app_ctx: Arc<AppContext>,
    req_counter: &mut RequestCounter,
) -> Result<Response<Full<Bytes>>> {
    *request.uri_mut() = request.uri().path().replace(API_URL_PREFIX, "").parse()?;
    let req_ctx = Arc::new(create_request_context(&request, app_ctx.as_ref()));
    if let Some(p_request) = app_ctx.endpoints.matches(&request) {
        let http_route = format!("{API_URL_PREFIX}{}", p_request.path.as_str());
        req_counter.set_http_route(&http_route);
        let span = tracing::info_span!(
            "REST",
            otel.name = format!("REST {} {}", request.method(), p_request.path.as_str()),
            otel.kind = ?SpanKind::Server,
            { HTTP_REQUEST_METHOD } = telemetry::method_name(request.method()),
            { HTTP_ROUTE } = http_route
        );
        return async {
            let graphql_request = p_request.into_request(request).await?;
            let mut response = graphql_request
                .data(req_ctx.clone())
                .execute(&app_ctx.schema)
                .await
                .set_cache_control(
                    app_ctx.blueprint.server.enable_cache_control_header,
                    req_ctx.get_min_max_age().unwrap_or(0),
                    req_ctx.is_cache_public().unwrap_or(true),
                )
                .into_rest_response()?;
            update_response_headers(&mut response, &req_ctx, &app_ctx);
            Ok(response)
        }
        .inspect_err(|err: &anyhow::Error| {
            tracing::error!(error.type = Error::kind_of(err), "REST request failed");
        })
        .instrument(span)
        .await;
    }

    not_found()
}

async fn handle_request_inner<T: DeserializeOwned + GraphQLRequestLike>(
    req: Request<Full<Bytes>>,
    app_ctx: Arc<AppContext>,
    req_counter: &mut RequestCounter,
) -> Result<Response<Full<Bytes>>> {
    if req.uri().path().starts_with(API_URL_PREFIX) {
        return handle_rest_apis(req, app_ctx, req_counter).await;
    }

    let health_check_endpoint = app_ctx.blueprint.server.routes.status();
    let graphql_endpoint = app_ctx.blueprint.server.routes.graphql();

    match *req.method() {
        // NOTE:
        // The first check for the route should be for `/graphql`
        // This is always going to be the most used route.
        Method::POST if req.uri().path() == graphql_endpoint => {
            graphql_request::<T>(req, &app_ctx, req_counter).await
        }
        Method::POST
            if app_ctx.blueprint.server.enable_showcase
                && req.uri().path() == "/showcase/graphql" =>
        {
            let app_ctx =
                match showcase::create_app_ctx::<T>(&req, app_ctx.runtime.clone(), false).await? {
                    Ok(app_ctx) => app_ctx,
                    Err(res) => return Ok(res),
                };

            graphql_request::<T>(req, &Arc::new(app_ctx), req_counter).await
        }
        Method::GET if req.uri().path() == health_check_endpoint => {
            let status_response = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(Bytes::from(r#"{"message": "ready"}"#)))?;
            req_counter.set_http_route(health_check_endpoint);
            Ok(status_response)
        }
        Method::GET => {
            if let Some(TelemetryExporter::Prometheus(prometheus)) =
                app_ctx.blueprint.telemetry.export.as_ref()
                && req.uri().path() == prometheus.path
            {
                req_counter.set_http_route(&prometheus.path);
                return prometheus_metrics(prometheus);
            }

            #[cfg(feature = "cli")]
            if let Some(ref spa_dir) = app_ctx.blueprint.server.spa_dir {
                return super::spa::try_serve_spa(&req, spa_dir).await;
            }

            not_found()
        }
        _ => not_found(),
    }
}

#[tracing::instrument(
    skip_all,
    fields(
        otel.name = "request",
        otel.kind = ?SpanKind::Server,
        http.request.method = telemetry::method_name(req.method()),
        http.route = tracing::field::Empty
    )
)]
///
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn handle_request<T: DeserializeOwned + GraphQLRequestLike>(
    req: Request<Full<Bytes>>,
    app_ctx: Arc<AppContext>,
) -> Result<Response<Full<Bytes>>> {
    telemetry::propagate_context(&req);
    let mut req_counter = RequestCounter::new(&app_ctx.blueprint.telemetry, &req);

    let response = if app_ctx.blueprint.server.cors.is_some() {
        handle_request_with_cors::<T>(req, app_ctx, &mut req_counter).await
    } else {
        match req.headers().get(&header::ORIGIN) {
            Some(origin) => {
                if origin == GQLFORGE_HTTPS_ORIGIN || origin == GQLFORGE_HTTP_ORIGIN {
                    handle_origin_gqlforge::<T>(req, app_ctx, &mut req_counter).await
                } else {
                    handle_request_inner::<T>(req, app_ctx, &mut req_counter).await
                }
            }
            _ => handle_request_inner::<T>(req, app_ctx, &mut req_counter).await,
        }
    };

    if let Some(route) = req_counter.http_route() {
        tracing::Span::current().record(HTTP_ROUTE, route);
    }
    req_counter.update(&response);
    match &response {
        Ok(response) => {
            let status_code = response.status().as_u16();
            tracing::Span::current()
                .set_attribute(HTTP_RESPONSE_STATUS_CODE, i64::from(status_code));
        }
        Err(err) => tracing::error!(error.type = Error::kind_of(err), "request failed"),
    }

    response
}

#[cfg(test)]
mod test {
    #![expect(clippy::unwrap_used, reason = "test code")]
    use gqlforge_valid::Validator;

    use super::*;
    use crate::core::blueprint::Blueprint;
    use crate::core::config::{Config, ConfigModule, Routes};
    use crate::core::gqlrs_hyper::GraphQLRequest;
    use crate::core::rest::EndpointSet;
    use crate::core::runtime::test::init;

    #[tokio::test]
    async fn test_health_endpoint() -> anyhow::Result<()> {
        let sdl = tokio::fs::read_to_string(gqlforge_fixtures::configs::JSONPLACEHOLDER).await?;
        let config = Config::from_sdl(&sdl).to_result()?;
        let mut blueprint = Blueprint::try_from(&ConfigModule::from(config))?;
        blueprint.server.routes = Routes::default().with_status("/health");
        let app_ctx = Arc::new(AppContext::new(
            blueprint,
            init(&None),
            EndpointSet::default(),
        ));

        let req = Request::builder()
            .method(Method::GET)
            .uri("http://localhost:8000/health".to_string())
            .body(Full::default())?;

        let resp = handle_request::<GraphQLRequest>(req, app_ctx).await?;

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await?.to_bytes();
        assert_eq!(body, r#"{"message": "ready"}"#);

        Ok(())
    }

    #[tokio::test]
    async fn test_graphql_endpoint() -> anyhow::Result<()> {
        let sdl = tokio::fs::read_to_string(gqlforge_fixtures::configs::JSONPLACEHOLDER).await?;
        let config = Config::from_sdl(&sdl).to_result()?;
        let mut blueprint = Blueprint::try_from(&ConfigModule::from(config))?;
        blueprint.server.routes = Routes::default().with_graphql("/gql");
        let app_ctx = Arc::new(AppContext::new(
            blueprint,
            init(&None),
            EndpointSet::default(),
        ));

        let query = r#"{"query": "{ __schema { queryType { name } } }"}"#;
        let req = Request::builder()
            .method(Method::POST)
            .uri("http://localhost:8000/gql".to_string())
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(query)))?;

        let resp = handle_request::<GraphQLRequest>(req, app_ctx).await?;

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await?.to_bytes();
        let body_str = String::from_utf8(body.to_vec())?;
        assert!(body_str.contains("queryType"));
        assert!(body_str.contains("name"));

        Ok(())
    }

    #[test]
    fn test_create_allowed_headers() {
        use std::collections::BTreeSet;

        use http::header::{HeaderMap, HeaderValue};

        use super::create_allowed_headers;

        let mut headers = HeaderMap::new();
        headers.insert("X-foo", HeaderValue::from_static("bar"));
        headers.insert("x-bar", HeaderValue::from_static("foo"));
        headers.insert("x-baz", HeaderValue::from_static("baz"));

        let allowed = BTreeSet::from_iter(vec!["x-foo".to_string(), "X-bar".to_string()]);

        let new_headers = create_allowed_headers(&headers, &allowed);
        assert_eq!(new_headers.len(), 2);
        assert_eq!(new_headers.get("x-foo").unwrap(), "bar");
        assert_eq!(new_headers.get("x-bar").unwrap(), "foo");
    }
}
