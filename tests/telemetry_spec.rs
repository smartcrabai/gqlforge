//! Runs the real server binary against a fake upstream, a fake database and a
//! fake OTLP/gRPC collector, and asserts that telemetry arrives without any
//! request data in it.
#![cfg(all(unix, feature = "default"))]
#![expect(clippy::unwrap_used, reason = "test code")]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AnyValue;
use opentelemetry_proto::tonic::trace::v1::Span;
use prost::Message;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// Secrets planted in every place request data can come from.
const QUERY_LITERAL: &str = "zzleakliteral";
const VARIABLE: &str = "zzleakvariable";
const AUTHORIZATION: &str = "zzleakauthorization";
const COOKIE: &str = "zzleakcookie";
const URL_QUERY: &str = "zzleakurlquery";
const UPSTREAM_QUERY: &str = "zzleakupstreamquery";
const PATH_SEGMENT: &str = "zzleakpath";
const RESPONSE_BODY: &str = "zzleakresponse";
const ERROR_BODY: &str = "zzleakerrorbody";
const GRPC_MESSAGE: &str = "zzleakgrpcmessage";
const DATABASE_ERROR: &str = "zzleakdatabase";
const METHOD: &str = "ZZLEAKMETHOD";
const MARKERS: [&str; 12] = [
    QUERY_LITERAL,
    VARIABLE,
    AUTHORIZATION,
    COOKIE,
    URL_QUERY,
    UPSTREAM_QUERY,
    PATH_SEGMENT,
    RESPONSE_BODY,
    ERROR_BODY,
    GRPC_MESSAGE,
    DATABASE_ERROR,
    METHOD,
];
const VISIBLE_HEADER: &str = "visible-header-value";

async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn free_port() -> u16 {
    listen().await.1
}

/// Serves HTTP/1 and HTTP/2 (prior knowledge) on the listener.
fn serve<F, Fut, B>(listener: TcpListener, handler: F)
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes, Error = Infallible> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let handler = handler.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let response = handler(req);
                    async move { Ok::<_, Infallible>(response.await) }
                });
                let _ = Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
}

// ---- fake OTLP/gRPC collector

#[derive(Clone, Default)]
struct Collector {
    exports: Arc<Mutex<Vec<(String, Bytes)>>>,
}

impl Collector {
    async fn start() -> (Self, String) {
        let collector = Self::default();
        let (listener, port) = listen().await;
        let exports = collector.exports.clone();
        serve(listener, move |req: Request<Incoming>| {
            let exports = exports.clone();
            async move {
                let path = req.uri().path().to_string();
                let body = req.into_body().collect().await.unwrap().to_bytes();
                exports.lock().unwrap().push((path, body));

                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                // an empty, uncompressed gRPC message
                let frames: [Result<Frame<Bytes>, Infallible>; 2] = [
                    Ok(Frame::data(Bytes::from_static(&[0; 5]))),
                    Ok(Frame::trailers(trailers)),
                ];
                Response::builder()
                    .header("content-type", "application/grpc")
                    .body(StreamBody::new(futures_util::stream::iter(frames)))
                    .unwrap()
            }
        });
        (collector, format!("http://127.0.0.1:{port}"))
    }

    fn payloads(&self, signal: &str) -> Vec<Bytes> {
        self.exports
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains(signal))
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn spans(&self) -> Vec<Span> {
        self.payloads("TraceService")
            .iter()
            .flat_map(|body| {
                // skip the gRPC message prefix
                ExportTraceServiceRequest::decode(&body[5..])
                    .unwrap()
                    .resource_spans
            })
            .flat_map(|resource| resource.scope_spans)
            .flat_map(|scope| scope.spans)
            .collect()
    }
}

fn attributes(span: &Span) -> BTreeMap<String, String> {
    span.attributes
        .iter()
        .filter_map(|attribute| {
            let value = match attribute.value.as_ref()?.value.as_ref()? {
                AnyValue::StringValue(value) => value.clone(),
                AnyValue::IntValue(value) => value.to_string(),
                _ => return None,
            };
            Some((attribute.key.clone(), value))
        })
        .collect()
}

// ---- fake upstream

async fn start_upstream() -> u16 {
    let (listener, port) = listen().await;
    serve(listener, |req: Request<Incoming>| async move {
        let path = req.uri().path().to_string();
        let _ = req.into_body().collect().await;
        let response = Response::builder().header("content-type", "application/json");
        let (response, body) = if path.starts_with("/ok/") {
            let body = json!({"id": "1", "name": RESPONSE_BODY});
            (response, body.to_string())
        } else if path == "/large" {
            let users: Vec<_> = (0..5000)
                .map(|i| json!({"id": i.to_string(), "name": RESPONSE_BODY}))
                .collect();
            (response, json!(users).to_string())
        } else if path.starts_with("/news.") {
            // a gRPC trailers-only error
            let response = response
                .header("content-type", "application/grpc")
                .header("grpc-status", "13")
                .header("grpc-message", GRPC_MESSAGE);
            (response, String::new())
        } else {
            let body = json!({"message": ERROR_BODY});
            (response.status(500), body.to_string())
        };
        response.body(Full::new(Bytes::from(body))).unwrap()
    });
    port
}

// ---- fake PostgreSQL, which introspects as empty and fails every other query

fn pg_message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut message = vec![tag];
    message.extend(u32::try_from(body.len() + 4).unwrap().to_be_bytes());
    message.extend_from_slice(body);
    message
}

async fn serve_postgres(mut stream: TcpStream) -> std::io::Result<()> {
    let length = stream.read_u32().await?;
    let mut startup = vec![0; length as usize - 4];
    stream.read_exact(&mut startup).await?;
    let mut hello = pg_message(b'R', &0u32.to_be_bytes());
    hello.extend(pg_message(b'Z', b"I"));
    stream.write_all(&hello).await?;

    let mut failed = false;
    loop {
        let tag = stream.read_u8().await?;
        let length = stream.read_u32().await?;
        let mut body = vec![0; length as usize - 4];
        stream.read_exact(&mut body).await?;
        let reply = match tag {
            b'S' => {
                failed = false;
                pg_message(b'Z', b"I")
            }
            b'X' => return Ok(()),
            _ if failed => continue,
            b'P' => {
                let sql = String::from_utf8_lossy(&body);
                if sql.contains("information_schema") || sql.contains("pg_matviews") {
                    pg_message(b'1', b"")
                } else {
                    failed = true;
                    let error = format!("SERROR\0VERROR\0C42P01\0M{DATABASE_ERROR}\0\0");
                    pg_message(b'E', error.as_bytes())
                }
            }
            b'D' => {
                let mut reply = pg_message(b't', &0u16.to_be_bytes());
                reply.extend(pg_message(b'n', b""));
                reply
            }
            b'B' => pg_message(b'2', b""),
            b'E' => pg_message(b'C', b"SELECT 0\0"),
            _ => continue,
        };
        stream.write_all(&reply).await?;
    }
}

async fn start_postgres() -> u16 {
    let (listener, port) = listen().await;
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(serve_postgres(stream));
        }
    });
    port
}

// ---- the server under test

struct Fakes {
    upstream: u16,
    postgres: u16,
}

impl Fakes {
    async fn start() -> Self {
        Self {
            upstream: start_upstream().await,
            postgres: start_postgres().await,
        }
    }
}

/// Writes the server configuration and the files it links into `dir`.
fn write_config(
    dir: &Path,
    fakes: &Fakes,
    (port, closed): (u16, u16),
    export: Option<&str>,
    http2: bool,
) {
    let Fakes { upstream, postgres } = *fakes;
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let proto = manifest.join("gqlforge-fixtures/fixtures/protobuf/news.proto");
    let proto = proto.display();
    let telemetry = export.map_or_else(String::new, |export| {
            format!(
                r#"@telemetry(export: {export}, requestHeaders: ["x-visible", "Authorization", "cookie"])"#
            )
        });
    let (tls, tls_links) = if http2 {
        let examples = manifest.join("examples");
        let examples = examples.display();
        (
            "version: HTTP2",
            format!(
                r#"@link(type: Cert, src: "{examples}/example.crt")
  @link(type: Key, src: "{examples}/example.key")"#
            ),
        )
    } else {
        ("", String::new())
    };

    let config = format!(
        r#"
schema
  @server(port: {port}, hostname: "127.0.0.1", {tls})
  {tls_links}
  @upstream(onRequest: "onRequest")
  @link(type: Script, src: "hooks.js")
  @link(type: Operation, src: "routes.graphql")
  @link(id: "news", type: Protobuf, src: "{proto}")
  @link(type: Sql, src: "users.sql")
  @link(type: Postgres, src: "postgres://user:password@127.0.0.1:{postgres}/db?sslmode=disable")
  {telemetry} {{
  query: Query
}}

type Query {{
  user(id: String!, q: String): User
    @http(url: "http://127.0.0.1:{upstream}/ok/{{{{.args.id}}}}", query: [{{key: "q", value: "{{{{.args.q}}}}"}}])
  broken(q: String): User
    @http(url: "http://127.0.0.1:{upstream}/fail?key={UPSTREAM_QUERY}", query: [{{key: "q", value: "{{{{.args.q}}}}"}}])
  unreachable(id: String!): User @http(url: "http://127.0.0.1:{closed}/{{{{.args.id}}}}")
  users: [User] @http(url: "http://127.0.0.1:{upstream}/large")
  dbUsers: [DbUser] @postgres(table: "users")
  news: NewsData @grpc(url: "http://127.0.0.1:{upstream}", method: "news.NewsService.GetAllNews")
}}

type User {{
  id: String
  name: String
}}

type DbUser {{
  id: Int
  name: String
}}

type News {{
  id: Int
}}

type NewsData {{
  news: [News]
}}
"#
    );

    let write = |name: &str, content: &str| std::fs::write(dir.join(name), content);
    write("config.graphql", &config).unwrap();
    write(
            "routes.graphql",
            r#"query user($id: String!, $q: String) @rest(method: GET, path: "/user/$id", query: {q: $q}) {
  user(id: $id, q: $q) { id name }
}

query byBody($id: String!) @rest(method: POST, path: "/user", body: $id) {
  user(id: $id) { id }
}"#,
        )
        .unwrap();
    write(
        "users.sql",
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
    )
    .unwrap();
    write(
        "hooks.js",
        "function onRequest({request}) { console.log({request}); return {request} }",
    )
    .unwrap();
}

struct Server {
    child: Child,
    dir: TempDir,
    base_url: String,
    client: reqwest::Client,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// `export` is the value of `@telemetry(export:)`, if any.
    async fn start(fakes: &Fakes, export: Option<&str>, http2: bool) -> Self {
        let port = free_port().await;
        let closed = free_port().await;
        let dir = TempDir::new().unwrap();
        write_config(dir.path(), fakes, (port, closed), export, http2);

        let output = |name: &str| File::create(dir.path().join(name)).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_gqlforge"));
        for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env_remove(proxy);
            command.env_remove(proxy.to_lowercase());
        }
        let child = command
            .args(["start", "config.graphql"])
            .current_dir(dir.path())
            .env("GF_LOG_LEVEL", "trace")
            .env_remove("GQLFORGE_LOG_LEVEL")
            .env("GQLFORGE_TRACKER", "false")
            .stdout(output("stdout"))
            .stderr(output("stderr"))
            .spawn()
            .unwrap();

        let scheme = if http2 { "https" } else { "http" };
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let mut server = Self {
            child,
            dir,
            base_url: format!("{scheme}://127.0.0.1:{port}"),
            client,
        };

        let started = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            assert!(
                server.child.try_wait().unwrap().is_none()
                    && started.elapsed() < Duration::from_secs(30),
                "server did not start: {}",
                server.output()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        server
    }

    fn output(&self) -> String {
        ["stdout", "stderr"]
            .map(|name| {
                String::from_utf8_lossy(&std::fs::read(self.dir.path().join(name)).unwrap())
                    .into_owned()
            })
            .join("\n")
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base_url))
            .header("authorization", format!("Bearer {AUTHORIZATION}"))
            .header("cookie", format!("session={COOKIE}"))
            .header("x-visible", VISIBLE_HEADER)
    }

    async fn graphql(&self, body: impl Into<String>) -> String {
        self.request(
            reqwest::Method::POST,
            &format!("/graphql?token={URL_QUERY}"),
        )
        .header("content-type", "application/json")
        .body(body.into())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
    }

    async fn query(&self, query: &str, variables: Value) -> String {
        self.graphql(json!({"query": query, "variables": variables}).to_string())
            .await
    }

    /// Sends the given signal and waits for the process to exit.
    async fn stop(&mut self, signal: &str) -> ExitStatus {
        let pid = self.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-s", signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        let sent = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                sent.elapsed() < Duration::from_secs(12),
                "server did not exit"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Success, upstream failure, database error, invalid requests and a large
/// response. Each response is checked, so that a scenario which stops reaching
/// its code path fails the test. Returns the number of requests sent.
async fn run_scenarios(server: &Server) -> usize {
    let response = server
        .query(
            &format!(
                r#"query Lookup($id: String!) {{ user(id: $id, q: "{QUERY_LITERAL}") {{ name }} }}"#
            ),
            json!({"id": VARIABLE}),
        )
        .await;
    assert!(response.contains(RESPONSE_BODY), "{response}");

    let response = server
        .query(
            &format!(r#"{{ broken(q: "{QUERY_LITERAL}") {{ id }} }}"#),
            json!({}),
        )
        .await;
    assert!(response.contains(ERROR_BODY), "{response}");

    let response = server
        .query(
            "query($id: String!) { unreachable(id: $id) { id } }",
            json!({"id": VARIABLE}),
        )
        .await;
    assert!(response.contains("errors"), "{response}");

    let response = server.query("{ dbUsers { id } }", json!({})).await;
    // the driver only says "db error", which keeps DATABASE_ERROR out of the
    // response too
    assert!(response.contains("db error"), "{response}");

    let response = server.query("{ news { news { id } } }", json!({})).await;
    assert!(response.contains(GRPC_MESSAGE), "{response}");

    let response = server.query("{ users { id name } }", json!({})).await;
    assert!(response.len() > 100_000, "{response}");

    // bad GraphQL, a query which fails validation and bad JSON
    let response = server
        .query(&format!("{{ {QUERY_LITERAL}("), json!({}))
        .await;
    assert!(response.contains("errors"), "{response}");
    let response = server
        .query(
            "query($id: String!) { user(id: $id) { id } }",
            json!({"other": VARIABLE}),
        )
        .await;
    assert!(response.contains("errors"), "{response}");
    let response = server
        .graphql(format!(r#"{{"query": "{QUERY_LITERAL}", {VARIABLE}"#))
        .await;
    assert!(response.contains("errors"), "{response}");

    let response = server
        .request(
            reqwest::Method::GET,
            &format!("/api/user/{PATH_SEGMENT}?q={URL_QUERY}"),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains(RESPONSE_BODY), "{response}");

    // a REST body which is not JSON fails inside the handler, which closes the
    // connection without a response
    let response = server
        .request(reqwest::Method::POST, "/api/user")
        .body(format!("{VARIABLE} is not JSON"))
        .send()
        .await;
    assert!(response.is_err(), "{response:?}");

    for method in [
        reqwest::Method::GET,
        reqwest::Method::from_bytes(METHOD.as_bytes()).unwrap(),
    ] {
        let status = server
            .request(method, &format!("/{PATH_SEGMENT}?q={URL_QUERY}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 404);
    }

    13
}

fn assert_no_markers(source: &str, content: &[u8]) {
    let content = String::from_utf8_lossy(content).to_lowercase();
    for marker in MARKERS {
        if let Some(at) = content.find(&marker.to_lowercase()) {
            let from = content.floor_char_boundary(at.saturating_sub(200));
            let to = content.floor_char_boundary(at + 100);
            panic!("{marker} leaked into {source}: {}", &content[from..to]);
        }
    }
}

fn contains(haystack: &[Bytes], needle: &str) -> bool {
    haystack.iter().any(|body| {
        body.windows(needle.len())
            .any(|window| window == needle.as_bytes())
    })
}

async fn assert_otlp_export(http2: bool, signal: &str) {
    let fakes = Fakes::start().await;
    let (collector, url) = Collector::start().await;
    let export = format!(r#"{{otlp: {{url: "{url}"}}}}"#);
    let mut server = Server::start(&fakes, Some(&export), http2).await;
    let requests = run_scenarios(&server).await;

    // the batch delay has not passed for the latest spans, so they only arrive
    // if shutdown flushes them
    assert!(server.stop(signal).await.success(), "{}", server.output());

    for (path, body) in collector.exports.lock().unwrap().iter() {
        assert_no_markers(path, body);
    }
    assert_no_markers("output", server.output().as_bytes());

    let spans = collector.spans();
    let named = |name: &str| spans.iter().filter(|span| span.name == name).count();
    assert_eq!(named("request"), requests);
    assert!(named("graphQL") > 0);
    assert_eq!(named("REST GET /user/$id"), 1);
    assert!(named("Query.user") > 0);

    let upstream: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "upstream_request")
        .map(attributes)
        .collect();
    for status in ["200", "500"] {
        assert!(
            upstream.iter().any(|attributes| {
                attributes.get("http.response.status_code") == Some(&status.to_string())
                    && attributes.get("server.port") == Some(&fakes.upstream.to_string())
                    && attributes.get("server.address") == Some(&"127.0.0.1".to_string())
                    && attributes.get("url.scheme") == Some(&"http".to_string())
                    && attributes.contains_key("http.request.method")
            }),
            "no upstream span with status {status}: {upstream:?}"
        );
    }

    let events: Vec<_> = spans.iter().flat_map(|span| &span.events).collect();
    let error_types: Vec<String> = events
        .iter()
        .flat_map(|event| &event.attributes)
        .filter(|attribute| attribute.key == "error.type")
        .filter_map(
            |attribute| match attribute.value.as_ref()?.value.as_ref()? {
                AnyValue::StringValue(value) => Some(value.clone()),
                _ => None,
            },
        )
        .collect();
    for kind in ["http", "io", "grpc", "connect", "invalid_request"] {
        assert!(
            error_types.iter().any(|value| value == kind),
            "no {kind} error in {error_types:?}"
        );
    }

    let metrics = collector.payloads("MetricsService");
    for needle in [
        "http.server.request.count",
        "http.client.request.count",
        "/graphql",
        "/api/user/$id",
        VISIBLE_HEADER,
    ] {
        assert!(contains(&metrics, needle), "{needle} is not in the metrics");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn otlp_export_over_http1() {
    assert_otlp_export(false, "TERM").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn otlp_export_over_http2() {
    assert_otlp_export(true, "INT").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn otlp_logs_arrive_and_spans_ignore_quiet_log_level() {
    let fakes = Fakes::start().await;
    let (collector, url) = Collector::start().await;
    let export = format!(r#"{{otlp: {{url: "{url}"}}}}"#);
    let mut server = Server::start(&fakes, Some(&export), false).await;
    server.query("{ users { id } }", json!({})).await;
    server.stop("TERM").await;

    // the launch message is logged outside of any span
    assert!(contains(
        &collector.payloads("LogsService"),
        "Gqlforge launched"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn stdout_export() {
    let fakes = Fakes::start().await;
    let mut server = Server::start(&fakes, Some("{stdout: {pretty: true}}"), false).await;
    run_scenarios(&server).await;
    server.stop("TERM").await;

    let output = server.output();
    assert_no_markers("output", output.as_bytes());
    for needle in [
        "upstream_request",
        "http.server.request.count",
        "http.client.request.count",
    ] {
        assert!(output.contains(needle), "{needle} is not in the output");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn prometheus_export() {
    let fakes = Fakes::start().await;
    let export = r#"{prometheus: {path: "/metrics"}}"#;
    let mut server = Server::start(&fakes, Some(export), false).await;
    run_scenarios(&server).await;

    let metrics = server
        .request(reqwest::Method::GET, "/metrics")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(metrics.contains("http_server_request_count"), "{metrics}");
    assert!(metrics.contains("http_client_request_count"), "{metrics}");
    assert_no_markers("prometheus metrics", metrics.as_bytes());

    assert!(server.stop("TERM").await.success());
    assert_no_markers("output", server.output().as_bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_without_export() {
    let fakes = Fakes::start().await;
    let server = Server::start(&fakes, None, false).await;
    run_scenarios(&server).await;

    let output = server.output();
    assert!(output.contains(&format!("GET http://127.0.0.1:{}", fakes.upstream)));
    assert_no_markers("output", output.as_bytes());
}

async fn assert_unaffected_by_collector(url: String) {
    let fakes = Fakes::start().await;
    let export = format!(r#"{{otlp: {{url: "{url}"}}}}"#);
    let mut server = Server::start(&fakes, Some(&export), false).await;

    for _ in 0..3 {
        let sent = Instant::now();
        let response = server.query("{ users { id } }", json!({})).await;
        assert!(response.contains("users"));
        assert!(sent.elapsed() < Duration::from_secs(3), "slow request");
        // let a batch export start in between
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let stopping = Instant::now();
    assert!(server.stop("TERM").await.success());
    assert!(stopping.elapsed() < Duration::from_secs(8), "slow shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn refusing_collector() {
    assert_unaffected_by_collector(format!("http://127.0.0.1:{}", free_port().await)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hanging_collector() {
    let (listener, port) = listen().await;
    tokio::spawn(async move {
        let mut connections = Vec::new();
        loop {
            // accept and never answer
            connections.push(listener.accept().await.unwrap());
        }
    });
    assert_unaffected_by_collector(format!("http://127.0.0.1:{port}")).await;
}
