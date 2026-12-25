use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use gqlforge_http_cache::HttpCacheManager;
use http_body_util::{BodyExt, Full};
use http_cache_reqwest::{Cache, CacheMode, HttpCache, HttpCacheOptions};
use hyper_util::client::legacy::Client as H2Client;
use hyper_util::rt::TokioExecutor;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::trace::SpanKind;
use opentelemetry_semantic_conventions::trace::{
    HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, NETWORK_PROTOCOL_VERSION, SERVER_ADDRESS,
    SERVER_PORT, URL_SCHEME,
};
use reqwest::Client;
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use tracing::Instrument;

use super::HttpIO;
use crate::core::blueprint::Upstream;
use crate::core::blueprint::telemetry::Telemetry;
use crate::core::http::Response;

static HTTP_CLIENT_REQUEST_COUNT: std::sync::LazyLock<Counter<u64>> =
    std::sync::LazyLock::new(|| {
        let meter = opentelemetry::global::meter("http_request");

        meter
            .u64_counter("http.client.request.count")
            .with_description("Number of outgoing requests")
            .build()
    });

#[derive(Default)]
struct RequestCounter {
    attributes: Option<Vec<KeyValue>>,
}

impl RequestCounter {
    fn new(enable_telemetry: bool, request: &reqwest::Request) -> Self {
        if !enable_telemetry {
            return Self::default();
        }

        let url = request.url();
        let mut attributes = vec![
            KeyValue::new(URL_SCHEME, url.scheme().to_string()),
            KeyValue::new(
                SERVER_ADDRESS,
                url.host_str().unwrap_or_default().to_string(),
            ),
            KeyValue::new(HTTP_REQUEST_METHOD, request.method().to_string()),
            KeyValue::new(NETWORK_PROTOCOL_VERSION, format!("{:?}", request.version())),
        ];
        if let Some(port) = url.port_or_known_default() {
            attributes.push(KeyValue::new(SERVER_PORT, i64::from(port)));
        }

        Self { attributes: Some(attributes) }
    }

    fn update(&mut self, response: &reqwest_middleware::Result<reqwest::Response>) {
        if let Some(ref mut attributes) = self.attributes {
            attributes.push(get_response_status(response));

            HTTP_CLIENT_REQUEST_COUNT.add(1, attributes);
        }
    }
}

fn get_response_status(response: &reqwest_middleware::Result<reqwest::Response>) -> KeyValue {
    let status_code = match response {
        Ok(resp) => resp.status().as_u16(),
        Err(err) => err.status().map_or(0, |code| code.as_u16()),
    };
    KeyValue::new(HTTP_RESPONSE_STATUS_CODE, i64::from(status_code))
}

/// Scheme, host and port: the only parts of an upstream URL which are
/// recorded.
fn origin(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

fn upstream_span(url: &url::Url, method: &http::Method, version: http::Version) -> tracing::Span {
    tracing::info_span!(
        "upstream_request",
        otel.kind = ?SpanKind::Client,
        { URL_SCHEME } = url.scheme(),
        { SERVER_ADDRESS } = url.host_str(),
        { SERVER_PORT } = url.port_or_known_default(),
        { HTTP_REQUEST_METHOD } = %method,
        { NETWORK_PROTOCOL_VERSION } = ?version,
        { HTTP_RESPONSE_STATUS_CODE } = tracing::field::Empty,
    )
}

fn record_status(status: u16) {
    tracing::Span::current().record(HTTP_RESPONSE_STATUS_CODE, status);
}

/// The kind of a client error. Its message contains the full URL.
fn client_error_kind(error: &reqwest_middleware::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else {
        "request"
    }
}

type GrpcH2Client = H2Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Full<Bytes>,
>;

#[derive(Clone)]
pub struct NativeHttp {
    client: ClientWithMiddleware,
    h2_client: Option<GrpcH2Client>,
    http2_only: bool,
    enable_telemetry: bool,
}

impl Default for NativeHttp {
    fn default() -> Self {
        Self {
            client: ClientBuilder::new(Client::new()).build(),
            h2_client: None,
            http2_only: false,
            enable_telemetry: false,
        }
    }
}

impl NativeHttp {
    /// Initialize the HTTP client with the given upstream configuration and
    /// telemetry settings.
    #[must_use]
    ///
    /// # Panics
    ///
    /// Panics if an internal assertion fails.
    #[expect(clippy::expect_used, reason = "initialization failures are fatal")]
    pub fn init(upstream: &Upstream, telemetry: &Telemetry) -> Self {
        let mut builder = Client::builder()
            .tcp_keepalive(Some(Duration::from_secs(upstream.tcp_keep_alive)))
            .timeout(Duration::from_secs(upstream.timeout))
            .connect_timeout(Duration::from_secs(upstream.connect_timeout))
            .http2_keep_alive_while_idle(upstream.keep_alive_while_idle)
            .pool_idle_timeout(Some(Duration::from_secs(upstream.pool_idle_timeout)))
            .pool_max_idle_per_host(upstream.pool_max_idle_per_host)
            .user_agent(upstream.user_agent.clone())
            .danger_accept_invalid_certs(!upstream.verify_ssl);

        // Add Http2 Prior Knowledge
        if upstream.http2_only {
            builder = builder.http2_prior_knowledge();
        }

        // Add Http Proxy
        if let Some(ref proxy) = upstream.proxy {
            builder = builder.proxy(
                reqwest::Proxy::http(proxy.url.clone())
                    .expect("Failed to set proxy in http client"),
            );
        }

        let mut client = ClientBuilder::new(builder.build().expect("Failed to build client"));

        if upstream.http_cache > 0 {
            client = client.with(Cache(HttpCache {
                mode: CacheMode::Default,
                manager: HttpCacheManager::new(upstream.http_cache),
                options: HttpCacheOptions::default(),
            }));
        }

        // hyper-rustls requires an explicit CryptoProvider (unlike reqwest
        // which handles this internally)
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let https_connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .expect("Failed to load native roots for h2_client")
            .https_or_http()
            .enable_http2()
            .build();
        let h2_client = H2Client::builder(TokioExecutor::new())
            .http2_only(true)
            .build(https_connector);

        Self {
            client: client.build(),
            h2_client: Some(h2_client),
            http2_only: upstream.http2_only,
            enable_telemetry: telemetry.export.is_some(),
        }
    }
}

impl NativeHttp {
    async fn send(&self, request: reqwest::Request) -> Result<Response<Bytes>> {
        let mut req_counter = RequestCounter::new(self.enable_telemetry, &request);

        tracing::info!(
            "{} {} {:?}",
            request.method(),
            origin(request.url()),
            request.version()
        );
        let response = self.client.execute(request).await;

        req_counter.update(&response);

        let response = response.inspect_err(|error| {
            tracing::error!(
                error.type = client_error_kind(error),
                "upstream request failed"
            );
        })?;
        record_status(response.status().as_u16());

        Response::from_reqwest_with_error_handling(response)
            .await
            .inspect_err(|error| {
                tracing::error!(
                    error.type = crate::core::ir::Error::kind_of(error),
                    "upstream request failed"
                );
            })
    }

    async fn send_h2(
        h2_client: &GrpcH2Client,
        url: &str,
        headers: http::HeaderMap,
        body: Vec<u8>,
    ) -> Result<Response<Bytes>> {
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri(url)
            .body(Full::new(Bytes::from(body)))?;
        *req.headers_mut() = headers;

        let resp = h2_client.request(req).await?;
        let status = resp.status();
        record_status(status.as_u16());
        let mut resp_headers = resp.headers().clone();
        let collected = resp.into_body().collect().await?;
        // Merge HTTP/2 trailers into headers for gRPC trailers-only
        // responses
        if let Some(trailers) = collected.trailers().cloned() {
            resp_headers.extend(trailers);
        }
        let body = collected.to_bytes();
        Ok(Response { status, headers: resp_headers, body })
    }
}

#[async_trait::async_trait]
impl HttpIO for NativeHttp {
    async fn execute(&self, mut request: reqwest::Request) -> Result<Response<Bytes>> {
        if self.http2_only {
            *request.version_mut() = reqwest::Version::HTTP_2;
        }

        let span = upstream_span(request.url(), request.method(), request.version());
        self.send(request).instrument(span).await
    }

    async fn execute_raw(&self, mut request: reqwest::Request) -> Result<reqwest::Response> {
        if self.http2_only {
            *request.version_mut() = reqwest::Version::HTTP_2;
        }

        let span = upstream_span(request.url(), request.method(), request.version());
        async {
            tracing::info!(
                "streaming {} {} {:?}",
                request.method(),
                origin(request.url()),
                request.version()
            );

            let response = self.client.execute(request).await.inspect_err(|error| {
                tracing::error!(
                    error.type = client_error_kind(error),
                    "upstream request failed"
                );
            })?;
            record_status(response.status().as_u16());
            Ok(response)
        }
        .instrument(span)
        .await
    }

    async fn execute_h2(
        &self,
        url: &str,
        headers: http::HeaderMap,
        body: Vec<u8>,
    ) -> Result<Response<Bytes>> {
        if let Some(ref h2_client) = self.h2_client {
            let parsed: url::Url = url.parse()?;
            let span = upstream_span(&parsed, &http::Method::POST, http::Version::HTTP_2);
            async {
                tracing::info!("h2 POST {}", origin(&parsed));
                Self::send_h2(h2_client, url, headers, body)
                    .await
                    .inspect_err(|_| {
                        tracing::error!(error.type = "request", "upstream request failed");
                    })
            }
            .instrument(span)
            .await
        } else {
            // Fallback to reqwest (used in tests without h2_client)
            let mut req = reqwest::Request::new(reqwest::Method::POST, url.parse()?);
            *req.headers_mut() = headers;
            req.body_mut().replace(body.into());
            self.execute(req).await
        }
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "test code")]
    use reqwest::Method;
    use tokio;

    use super::*;
    use crate::core::http::Response;

    fn start_mock_server() -> httpmock::MockServer {
        httpmock::MockServer::start()
    }

    async fn make_request(request_url: &str, native_http: &NativeHttp) -> Response<Bytes> {
        let request = reqwest::Request::new(Method::GET, request_url.parse().unwrap());
        let result = native_http.execute(request).await;
        result.unwrap()
    }

    #[tokio::test]
    async fn test_native_http_get_request_without_cache() {
        let server = start_mock_server();

        let header_serv = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/test");
            then.status(200).body("Hello");
        });

        let native_http = NativeHttp::init(&Upstream::default(), &Telemetry::default());
        let port = server.port();
        // Build a GET request to the mock server
        let request_url = format!("http://localhost:{port}/test");
        let response = make_request(&request_url, &native_http).await;

        // Assert the response is as expected
        assert_eq!(response.status, reqwest::StatusCode::OK);
        assert_eq!(response.body, Bytes::from("Hello"));
        assert!(response.headers.get("x-cache-lookup").is_none());

        let request_url = format!("http://localhost:{port}/test");
        let response = make_request(&request_url, &native_http).await;

        // Assert the response is as expected
        assert_eq!(response.status, reqwest::StatusCode::OK);
        assert_eq!(response.body, Bytes::from("Hello"));
        assert!(response.headers.get("x-cache-lookup").is_none());

        header_serv.assert_calls(2);
    }

    #[tokio::test]
    async fn test_native_http_decodes_gzip_response() {
        use std::io::Write;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(br#"{"id":1}"#).unwrap();
        let compressed_body = encoder.finish().unwrap();

        let server = start_mock_server();
        let response_body = compressed_body.clone();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/gzip")
                .header("accept-encoding", "gzip");
            then.status(200)
                .header("Content-Encoding", "gzip")
                .header("Content-Type", "application/json")
                .body(response_body);
        });

        let request_url = format!("http://localhost:{}/gzip", server.port());
        let mut request = reqwest::Request::new(Method::GET, request_url.parse().unwrap());
        request.headers_mut().insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("gzip"),
        );

        let response = NativeHttp::default().execute(request).await.unwrap();
        assert_eq!(response.body.as_ref(), br#"{"id":1}"#);

        let json_response = response.to_json::<gqlrs_value::ConstValue>().unwrap();
        assert_eq!(
            serde_json::to_value(json_response.body).unwrap(),
            serde_json::json!({"id": 1})
        );
    }

    #[tokio::test]
    async fn test_native_http_get_request_with_cache() {
        let server = start_mock_server();

        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/test-1");
            then.status(200).body("Hello");
        });

        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/test-2");
            then.status(200).body("Hello");
        });

        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/test-3");
            then.status(200).body("Hello");
        });

        let upstream = Upstream { http_cache: 2, ..Default::default() };
        let native_http = NativeHttp::init(&upstream, &Telemetry::default());
        let port = server.port();

        let url1 = format!("http://localhost:{port}/test-1");
        let resp = make_request(&url1, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "MISS");

        let resp = make_request(&url1, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "HIT");

        let url2 = format!("http://localhost:{port}/test-2");
        let resp = make_request(&url2, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "MISS");

        let resp = make_request(&url2, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "HIT");

        // now cache is full, let's make 3rd request and cache it and evict
        // url1.
        let url3 = format!("http://localhost:{port}/test-3");
        let resp = make_request(&url3, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "MISS");

        let resp = make_request(&url3, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "HIT");

        let resp = make_request(&url1, &native_http).await;
        assert_eq!(resp.headers.get("x-cache-lookup").unwrap(), "MISS");
    }
    #[tokio::test]
    async fn test_native_http_error_with_body() {
        let server = start_mock_server();

        // Mock a 404 response with an error message body
        server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/error-with-body");
            then.status(404).body("{\"error\":\"Resource not found\"}");
        });

        let native_http = NativeHttp::init(&Upstream::default(), &Telemetry::default());
        let port = server.port();
        let request_url = format!("http://localhost:{port}/error-with-body");

        // Create a request that will result in a 404 error
        let request = reqwest::Request::new(Method::GET, request_url.parse().unwrap());
        let result = native_http.execute(request).await;

        // Assert that we get an error
        assert!(result.is_err());

        // Convert the error to a string to check its content
        let error = result.unwrap_err();
        let error_string = format!("{error:?}");
        // Check that the error contains both the status code and the error
        // message
        assert!(
            error_string.contains("404"),
            "Error should contain status code"
        );
        assert!(
            error_string.contains("Resource not found"),
            "Error should contain the error message body"
        );
    }

    #[tokio::test]
    async fn test_native_http_error_without_body() {
        let server = start_mock_server();

        // Mock a 500 response with an empty body
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/error-without-body");
            then.status(500).body("");
        });

        let native_http = NativeHttp::init(&Upstream::default(), &Telemetry::default());
        let port = server.port();
        let request_url = format!("http://localhost:{port}/error-without-body");

        // Create a request that will result in a 500 error
        let request = reqwest::Request::new(Method::GET, request_url.parse().unwrap());
        let result = native_http.execute(request).await;

        // Assert that we get an error
        assert!(result.is_err());

        // Convert the error to a string to check its content
        let error = result.unwrap_err();
        let error_string = format!("{error:?}");
        // Check that the error contains the status code but the body is empty
        assert!(
            error_string.contains("500"),
            "Error should contain status code"
        );
    }
}
