//! 测试用 HTTP 服务：按路径返回内容，可注入 500、指定状态码、404、重定向、按请求次数变化的内容、只给浏览器的网页、
//! 阻塞点与下发的 Cookie，记下各路径最近一次请求带的请求头。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use hs_m3u8_core::Url;
use tokio::sync::Notify;

enum Entry {
    Body(Vec<u8>),
    /// 放入后的第 n 次请求返回第 n 个，之后一直返回最后一个
    Sequence(Vec<Vec<u8>>),
    /// 放入后的第 n 次请求重定向到第 n 个地址，之后一直是最后一个；地址为相对服务根的路径，或带协议的完整地址
    Redirect(Vec<String>),
    Status(StatusCode),
    /// 返回该状态并带 Retry-After 头
    RetryAfter(StatusCode, String),
    /// 请求的 Accept 不以 `text/html` 开头时回 406；不理 Range
    Navigation(Vec<u8>, &'static str),
    /// 首次只接受网页导航，之后按 Accept 返回两份不同的内容。
    VaryAccept(Vec<u8>, Vec<u8>),
}

/// 收到请求后先通知测试，再等测试放行。
#[derive(Default)]
pub(crate) struct Gate {
    pub arrived: Notify,
    pub release: Notify,
}
#[derive(Default)]
struct ServerState {
    entries: Mutex<HashMap<String, Entry>>,
    hits: Mutex<HashMap<String, usize>>,
    /// 路径 → 还要返回 500 的次数
    failures: Mutex<HashMap<String, usize>>,
    gates: Mutex<HashMap<String, Arc<Gate>>>,
    /// 所有请求都必须带的请求头
    required_header: Mutex<Option<(String, String)>>,
    /// 路径 → 响应下发的 Set-Cookie
    set_cookies: Mutex<HashMap<String, String>>,
    /// 路径 → 最近一次请求带的请求头
    received: Mutex<HashMap<String, HeaderMap>>,
}

pub(crate) struct Server {
    base: Url,
    state: Arc<ServerState>,
    /// 接受连接的任务
    serving: tokio::task::JoinHandle<()>,
}

impl Server {
    pub(crate) async fn start() -> Server {
        let state = Arc::new(ServerState::default());
        let app = axum::Router::new()
            .fallback(serve)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server {
            base,
            state,
            serving,
        }
    }

    /// 停止服务：返回时监听已关闭，之后的连接被拒绝；已建立的连接不受影响。
    pub(crate) async fn stop(self) {
        self.serving.abort();
        assert!(self.serving.await.unwrap_err().is_cancelled());
    }

    pub(crate) fn url(&self, path: &str) -> Url {
        self.base.join(path).unwrap()
    }

    pub(crate) fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        let entry = Entry::Body(body.into());
        self.state
            .entries
            .lock()
            .unwrap()
            .insert(path.into(), entry);
    }

    pub(crate) fn vary_accept(&self, path: &str, navigation: &[u8], other: &[u8]) {
        self.insert_counted(path, Entry::VaryAccept(navigation.to_vec(), other.to_vec()));
    }

    /// 依次返回 `bodies`：放入后的第 n 次请求得到第 n 个，之后一直是最后一个。
    pub(crate) fn put_sequence(&self, path: &str, bodies: Vec<impl Into<Vec<u8>>>) {
        let entry = Entry::Sequence(bodies.into_iter().map(Into::into).collect());
        self.insert_counted(path, entry);
    }

    /// 之后请求该路径时，Accept 以 `text/html` 开头的回 `body`，其余回 406。
    pub(crate) fn put_navigation(&self, path: &str, body: impl Into<Vec<u8>>, mime: &'static str) {
        let entry = Entry::Navigation(body.into(), mime);
        self.state
            .entries
            .lock()
            .unwrap()
            .insert(path.into(), entry);
    }

    /// 之后请求该路径返回 404。
    pub(crate) fn remove(&self, path: &str) {
        self.state.entries.lock().unwrap().remove(path);
    }

    pub(crate) fn redirect(&self, from: &str, to: &str) {
        self.redirect_sequence(from, vec![to.into()]);
    }

    /// 放入后第 n 次请求 `from` 重定向到 `targets` 的第 n 个，之后一直是最后一个。
    pub(crate) fn redirect_sequence(&self, from: &str, targets: Vec<String>) {
        self.insert_counted(from, Entry::Redirect(targets));
    }

    /// 放入按请求次数变化的内容，请求次数从此刻重新计。
    fn insert_counted(&self, path: &str, entry: Entry) {
        let mut entries = self.state.entries.lock().unwrap();
        self.state.hits.lock().unwrap().remove(path);
        entries.insert(path.into(), entry);
    }

    /// 之后请求该路径返回 `status`。
    pub(crate) fn status(&self, path: &str, status: StatusCode) {
        let entry = Entry::Status(status);
        self.state
            .entries
            .lock()
            .unwrap()
            .insert(path.into(), entry);
    }

    /// 之后请求该路径返回 `status`，并带 `Retry-After: <retry_after>`。
    pub(crate) fn status_retry_after(&self, path: &str, status: StatusCode, retry_after: &str) {
        let entry = Entry::RetryAfter(status, retry_after.into());
        self.state
            .entries
            .lock()
            .unwrap()
            .insert(path.into(), entry);
    }

    pub(crate) fn fail(&self, path: &str, times: usize) {
        self.state
            .failures
            .lock()
            .unwrap()
            .insert(path.into(), times);
    }

    pub(crate) fn gate(&self, path: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        self.state
            .gates
            .lock()
            .unwrap()
            .insert(path.into(), gate.clone());
        gate
    }

    pub(crate) fn ungate(&self, path: &str) {
        let gate = self.state.gates.lock().unwrap().remove(path).unwrap();
        gate.release.notify_one();
    }

    /// `path` 的响应下发 `set_cookie`。
    pub(crate) fn set_cookie(&self, path: &str, set_cookie: &str) {
        self.state
            .set_cookies
            .lock()
            .unwrap()
            .insert(path.into(), set_cookie.into());
    }

    /// `path` 最近一次请求带的请求头 `name`；没有请求过或没带时为 None。
    pub(crate) fn received(&self, path: &str, name: &str) -> Option<String> {
        let received = self.state.received.lock().unwrap();
        let value = received.get(path)?.get(name)?;
        Some(value.to_str().unwrap().to_owned())
    }

    pub(crate) fn require_header(&self, name: &str, value: &str) {
        *self.state.required_header.lock().unwrap() = Some((name.into(), value.into()));
    }

    pub(crate) fn hits(&self, path: &str) -> usize {
        self.state
            .hits
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

async fn serve(State(state): State<Arc<ServerState>>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/').to_owned();
    let hits = {
        let mut all = state.hits.lock().unwrap();
        let hits = all.entry(path.clone()).or_default();
        *hits += 1;
        *hits
    };
    state
        .received
        .lock()
        .unwrap()
        .insert(path.clone(), headers.clone());

    if let Some((name, value)) = state.required_header.lock().unwrap().clone()
        && headers.get(&name).and_then(|v| v.to_str().ok()) != Some(&value)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let gate = state.gates.lock().unwrap().get(&path).cloned();
    if let Some(gate) = gate {
        gate.arrived.notify_one();
        gate.release.notified().await;
    }
    if let Some(left) = state.failures.lock().unwrap().get_mut(&path)
        && *left > 0
    {
        *left -= 1;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let navigation = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.starts_with("text/html"));
    let nth = |len: usize| (hits - 1).min(len - 1);
    let body = match state.entries.lock().unwrap().get(&path) {
        None => return StatusCode::NOT_FOUND.into_response(),
        Some(Entry::Status(status)) => return status.into_response(),
        Some(Entry::RetryAfter(status, value)) => {
            return (*status, [(header::RETRY_AFTER, value.clone())]).into_response();
        }
        Some(Entry::Redirect(targets)) => {
            let to = &targets[nth(targets.len())];
            let location = if to.contains("://") {
                to.clone()
            } else {
                format!("/{to}")
            };
            return (StatusCode::FOUND, [(header::LOCATION, location)]).into_response();
        }
        Some(Entry::VaryAccept(page, other)) => {
            if navigation {
                page.clone()
            } else if hits == 1 {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            } else {
                other.clone()
            }
        }
        Some(Entry::Navigation(body, mime)) => {
            if !navigation {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            return ([(header::CONTENT_TYPE, *mime)], body.clone()).into_response();
        }
        Some(Entry::Body(body)) => body.clone(),
        Some(Entry::Sequence(bodies)) => bodies[nth(bodies.len())].clone(),
    };
    if let Some(set_cookie) = state.set_cookies.lock().unwrap().get(&path) {
        return ([(header::SET_COOKIE, set_cookie.clone())], body).into_response();
    }
    match headers.get(header::RANGE).and_then(|r| r.to_str().ok()) {
        None => body.into_response(),
        Some(range) => {
            let (start, end) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .unwrap();
            // 没写终点即到末尾
            let last = || body.len() - 1;
            let end = if end.is_empty() {
                last()
            } else {
                end.parse().unwrap()
            };
            let start: usize = start.parse().unwrap();
            let content_range = format!("bytes {start}-{end}/{}", body.len());
            (
                StatusCode::PARTIAL_CONTENT,
                [(header::CONTENT_RANGE, content_range)],
                body[start..=end].to_vec(),
            )
                .into_response()
        }
    }
}
