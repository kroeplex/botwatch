//! A fake HTTP API for the binary under test to call, such as GitHub's or Slack's. It answers
//! each request with the response a test scripted for its path and query, which the test can
//! change between runs, or one a function of the request computes, or, for a while, with one
//! whatever the request, as an API that's down does. It records every request it gets.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::future::Future;
use std::future::IntoFuture;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::net::Ipv4Addr;
use std::pin::Pin;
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

/// A request the fake got.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,

    /// By lowercase name.
    pub headers: BTreeMap<String, String>,

    pub body: String,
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

    /// Its body, parsed as JSON.
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("the request's body is JSON")
    }
}

/// A request the fake got, and the status it answered it with.
#[derive(Clone, Debug)]
pub struct Exchange {
    pub request: Request,
    pub status: u16,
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

/// The response a function of a request computes, which may take its time.
type Reply = Pin<Box<dyn Future<Output = Response> + Send>>;

/// A function of a request that computes its response.
type Responder = Arc<dyn Fn(Request) -> Reply + Send + Sync>;

/// What a route answers with.
#[derive(Clone)]
enum Answer {
    Scripted(Response),
    Computed(Responder),
}

/// What a route answers, for requests to `path` whose query holds every one of `query`.
struct Route {
    path: String,
    query: BTreeMap<String, String>,
    answer: Answer,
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

    /// The responses to the next requests, whatever they ask, ahead of the routes.
    ahead: VecDeque<Response>,

    exchanges: Vec<Exchange>,
}

impl Script {
    /// What the route that matches `request` on the most query parameters answers with, if
    /// any route does.
    fn find(&self, request: &Request) -> Option<Answer> {
        self.routes
            .iter()
            .filter(|route| route.matches(&request.path, &request.query))
            .max_by_key(|route| route.query.len())
            .map(|route| route.answer.clone())
    }

    /// What `request` is answered with: the next response ahead of the routes, if any, or
    /// else its route's.
    fn take_answer(&mut self, request: &Request) -> Option<Answer> {
        self.ahead
            .pop_front()
            .map(Answer::Scripted)
            .or_else(|| self.find(request))
    }
}

/// What `answer` gives `request`: a scripted response, or a computed one, or a bare 404 for
/// a request no route matches.
async fn respond(answer: Option<Answer>, request: Request) -> Response {
    match answer {
        Some(Answer::Scripted(response)) => response.answer(request.header("if-none-match")),
        Some(Answer::Computed(responder)) => responder(request).await,
        None => Response::text("").with_status(404),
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

/// Answers a request to the fake from `script`, and records it with the status it answered,
/// leaving `script` unlocked while a computed response takes its time.
async fn answer(
    State(script): State<Arc<Mutex<Script>>>,
    method: Method,
    uri: Uri,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let request = Request {
        method: method.as_str().to_owned(),
        path: uri.path().to_owned(),
        query,
        headers: header_values(&headers),
        body,
    };
    let found = script
        .lock()
        .expect("the script isn't poisoned")
        .take_answer(&request);
    let response = respond(found, request.clone()).await;
    let exchange = Exchange {
        request,
        status: response.status,
    };

    script
        .lock()
        .expect("the script isn't poisoned")
        .exchanges
        .push(exchange);

    response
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
        self.route(path, query, Answer::Scripted(response));
    }

    /// Answers requests to `path` whose query holds every one of `query` with what `responder`
    /// computes from each, as [`Fake::serve_where`] does with a scripted response.
    pub fn serve_where_with<Computed>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        responder: impl Fn(Request) -> Computed + Send + Sync + 'static,
    ) where
        Computed: Future<Output = Response> + Send + 'static,
    {
        let responder: Responder = Arc::new(move |request| Box::pin(responder(request)));

        self.route(path, query, Answer::Computed(responder));
    }

    /// Answers each request to `path` with what `responder` computes from it, in place of
    /// what it answered them with before, as [`Fake::serve`] does with a scripted response.
    pub fn serve_with<Computed>(
        &self,
        path: &str,
        responder: impl Fn(Request) -> Computed + Send + Sync + 'static,
    ) where
        Computed: Future<Output = Response> + Send + 'static,
    {
        self.serve_where_with(path, &[], responder);
    }

    /// Answers requests to `path` whose query holds every one of `query` with `answer`.
    fn route(&self, path: &str, query: &[(&str, &str)], answer: Answer) {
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
            answer,
        });
    }

    /// Answers requests to `path` with `response`, as [`Fake::serve_where`] does with no
    /// query parameters to match.
    pub fn serve(&self, path: &str, response: Response) {
        self.serve_where(path, &[], response);
    }

    /// Answers the next `count` requests, whatever they ask, with `response`, ahead of what's
    /// scripted, as an API that's down or rate limiting for a while does.
    pub fn serve_next(&self, count: usize, response: &Response) {
        let mut script = self.script.lock().expect("the script isn't poisoned");

        script
            .ahead
            .extend(std::iter::repeat_n(response, count).cloned());
    }

    /// The requests it has answered, with the status of each answer, in the order it answered
    /// them.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.script
            .lock()
            .expect("the script isn't poisoned")
            .exchanges
            .clone()
    }

    /// The requests it has answered, in the order it answered them.
    pub fn requests(&self) -> Vec<Request> {
        self.exchanges()
            .into_iter()
            .map(|exchange| exchange.request)
            .collect()
    }
}
