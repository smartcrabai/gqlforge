use anyhow::Result;
use bytes::Bytes;
use http::{Method, Request, Response};
use http_body_util::Full;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry_http::HeaderExtractor;
use opentelemetry_semantic_conventions::trace::{
    HTTP_REQUEST_METHOD, HTTP_RESPONSE_STATUS_CODE, HTTP_ROUTE,
};

use crate::core::blueprint::telemetry::Telemetry;

static HTTP_SERVER_REQUEST_COUNT: std::sync::LazyLock<Counter<u64>> =
    std::sync::LazyLock::new(|| {
        let meter = opentelemetry::global::meter("http_request");

        meter
            .u64_counter("http.server.request.count")
            .with_description("Number of incoming request handled")
            .build()
    });

/// Headers whose values are never recorded, even if listed in
/// `requestHeaders`.
const SENSITIVE_HEADERS: [&str; 4] = [
    "authorization",
    "cookie",
    "set-cookie",
    "proxy-authorization",
];

/// The request method, with client invented methods collapsed as they are
/// arbitrary text.
#[must_use]
pub fn method_name(method: &Method) -> &'static str {
    match *method {
        Method::CONNECT => "CONNECT",
        Method::DELETE => "DELETE",
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::PATCH => "PATCH",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::TRACE => "TRACE",
        _ => "_OTHER",
    }
}

#[derive(Default)]
pub struct RequestCounter {
    attributes: Option<Vec<KeyValue>>,
    http_route: Option<String>,
}

impl RequestCounter {
    pub fn new(telemetry: &Telemetry, req: &Request<Full<Bytes>>) -> Self {
        if telemetry.export.is_none() {
            return Self::default();
        }

        let observable_headers = &telemetry.request_headers;
        let headers = req.headers();
        let mut attributes = Vec::with_capacity(observable_headers.len() + 3);

        attributes.push(KeyValue::new(
            HTTP_REQUEST_METHOD,
            method_name(req.method()),
        ));

        for name in observable_headers {
            if SENSITIVE_HEADERS
                .iter()
                .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
            {
                continue;
            }
            if let Some(value) = headers.get(name) {
                attributes.push(KeyValue::new(
                    format!("http.request.header.{name}"),
                    format!("{value:?}"),
                ));
            }
        }

        Self { attributes: Some(attributes), http_route: None }
    }

    /// Sets the path template which matched the request.
    pub fn set_http_route(&mut self, route: &str) {
        if let Some(ref mut attributes) = self.attributes {
            attributes.push(KeyValue::new(HTTP_ROUTE, route.to_string()));
            self.http_route = Some(route.to_string());
        }
    }

    #[must_use]
    pub fn http_route(&self) -> Option<&str> {
        self.http_route.as_deref()
    }

    pub fn update(self, response: &Result<Response<Full<Bytes>>>) {
        if let Some(mut attributes) = self.attributes {
            if let Ok(response) = response {
                attributes.push(get_response_status_code(response));
            }
            HTTP_SERVER_REQUEST_COUNT.add(1, &attributes);
        }
    }
}

pub fn get_response_status_code(response: &Response<Full<Bytes>>) -> KeyValue {
    KeyValue::new(
        HTTP_RESPONSE_STATUS_CODE,
        i64::from(response.status().as_u16()),
    )
}

pub fn propagate_context(req: &Request<Full<Bytes>>) {
    let _context = opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(req.headers()))
    });
}
