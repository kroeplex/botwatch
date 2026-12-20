//! A fake HTTP API for the binary under test to call, such as GitHub's or Slack's. It answers
//! each request with the response a test scripted for its path and query, which the test can
//! change between runs, and it records every request it gets.

use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::Mutex;

use axum::Router;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::Method;
use axum::http::StatusCode;
use axum::http::Uri;
use axum::response::IntoResponse;
use tokio::runtime::Runtime;

/// A request the fake got, and the status it answered with.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,

    /// By lowercase name.
    pub headers: BTreeMap<String, String>,

    pub status: u16,
}

impl Request {
    /// The value of the header `name`, written in lowercase, if it was sent.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// The value of the query parameter `name`, if it was sent.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

/// A response the fake answers with.
#[derive(Clone, Debug)]
pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,

    /// Whether it carries an `ETag` of its body, and is answered with a bare 304 when a
    /// request names it in `If-None-Match`.
    conditional: bool,
}

impl Response {
    fn new(content_type: &str, body: String) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".to_owned(), content_type.to_owned())],
            body,
            conditional: false,
        }
    }

    /// A 200 holding `body`, as JSON.
    pub fn json(body: &serde_json::Value) -> Self {
        Self::new("application/json; charset=utf-8", body.to_string())
    }

    /// A 200 holding `body`, as plain text.
    pub fn text(body: &str) -> Self {
        Self::new("text/plain; charset=utf-8", body.to_owned())
    }

    /// The response with the status `status` in place of 200.
    pub fn with_status(self, status: u16) -> Self {
        Self { status, ..self }
    }

    /// The response with the header `name` set to `value` too.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// The response with an `ETag` of its body, which a request naming it in `If-None-Match`
    /// gets a bare 304 for, carrying the `ETag` and no other header, as GitHub answers.
    pub fn conditional(self) -> Self {
        Self {
            conditional: true,
            ..self
        }
    }

    /// The `ETag` of its body.
    fn etag(&self) -> String {
        let mut hasher = DefaultHasher::new();
        self.body.hash(&mut hasher);

        format!("\"{:016x}\"", hasher.finish())
    }

    /// What it answers a request with that names `if_none_match` in `If-None-Match`, if any:
    /// itself, with its `ETag` if it's conditional, or a bare 304 when that's its `ETag`.
    fn answer(&self, if_none_match: Option<&str>) -> Self {
        let etag = self.etag();

        if !self.conditional {
            self.clone()
        } else if if_none_match == Some(etag.as_str()) {
            Self {
                status: 304,
                headers: vec![("etag".to_owned(), etag)],
                body: String::new(),
                conditional: true,
            }
        } else {
            self.clone().with_header("etag", &etag)
        }
    }
}

impl IntoResponse for Response {
    fn into_response(self) -> axum::response::Response {
        let status = StatusCode::from_u16(self.status).expect("a scripted status is valid");
        let mut builder = axum::response::Response::builder().status(status);

        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }

        builder
            .body(self.body.into())
            .expect("a scripted response is valid")
    }
}

/// A scripted response, for requests to `path` whose query holds every one of `query`.
struct Route {
    path: String,
    query: BTreeMap<String, String>,
    response: Response,
}

impl Route {
    /// Whether it answers a request to `path` with `query`.
    fn matches(&self, path: &str, query: &BTreeMap<String, String>) -> bool {
        self.path == path
            && self
                .query
                .iter()
                .all(|(name, value)| query.get(name) == Some(value))
    }
}

/// What the fake answers, and what it has been asked.
#[derive(Default)]
struct Script {
    routes: Vec<Route>,
    requests: Vec<Request>,
}

impl Script {
    /// Answers a request to `path` with `query` and `headers` from the route that matches it
    /// on the most query parameters, or with a bare 404 when none does, and records it with
    /// the status it answered.
    fn answer(
        &mut self,
        method: String,
        path: String,
        query: BTreeMap<String, String>,
        headers: BTreeMap<String, String>,
    ) -> Response {
        let route = self
            .routes
            .iter()
            .filter(|route| route.matches(&path, &query))
            .max_by_key(|route| route.query.len());
        let if_none_match = headers.get("if-none-match").map(String::as_str);
        let response = route.map_or_else(
            || Response::text("").with_status(404),
            |route| route.response.answer(if_none_match),
        );

        self.requests.push(Request {
            method,
            path,
            query,
            headers,
            status: response.status,
        });

        response
    }
}

/// Each of `headers` by its lowercase name, the last of a repeated one winning.
fn header_values(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();

            (name.as_str().to_owned(), value)
        })
        .collect()
}

/// Answers a request to the fake from `script`.
async fn answer(
    State(script): State<Arc<Mutex<Script>>>,
    method: Method,
    uri: Uri,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    script.lock().expect("the script isn't poisoned").answer(
        method.as_str().to_owned(),
        uri.path().to_owned(),
        query,
        header_values(&headers),
    )
}

/// A fake HTTP API on a port of its own, which stops when it's dropped.
#[must_use = "a fake stops when it's dropped"]
pub struct Fake {
    url: String,
    script: Arc<Mutex<Script>>,
    _runtime: Runtime,
}

impl Fake {
    /// Starts a fake that answers every request with a bare 404 until a test scripts it.
    pub fn start() -> Self {
        let script = Arc::new(Mutex::new(Script::default()));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("building the fake's runtime");
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .expect("binding the fake to a port");
        let address = listener
            .local_addr()
            .expect("the fake's listener has an address");
        let router = Router::new()
            .fallback(answer)
            .with_state(Arc::clone(&script));

        runtime.spawn(axum::serve(listener, router).into_future());

        Self {
            url: format!("http://{address}/"),
            script,
            _runtime: runtime,
        }
    }

    /// The base URL its paths are appended to, such as `http://127.0.0.1:8080/`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Answers requests to `path` whose query holds every one of `query` with `response`,
    /// in place of what it answered them with before. A request that more than one scripted
    /// response would answer gets the one that names the most query parameters.
    pub fn serve_where(&self, path: &str, query: &[(&str, &str)], response: Response) {
        let query: BTreeMap<String, String> = query
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let mut script = self.script.lock().expect("the script isn't poisoned");

        script
            .routes
            .retain(|route| route.path != path || route.query != query);
        script.routes.push(Route {
            path: path.to_owned(),
            query,
            response,
        });
    }

    /// Answers requests to `path` with `response`, as [`Fake::serve_where`] does with no
    /// query parameters to match.
    pub fn serve(&self, path: &str, response: Response) {
        self.serve_where(path, &[], response);
    }

    /// The requests it has got, oldest first.
    pub fn requests(&self) -> Vec<Request> {
        self.script
            .lock()
            .expect("the script isn't poisoned")
            .requests
            .clone()
    }
}
