//! Request limits: a client that vanishes or stalls mid-upload leaves nothing behind and holds no slot;
//! write concurrency is capped per user (503 + Retry-After); stuck requests are visible in /metrics.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rustbucket::config::Config;
use rustbucket::db;
use rustbucket::routes::{AppState, router};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Env {
    _dir: tempfile::TempDir,
    addr: SocketAddr,
    tmp: std::path::PathBuf,
}

async fn env(cfg: impl FnOnce(&mut Config)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let pool = db::connect(&format!("sqlite://{}", dir.path().join("t.db").display()))
        .await
        .unwrap();
    db::migrate(&pool).await.unwrap();
    for u in ["alice", "bob"] {
        db::create_user(&pool, u, u, &format!("pw-{u}"), false)
            .await
            .unwrap();
    }
    let data = dir.path().join("data");
    let mut c = Config {
        data_dir: data.clone(),
        metrics_token: Some("tok".into()),
        ..Config::default()
    };
    cfg(&mut c);
    let app = router(AppState::new(pool, Arc::new(c)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Env {
        _dir: dir,
        addr,
        tmp: data.join("alice").join("tmp"),
    }
}

fn basic(u: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{u}:pw-{u}"))
}

/// PUT headers announcing `len` bytes, then `sent` bytes of body; the connection stays open.
async fn start_put(e: &Env, user: &str, name: &str, len: usize, sent: usize) -> TcpStream {
    let mut s = TcpStream::connect(e.addr).await.unwrap();
    let head = format!(
        "PUT /remote.php/dav/files/{user}/{name} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Basic {}\r\nContent-Length: {len}\r\n\r\n",
        basic(user)
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(&vec![b'x'; sent]).await.unwrap();
    s.flush().await.unwrap();
    s
}

async fn get(e: &Env, path: &str, auth: &str) -> (u16, String, String) {
    let mut s = TcpStream::connect(e.addr).await.unwrap();
    s.write_all(
        format!("GET {path} HTTP/1.0\r\nHost: x\r\nAuthorization: {auth}\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    parse(&buf)
}

fn parse(buf: &str) -> (u16, String, String) {
    let (head, body) = buf.split_once("\r\n\r\n").unwrap_or((buf, ""));
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head.to_string(), body.to_string())
}

async fn metric(e: &Env, name: &str) -> f64 {
    let (_, _, body) = get(e, "/metrics", "Bearer tok").await;
    body.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no metric {name}"))
        .parse()
        .unwrap()
}

fn files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}

async fn until(what: &str, mut f: impl AsyncFnMut() -> bool) {
    for _ in 0..100 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn a_client_that_drops_mid_put_leaves_no_temp_file_and_no_request() {
    let e = env(|_| {}).await;
    let s = start_put(&e, "alice", "big.bin", 1_000_000, 5000).await;
    until("temp file appears", async || files(&e.tmp) == 1).await;
    drop(s); // network gone
    until("temp file removed", async || files(&e.tmp) == 0).await;
    until("request gone", async || {
        metric(&e, "rustbucket_http_requests_in_flight").await == 1.0
    })
    .await; // only the /metrics call itself
    // the abort may be seen as an aborted body (400) or a dropped request (499): either way it is counted
    assert!(
        metric(&e, "rustbucket_http_client_closed_total").await
            + metric(&e, "rustbucket_http_responses_total{class=\"4xx\"}").await
            >= 1.0
    );
    // nothing half-written became a file
    let (st, _, _) = get(
        &e,
        "/remote.php/dav/files/alice/big.bin",
        &format!("Basic {}", basic("alice")),
    )
    .await;
    assert_eq!(st, 404);
}

#[tokio::test]
async fn a_stalled_upload_is_aborted_after_the_idle_time() {
    let e = env(|c| c.upload_idle_secs = 1).await;
    let mut s = start_put(&e, "alice", "slow.bin", 1_000_000, 100).await;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut buf))
        .await
        .expect("server must answer after the idle time")
        .unwrap();
    let (st, _, _) = parse(&String::from_utf8_lossy(&buf));
    assert!(st == 400 || st == 408, "got {st}");
    assert_eq!(files(&e.tmp), 0, "temp file removed");
    assert_eq!(
        metric(&e, "rustbucket_http_upload_idle_timeouts_total").await,
        1.0
    );
}

#[tokio::test]
async fn writes_are_capped_per_user_with_503_and_retry_after() {
    let e = env(|c| c.write_limit_per_user = 1).await;
    let s1 = start_put(&e, "alice", "a.bin", 1_000_000, 10).await;
    until("first upload is being served", async || files(&e.tmp) == 1).await;
    // second write of the same user: refused at once
    let mut s2 = start_put(&e, "alice", "b.bin", 3, 3).await;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s2.read_to_end(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (st, head, _) = parse(&String::from_utf8_lossy(&buf));
    assert_eq!(st, 503);
    assert!(head.to_ascii_lowercase().contains("retry-after: 5"));
    // another user is not affected
    let mut s3 = start_put(&e, "bob", "c.bin", 3, 3).await;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s3.read_to_end(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parse(&String::from_utf8_lossy(&buf)).0, 201);
    assert_eq!(metric(&e, "rustbucket_http_overloaded_total").await, 1.0);
    drop(s1);
    // the slot is free again once the stalled upload is gone
    until("slot free", async || {
        let mut s = start_put(&e, "alice", "d.bin", 3, 3).await;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        parse(&String::from_utf8_lossy(&buf)).0 == 201
    })
    .await;
}

#[tokio::test]
async fn a_stuck_request_shows_up_in_metrics_and_the_request_list() {
    let e = env(|_| {}).await;
    let _s = start_put(&e, "alice", "stuck.bin", 1_000_000, 10).await;
    until("listed", async || {
        get(&e, "/metrics/requests", "Bearer tok")
            .await
            .2
            .contains("stuck.bin")
    })
    .await;
    let (st, _, body) = get(&e, "/metrics/requests", "Bearer tok").await;
    assert_eq!(st, 200);
    let line = body.lines().find(|l| l.contains("stuck.bin")).unwrap();
    let f: Vec<&str> = line.split('\t').collect();
    assert_eq!((f[1], f[2]), ("PUT", "alice"));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(metric(&e, "rustbucket_http_oldest_request_seconds").await >= 1.0);
    assert_eq!(get(&e, "/metrics/requests", "Bearer nope").await.0, 401);
}
