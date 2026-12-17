//! Operations: security headers on every response, request metrics and the optional `/metrics` endpoint.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::routes::AppState;

/// Counters shared by all requests (cheap atomics, no locks on the hot path).
pub struct Metrics {
    started: Instant,
    by_class: [AtomicU64; 6], // 1xx..5xx and "other"
    in_flight: AtomicI64,
    duration_micros: AtomicU64,
    requests: AtomicU64,
    rejected: AtomicU64,          // 401 / 403 / 429
    client_closed: AtomicU64,     // the client went away before the response (nginx would log 499)
    overloaded: AtomicU64,        // write requests refused with 503 (limits)
    timeouts_idle: AtomicU64,     // request bodies that stopped sending
    timeouts_deadline: AtomicU64, // requests that hit their deadline
    next_id: AtomicU64,
    active: Mutex<HashMap<u64, Active>>,
}

/// A request that is being served right now (for `/metrics/requests` and the oldest-request gauge).
struct Active {
    started: Instant,
    method: String,
    user: String,
    path: String,
    ua: String,
}

/// What the access log and the request list say about a request.
struct ReqInfo {
    method: String,
    user: String,
    path: String,
    ua: String,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            by_class: Default::default(),
            in_flight: AtomicI64::new(0),
            duration_micros: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            client_closed: AtomicU64::new(0),
            overloaded: AtomicU64::new(0),
            timeouts_idle: AtomicU64::new(0),
            timeouts_deadline: AtomicU64::new(0),
            next_id: AtomicU64::new(0),
            active: Mutex::new(HashMap::new()),
        }
    }
}

/// Keeps the in-flight gauge right even when the client goes away and the request future is dropped
/// (aborted uploads/downloads): without the guard each abort would leak one count. Also writes the access log line.
struct InFlight {
    m: Arc<Metrics>,
    id: u64,
    info: ReqInfo,
    started: Instant,
    done: bool,
}

impl InFlight {
    fn new(m: Arc<Metrics>, info: ReqInfo) -> Self {
        m.in_flight.fetch_add(1, Ordering::Relaxed);
        let id = m.next_id.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        m.active.lock().unwrap().insert(
            id,
            Active {
                started,
                method: info.method.clone(),
                user: info.user.clone(),
                path: info.path.clone(),
                ua: info.ua.clone(),
            },
        );
        Self {
            m,
            id,
            info,
            started,
            done: false,
        }
    }

    fn access_log(&self, status: u16) {
        tracing::info!(
            target: "access",
            method = %self.info.method,
            path = %self.info.path,
            user = %self.info.user,
            ua = %self.info.ua,
            status,
            ms = self.started.elapsed().as_millis() as u64,
            "request"
        );
    }

    fn finish(mut self, status: StatusCode) {
        self.m.record(status, self.started.elapsed());
        self.access_log(status.as_u16());
        self.done = true;
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.m.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.m.active.lock().unwrap().remove(&self.id);
        if !self.done {
            // cancelled before a response existed: count it under "other" so the totals still add up
            self.m.by_class[5].fetch_add(1, Ordering::Relaxed);
            self.m.client_closed.fetch_add(1, Ordering::Relaxed);
            self.m.requests.fetch_add(1, Ordering::Relaxed);
            self.m
                .duration_micros
                .fetch_add(self.started.elapsed().as_micros() as u64, Ordering::Relaxed);
            self.access_log(499);
        }
    }
}

impl Metrics {
    /// Seconds since the server started.
    pub fn uptime_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    fn record(&self, status: StatusCode, took: std::time::Duration) {
        let class = match status.as_u16() / 100 {
            c @ 1..=5 => (c - 1) as usize,
            _ => 5,
        };
        self.by_class[class].fetch_add(1, Ordering::Relaxed);
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.duration_micros
            .fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        if matches!(status.as_u16(), 401 | 403 | 429) {
            self.rejected.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Prometheus text format of the counters (the caller appends database gauges).
    pub fn render(&self) -> String {
        let mut s = String::new();
        let line = |s: &mut String, help: &str, ty: &str, name: &str, labels: &str, v: String| {
            if !help.is_empty() {
                s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {ty}\n"));
            }
            s.push_str(&format!("{name}{labels} {v}\n"));
        };
        for (i, class) in ["1xx", "2xx", "3xx", "4xx", "5xx", "other"]
            .iter()
            .enumerate()
        {
            line(
                &mut s,
                if i == 0 {
                    "HTTP responses by status class."
                } else {
                    ""
                },
                "counter",
                "rustbucket_http_responses_total",
                &format!("{{class=\"{class}\"}}"),
                self.by_class[i].load(Ordering::Relaxed).to_string(),
            );
        }
        line(
            &mut s,
            "Requests currently being served.",
            "gauge",
            "rustbucket_http_requests_in_flight",
            "",
            self.in_flight.load(Ordering::Relaxed).to_string(),
        );
        line(
            &mut s,
            "Total time spent serving requests.",
            "counter",
            "rustbucket_http_request_duration_seconds_sum",
            "",
            format!(
                "{:.6}",
                self.duration_micros.load(Ordering::Relaxed) as f64 / 1e6
            ),
        );
        line(
            &mut s,
            "Requests served.",
            "counter",
            "rustbucket_http_request_duration_seconds_count",
            "",
            self.requests.load(Ordering::Relaxed).to_string(),
        );
        line(
            &mut s,
            "Responses 401/403/429 (failed logins, CSRF, throttling).",
            "counter",
            "rustbucket_http_rejected_total",
            "",
            self.rejected.load(Ordering::Relaxed).to_string(),
        );
        let oldest = self
            .active
            .lock()
            .unwrap()
            .values()
            .map(|a| a.started.elapsed().as_secs_f64())
            .fold(0.0, f64::max);
        line(
            &mut s,
            "Age of the oldest request being served (a stuck request shows up here).",
            "gauge",
            "rustbucket_http_oldest_request_seconds",
            "",
            format!("{oldest:.3}"),
        );
        for (name, help, v) in [
            (
                "rustbucket_http_client_closed_total",
                "Requests the client abandoned before the response (like nginx 499).",
                &self.client_closed,
            ),
            (
                "rustbucket_http_overloaded_total",
                "Write requests answered 503 because of the concurrency limits.",
                &self.overloaded,
            ),
            (
                "rustbucket_http_upload_idle_timeouts_total",
                "Request bodies aborted because no byte arrived in time.",
                &self.timeouts_idle,
            ),
            (
                "rustbucket_http_deadline_timeouts_total",
                "Requests answered 503 because they hit their deadline.",
                &self.timeouts_deadline,
            ),
        ] {
            line(
                &mut s,
                help,
                "counter",
                name,
                "",
                v.load(Ordering::Relaxed).to_string(),
            );
        }
        line(
            &mut s,
            "Seconds since start.",
            "gauge",
            "rustbucket_uptime_seconds",
            "",
            self.started.elapsed().as_secs().to_string(),
        );
        let b = crate::buildinfo::get();
        line(
            &mut s,
            "Build information.",
            "gauge",
            "rustbucket_build_info",
            &format!(
                "{{version=\"{}\",build_date=\"{}\",commit=\"{}\",build_id=\"{}\"}}",
                b.version, b.build_date, b.commit, b.hash
            ),
            "1".into(),
        );
        s
    }
}

fn set_if_absent(h: &mut HeaderMap, name: HeaderName, value: &'static str) {
    if !h.contains_key(&name) {
        h.insert(name, HeaderValue::from_static(value));
    }
}

/// Concurrency limits for write requests, global and per user. A request gets a [`WritePermit`] or a refusal.
pub struct Limits {
    global: Arc<Semaphore>,
    per_user_cap: u32,
    users: Mutex<HashMap<String, u32>>,
}

impl Limits {
    pub fn new(global: u32, per_user: u32) -> Self {
        Self {
            // 0 = no limit
            global: Arc::new(Semaphore::new(if global == 0 {
                Semaphore::MAX_PERMITS
            } else {
                global as usize
            })),
            per_user_cap: per_user,
            users: Mutex::new(HashMap::new()),
        }
    }

    /// Write requests being served now (for `/metrics`), given the configured global limit.
    pub fn busy(&self, global: u32) -> usize {
        if global == 0 {
            0
        } else {
            (global as usize).saturating_sub(self.global.available_permits())
        }
    }

    /// The per-user slot is taken at once (the surplus is refused), the global one may wait a few seconds.
    async fn acquire(self: &Arc<Self>, user: &str) -> Result<WritePermit, ()> {
        let mut permit = WritePermit {
            limits: self.clone(),
            user: None,
            _global: None,
        };
        if self.per_user_cap > 0 && !user.is_empty() {
            let mut m = self.users.lock().unwrap();
            let n = m.entry(user.to_string()).or_insert(0);
            if *n >= self.per_user_cap {
                return Err(());
            }
            *n += 1;
            permit.user = Some(user.to_string());
        }
        match tokio::time::timeout(Duration::from_secs(3), self.global.clone().acquire_owned())
            .await
        {
            Ok(Ok(g)) => {
                permit._global = Some(g);
                Ok(permit)
            }
            _ => Err(()), // dropping `permit` gives the per-user slot back
        }
    }
}

struct WritePermit {
    limits: Arc<Limits>,
    user: Option<String>,
    _global: Option<OwnedSemaphorePermit>,
}

impl Drop for WritePermit {
    fn drop(&mut self) {
        if let Some(u) = self.user.take() {
            let mut m = self.limits.users.lock().unwrap();
            if let Some(n) = m.get_mut(&u) {
                *n -= 1;
                if *n == 0 {
                    m.remove(&u);
                }
            }
        }
    }
}

#[derive(PartialEq)]
enum Kind {
    /// PUT, MKCOL, DELETE, MOVE, COPY, PROPPATCH below /remote.php/
    Write,
    /// PROPFIND, REPORT, SEARCH below /remote.php/
    Query,
    Other,
}

fn classify(method: &str, path: &str) -> Kind {
    if !path.starts_with("/remote.php/") {
        return Kind::Other;
    }
    match method {
        "PUT" | "MKCOL" | "DELETE" | "MOVE" | "COPY" | "PROPPATCH" => Kind::Write,
        "PROPFIND" | "REPORT" | "SEARCH" => Kind::Query,
        _ => Kind::Other,
    }
}

/// The user name a client claims in a Basic `Authorization` header (not checked here: only for limits and logs).
fn basic_user(h: &HeaderMap) -> String {
    h.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b| {
            base64::engine::general_purpose::STANDARD
                .decode(b.trim())
                .ok()
        })
        .map(|raw| {
            let s = String::from_utf8_lossy(&raw);
            s.split(':')
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect()
        })
        .unwrap_or_default()
}

/// Path for logs: capped, and without the one-time secrets some URLs carry.
fn log_path(p: &str) -> String {
    for secret in ["/directEditing/", "/login/v2/flow/"] {
        if let Some(i) = p.find(secret) {
            return format!("{}{}…", &p[..i], secret);
        }
    }
    let mut s: String = p.chars().take(200).collect();
    if p.chars().count() > 200 {
        s.push('…');
    }
    s
}

/// Wraps a request body: when no byte arrives for `idle`, the body ends with an error (the handler removes its temp file).
fn idle_body(body: Body, idle: Duration, m: Arc<Metrics>) -> Body {
    let s = futures_util::stream::unfold(Some(body), move |state| {
        let m = m.clone();
        async move {
            let mut body = state?;
            loop {
                match tokio::time::timeout(idle, body.frame()).await {
                    Err(_) => {
                        m.timeouts_idle.fetch_add(1, Ordering::Relaxed);
                        let e =
                            std::io::Error::new(std::io::ErrorKind::TimedOut, "no data received");
                        return Some((Err(e), None));
                    }
                    Ok(None) => return None,
                    Ok(Some(Err(e))) => return Some((Err(std::io::Error::other(e)), None)),
                    Ok(Some(Ok(frame))) => {
                        if let Ok(data) = frame.into_data() {
                            return Some((Ok(data), Some(body)));
                        } // trailers: skip
                    }
                }
            }
        }
    });
    Body::from_stream(s)
}

fn busy_response(retry_after: u64) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::RETRY_AFTER, retry_after.to_string()),
            (
                header::CONTENT_TYPE,
                "text/plain; charset=utf-8".to_string(),
            ),
        ],
        "server busy, retry later\n",
    )
        .into_response()
}

/// Middleware: write limits and deadlines for the DAV tree, security headers on every response, request counters and access log.
pub async fn layer(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let dav = req.uri().path().starts_with("/remote.php/");
    let https = st
        .config
        .base_url
        .as_deref()
        .is_some_and(|u| u.starts_with("https://"));
    let method = req.method().as_str().to_string();
    let kind = classify(&method, req.uri().path());
    let user = basic_user(req.headers());
    let info = ReqInfo {
        method: method.clone(),
        user: user.clone(),
        path: log_path(req.uri().path()),
        ua: req
            .headers()
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect(),
    };
    let uploads_move = method == "MOVE" && req.uri().path().starts_with("/remote.php/dav/uploads/");
    let guard = InFlight::new(st.metrics.clone(), info);

    let mut _permit = None;
    let mut refused = None;
    if kind == Kind::Write {
        match st.limits.acquire(&user).await {
            Ok(p) => _permit = Some(p),
            Err(()) => {
                st.metrics.overloaded.fetch_add(1, Ordering::Relaxed);
                refused = Some(busy_response(5));
            }
        }
        if refused.is_none() && method == "PUT" && st.config.upload_idle_secs > 0 {
            let idle = Duration::from_secs(st.config.upload_idle_secs);
            let (parts, body) = req.into_parts();
            req = Request::from_parts(parts, idle_body(body, idle, st.metrics.clone()));
        }
    }
    let deadline = match (&kind, st.config.query_timeout_secs) {
        (_, 0) => None,
        (Kind::Query, s) => Some(Duration::from_secs(s)),
        (Kind::Write, s) if method != "PUT" && !uploads_move => Some(Duration::from_secs(s * 5)),
        _ => None,
    };
    let mut resp = match refused {
        Some(r) => r,
        None => match deadline {
            Some(d) => match tokio::time::timeout(d, next.run(req)).await {
                Ok(r) => r,
                Err(_) => {
                    st.metrics.timeouts_deadline.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(method, path = %guard.info.path, user, "request hit its deadline");
                    busy_response(30)
                }
            },
            None => next.run(req).await,
        },
    };
    guard.finish(resp.status());
    let h = resp.headers_mut();
    set_if_absent(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set_if_absent(h, header::REFERRER_POLICY, "no-referrer");
    set_if_absent(h, header::X_FRAME_OPTIONS, "SAMEORIGIN");
    set_if_absent(
        h,
        HeaderName::from_static("x-robots-tag"),
        "noindex, nofollow",
    );
    set_if_absent(
        h,
        HeaderName::from_static("x-permitted-cross-domain-policies"),
        "none",
    );
    if dav {
        // anything served from the DAV tree (user uploads!) must never run as a page of this site
        set_if_absent(
            h,
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        );
    }
    if https {
        set_if_absent(
            h,
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=15552000; includeSubDomains",
        );
    }
    resp
}

fn authorize(st: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(token) = st.config.metrics_token.as_deref().filter(|t| !t.is_empty()) else {
        return Err(StatusCode::NOT_FOUND.into_response());
    };
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if !crate::login::ct_eq(given, token) {
        return Err((
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "unauthorized",
        )
            .into_response());
    }
    Ok(())
}

/// `GET /metrics/requests` (same token): the requests being served now, oldest first, one per line:
/// age in seconds, method, claimed user, path, user agent (tab separated).
pub async fn requests(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&st, &headers) {
        return r;
    }
    let mut rows: Vec<(f64, String)> = st
        .metrics
        .active
        .lock()
        .unwrap()
        .values()
        .map(|a| {
            let age = a.started.elapsed().as_secs_f64();
            (
                age,
                format!("{age:.1}\t{}\t{}\t{}\t{}\n", a.method, a.user, a.path, a.ua),
            )
        })
        .collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    let body: String = rows.into_iter().take(200).map(|r| r.1).collect();
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// `GET /metrics` with `Authorization: Bearer <RUSTBUCKET_METRICS_TOKEN>`; 404 while no token is configured.
pub async fn metrics(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(r) = authorize(&st, &headers) {
        return r;
    }
    let mut body = st.metrics.render();
    let count = |sql: &'static str| {
        let pool = st.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap_or(-1)
        }
    };
    for (name, help, v) in [
        (
            "rustbucket_users",
            "Accounts.",
            count("SELECT COUNT(*) FROM users").await,
        ),
        (
            "rustbucket_files",
            "Indexed files and folders.",
            count("SELECT COUNT(*) FROM file_cache WHERE path <> ''").await,
        ),
        (
            "rustbucket_shares",
            "Shares.",
            count("SELECT COUNT(*) FROM shares").await,
        ),
        (
            "rustbucket_trash_items",
            "Items in all trash bins.",
            count("SELECT COUNT(*) FROM trash_items").await,
        ),
        (
            "rustbucket_web_sessions",
            "Browser sessions.",
            count("SELECT COUNT(*) FROM web_sessions").await,
        ),
        (
            "rustbucket_app_passwords",
            "App passwords (connected devices).",
            count("SELECT COUNT(*) FROM app_passwords").await,
        ),
    ] {
        body.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n"
        ));
    }
    body.push_str(&format!(
        "# HELP rustbucket_write_requests_busy Write requests holding a slot of the global limit.\n# TYPE rustbucket_write_requests_busy gauge\nrustbucket_write_requests_busy {}\n",
        st.limits.busy(st.config.write_limit)
    ));
    body.push_str(&format!(
        "# HELP rustbucket_data_free_bytes Free space on the data volume.\n# TYPE rustbucket_data_free_bytes gauge\nrustbucket_data_free_bytes {}\n# HELP rustbucket_db_pool_connections Open database connections.\n# TYPE rustbucket_db_pool_connections gauge\nrustbucket_db_pool_connections {}\n",
        st.store.free_bytes(),
        st.pool.size()
    ));
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

pub fn shared() -> Arc<Metrics> {
    Arc::new(Metrics::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_request_does_not_leak_the_in_flight_gauge() {
        let m = shared();
        let info = || ReqInfo {
            method: "GET".into(),
            user: String::new(),
            path: "/x".into(),
            ua: String::new(),
        };
        let a = InFlight::new(m.clone(), info());
        let b = InFlight::new(m.clone(), info());
        assert_eq!(m.in_flight.load(Ordering::Relaxed), 2);
        a.finish(StatusCode::OK);
        drop(b); // the client went away mid-request
        assert_eq!(m.in_flight.load(Ordering::Relaxed), 0);
        assert_eq!(m.requests.load(Ordering::Relaxed), 2);
        let text = m.render();
        assert!(text.contains("rustbucket_http_responses_total{class=\"2xx\"} 1"));
        assert!(text.contains("rustbucket_http_responses_total{class=\"other\"} 1"));
        assert!(text.contains("rustbucket_http_requests_in_flight 0"));
        assert!(text.contains("rustbucket_http_client_closed_total 1"));
        assert!(text.contains("rustbucket_http_oldest_request_seconds 0.000"));
    }

    #[test]
    fn classify_and_redact() {
        assert!(classify("PUT", "/remote.php/dav/files/a/x") == Kind::Write);
        assert!(classify("PROPFIND", "/remote.php/dav/files/a") == Kind::Query);
        assert!(classify("GET", "/remote.php/dav/files/a/x") == Kind::Other);
        assert!(classify("PUT", "/index.php/x") == Kind::Other);
        assert_eq!(
            log_path("/apps/files/directEditing/SECRET"),
            "/apps/files/directEditing/…"
        );
        assert!(log_path(&"a".repeat(500)).chars().count() <= 201);
    }

    #[tokio::test]
    async fn write_limits_per_user_and_global() {
        let l = Arc::new(Limits::new(2, 1));
        let a = l.acquire("alice").await.unwrap();
        assert!(l.acquire("alice").await.is_err(), "per-user cap");
        let b = l.acquire("bob").await.unwrap();
        assert_eq!(l.busy(2), 2);
        drop(a);
        drop(b);
        assert_eq!(l.busy(2), 0);
        assert!(l.acquire("alice").await.is_ok(), "slot given back");
        assert!(l.users.lock().unwrap().is_empty() || l.users.lock().unwrap().len() <= 1);
    }

    #[tokio::test]
    async fn an_idle_body_ends_with_an_error() {
        use http_body_util::BodyExt;
        let m = shared();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<&'static str, std::io::Error>>(1);
        let body = Body::from_stream(tokio_stream_like(rx));
        let mut b = idle_body(body, Duration::from_millis(100), m.clone());
        tx.send(Ok("abc")).await.unwrap();
        assert_eq!(
            b.frame().await.unwrap().unwrap().into_data().unwrap(),
            "abc"
        );
        assert!(b.frame().await.unwrap().is_err(), "no byte for 100 ms");
        assert_eq!(m.timeouts_idle.load(Ordering::Relaxed), 1);
    }

    fn tokio_stream_like(
        rx: tokio::sync::mpsc::Receiver<Result<&'static str, std::io::Error>>,
    ) -> impl futures_util::Stream<Item = Result<&'static str, std::io::Error>> {
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) })
    }
}
