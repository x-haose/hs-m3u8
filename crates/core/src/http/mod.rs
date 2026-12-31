//! 带重试、超时、取消、限速、全局并发上限与请求回调的 HTTP 请求：下载与认地址用的 GET，调用接口用的各种方法。

mod browser;
mod classify;
mod client;
mod speed;

use std::collections::HashSet;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use hs_m3u8_hls::ByteRange;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_ENCODING, AGE, CONTENT_RANGE, CONTENT_TYPE, DATE, HeaderMap, IF_RANGE, RANGE,
    RETRY_AFTER,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use self::classify::{classify, is_http2_protocol_error};
use self::client::{Clients, Cookies};
use self::speed::Pace;
pub(crate) use self::speed::Transfer;
pub(crate) use self::speed::{SpeedLimit, SpeedLimits};
use crate::cookies::Provider;
use crate::hooks::{HookKind, Hooks, Purpose, RequestParts, run_hook};
use crate::request::{
    Body, Method, RetryPolicy, Source, Timeouts, check_header, check_scheme, cookie_pairs,
    is_content_type,
};
use crate::{Error, FetchFailure, HttpErrorKind, IntegrityFailure};

/// 一次尝试的时限，见 [`crate::Timeouts`]：都有连接超时与读空闲超时，`Request` 另限整次尝试的时长。等限速（见
/// [`SpeedLimits`]）的时间不算，但不知道响应体长度时算进整次尝试的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deadline {
    /// 从发出到读完不超过 [`crate::Timeouts::request`]：播放列表、key、init 段、分片、认出地址与取回小资源的请求
    Request,
    /// 不限整次尝试的时长，卡住靠读空闲超时判断：文件任务的请求，响应体大小由来源决定
    Idle,
}

/// 收到重定向（3xx）时怎么办。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redirects {
    /// 跟随，至多 10 次
    Follow,
    /// 不跟随，3xx 作为响应返回
    Return,
}

/// 请求占哪一份引擎名额（见 [`Permits`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permit {
    /// 不占名额
    Exempt,
    /// 占点播的那份
    Vod,
    /// 占直播的那份
    Live,
}

/// 引擎的请求名额：点播与直播各一份同样大小的，所有任务共享（用途见 [`crate::Engine::new`]）。
pub(crate) struct Permits {
    vod: Arc<Semaphore>,
    live: Arc<Semaphore>,
}

impl Permits {
    /// 每份 `limit` 个；超过 [`Semaphore::MAX_PERMITS`] 的按它算：它远超能同时发出的请求数，同样相当于不限。
    pub(crate) fn new(limit: usize) -> Arc<Permits> {
        let limit = limit.min(Semaphore::MAX_PERMITS);
        Arc::new(Permits {
            vod: Arc::new(Semaphore::new(limit)),
            live: Arc::new(Semaphore::new(limit)),
        })
    }
}

pub(crate) struct Http {
    pub(crate) local: Option<crate::local::Manifest>,
    clients: Clients,
    /// 附加到所有请求的请求头（调用方给的，Cookie 与 Authorization 除外）
    headers: Vec<(String, String)>,
    /// 调用方给的 Authorization，只附加到与来源地址同源（协议、主机、端口都相同）的请求
    credentials: Vec<(String, String)>,
    /// 来源地址的源
    source: url::Origin,
    retry: RetryPolicy,
    hooks: Arc<dyn Hooks>,
    /// 引擎内所有任务共享；占名额的每次尝试从调用 `on_request` 回调到读完响应体占用一个
    requests: Arc<Permits>,
    limits: SpeedLimits,
    timeouts: Timeouts,
    deadline: Deadline,
    /// 请求的进展报给它（任务的进度）；探测、认出地址、取回小资源与调用接口时为 None
    observer: Option<Arc<dyn Observer>>,
    /// 单个文件的所有范围与重试沿用首个成功响应的请求方式，避免拼接随 Accept 改变的内容。
    file_navigation: OnceLock<bool>,
    /// 已发出（或正要发出）、响应体还没读完的请求数；等限速、等引擎名额的不算
    in_flight: Arc<AtomicUsize>,
    /// 下一次退避的 [`RetryWaiting::id`]
    next_wait: AtomicU64,
    jitter: std::hash::RandomState,
}

/// 请求的进展，报给任务的进度。在请求所在的任务里调用，要快、不阻塞。
pub(crate) trait Observer: Send + Sync {
    /// 读到一块响应体，`len` 为它的字节数
    fn received(&self, len: u64);
    /// 一次请求失败后开始退避、等着重试
    fn retry_waiting(&self, wait: &RetryWaiting);
    /// `retry_waiting` 报过的 `wait` 结束：接着重试，或被取消
    fn retry_waited(&self, wait: &RetryWaiting);
}

/// 一次退避。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetryWaiting {
    /// 同一个 [`Http`] 的各次退避里唯一
    pub id: u64,
    pub purpose: Purpose,
    /// 这次失败
    pub failure: FetchFailure,
    /// 接着是第几次重试，从 1 起
    pub retry: u32,
    /// 退避多久
    pub delay: Duration,
}

/// 一次退避：建立时报 [`Observer::retry_waiting`]，结束（含被取消时丢弃）时报 [`Observer::retry_waited`]。
struct RetryWait<'a> {
    observer: &'a dyn Observer,
    wait: RetryWaiting,
}

impl<'a> RetryWait<'a> {
    fn new(observer: &'a dyn Observer, wait: RetryWaiting) -> Self {
        observer.retry_waiting(&wait);
        RetryWait { observer, wait }
    }
}

impl Drop for RetryWait<'_> {
    fn drop(&mut self) {
        self.observer.retry_waited(&self.wait);
    }
}

/// 一次成功的请求。
pub(crate) struct Response {
    /// 跟随重定向之后的最终地址
    pub url: Url,
    /// 服务器的当前时刻，见 [`Streaming::server_time`]
    pub server_time: SystemTime,
    pub body: Vec<u8>,
}

pub(crate) enum MediaReader<'a> {
    Remote(&'a mut Streaming),
    Local(&'a mut crate::local::Reader<'a>),
}

impl MediaReader<'_> {
    pub(crate) async fn read_into(
        &mut self,
        body: &mut Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<usize, Error> {
        match self {
            Self::Remote(stream) => stream.read_into(body, cancel).await,
            Self::Local(file) => file.read_into(body, cancel).await,
        }
    }
}

impl Response {
    async fn read(
        self,
        limit: Option<u64>,
        purpose: Purpose,
        range: Option<ByteRange>,
        mut reader: MediaReader<'_>,
        cancel: &CancellationToken,
    ) -> Result<Response, Error> {
        let Self {
            url: final_url,
            server_time,
            mut body,
        } = self;
        let wrong_range = |expected: u64, found: usize| Error::Integrity {
            url: Box::new(final_url.clone()),
            kind: IntegrityFailure::RangeLength { expected, found },
        };
        loop {
            let len = body.len() as u64;
            if let Some(r) = range
                && len > r.length
            {
                return Err(wrong_range(r.length, body.len()));
            }
            if let Some(limit) = limit
                && len > limit
            {
                return Err(Error::ResponseTooLarge {
                    url: Box::new(final_url),
                    purpose,
                    limit,
                });
            }
            if reader.read_into(&mut body, cancel).await? == 0 {
                break;
            }
        }
        if let Some(r) = range
            && body.len() as u64 != r.length
        {
            return Err(wrong_range(r.length, body.len()));
        }
        Ok(Response {
            url: final_url,
            server_time,
            body,
        })
    }
}

impl Http {
    /// 访问 `source` 的客户端（`source.http` 已校验过，见 [`crate::HttpOptions::validate`]），请求的时限见 `deadline`，
    /// 重定向见 `redirects`。
    pub(crate) fn new(
        source: &Source,
        requests: Arc<Permits>,
        limits: SpeedLimits,
        observer: Option<Arc<dyn Observer>>,
        deadline: Deadline,
        redirects: Redirects,
    ) -> Result<Self, Error> {
        let options = &source.http;
        let is = |name: &str, wanted: &str| name.eq_ignore_ascii_case(wanted);
        let cookies: Box<dyn reqwest::cookie::CookieStore> = match &options.cookies {
            Some(store) => Box::new(Provider(store.clone())),
            None => {
                let jar = reqwest::cookie::Jar::default();
                // 来源是 https 时标 Secure：从 https 会话带来的 Cookie 不经同一主机的 http 地址明文发出
                let attributes = match source.url.scheme() {
                    "https" => "Path=/; Secure",
                    _ => "Path=/",
                };
                for (_, value) in options.headers.iter().filter(|(n, _)| is(n, "cookie")) {
                    for pair in cookie_pairs(value).flatten() {
                        jar.add_cookie_str(&format!("{pair}; {attributes}"), &source.url);
                    }
                }
                Box::new(jar)
            }
        };
        let clients = Clients::new(options, Cookies(cookies), redirects)?;
        let (credentials, headers) = options
            .headers
            .iter()
            .filter(|(name, _)| !is(name, "cookie"))
            .cloned()
            .partition(|(name, _)| is(name, "authorization"));
        Ok(Http {
            local: None,
            clients,
            headers,
            credentials,
            source: source.url.origin(),
            retry: options.retry,
            hooks: source.hooks.clone(),
            requests,
            limits,
            timeouts: options.timeouts,
            deadline,
            observer,
            file_navigation: OnceLock::new(),
            in_flight: Arc::default(),
            next_wait: AtomicU64::new(0),
            jitter: std::hash::RandomState::new(),
        })
    }

    pub(crate) fn without_negotiation(self) -> Self {
        self.file_navigation
            .set(false)
            .expect("取回小资源之前没有发出请求");
        self
    }

    /// GET `url`；`range` 不为空时只取这段字节。失败按 [`Http::retrying`] 重试。
    pub(crate) async fn get(
        &self,
        purpose: Purpose,
        url: &Url,
        range: Option<ByteRange>,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<Response, Error> {
        self.retrying(purpose, url, cancel, || {
            self.get_once(purpose, url, range, permit, cancel)
        })
        .await
    }

    /// 反复做 `attempt`（用途为 `purpose` 的请求）直到成功：可重试的失败（[`Error::retryable`]）按 [`RetryPolicy`] 退避
    /// 后再做，`url` 决定退避的抖动，退避期间报给观察者（见 [`Observer::retry_waiting`]）；服务器要求的等待超过
    /// `max_delay` 时不再重试，错误里带上它要求的等待。
    pub(crate) async fn retrying<T, F>(
        &self,
        purpose: Purpose,
        url: &Url,
        cancel: &CancellationToken,
        attempt: impl FnMut() -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>>,
    {
        self.retrying_from(purpose, url, cancel, &mut 1, attempt)
            .await
    }

    /// 从第 tried 次尝试接着做。分片在下一片到达后才看得出的截断也计入同一次数上限。
    pub(crate) async fn retrying_from<T, F>(
        &self,
        purpose: Purpose,
        url: &Url,
        cancel: &CancellationToken,
        tried: &mut u32,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, Error>>,
    {
        loop {
            match attempt().await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    self.wait_to_retry(purpose, url, error, tried, cancel)
                        .await?;
                }
            }
        }
    }

    /// 用途为 `purpose` 的请求 `url` 第 `tried` 次尝试以 `error` 失败之后：可重试（[`Error::retryable`]）、次数没用完
    /// （[`RetryPolicy::attempts`]）且服务器要求的等待不超过 `max_delay` 时，按 [`RetryPolicy`] 退避（报给观察者，见
    /// [`Observer::retry_waiting`]）、`tried` 加一，返回 Ok 让调用方再试；否则返回 `error`。退避中取消报
    /// [`Error::Cancelled`]。
    pub(crate) async fn wait_to_retry(
        &self,
        purpose: Purpose,
        url: &Url,
        error: Error,
        tried: &mut u32,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let asked = error.retry_after().unwrap_or_default();
        if !error.retryable() || *tried >= self.retry.attempts.get() || asked > self.retry.max_delay
        {
            return Err(error);
        }
        let delay = self.backoff(url, *tried).max(asked);
        // 本地文件被占用可由调用方重试，不参与网络退避。
        let Some(failure) = error.missable() else {
            return Err(error);
        };
        let wait = RetryWaiting {
            id: self.next_wait.fetch_add(1, Ordering::Relaxed),
            purpose,
            failure,
            retry: *tried,
            delay,
        };
        let _waiting = self
            .observer
            .as_deref()
            .map(|observer| RetryWait::new(observer, wait));
        tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
        *tried += 1;
        Ok(())
    }

    /// GET `url` 一次，不重试（要重试的连同对内容的处理一起交给 [`Http::retrying`]）。先拿到名额，再经 `on_request`
    /// 回调、立即发出：回调做的签名不在排队中过期。
    pub(crate) async fn get_once(
        &self,
        purpose: Purpose,
        url: &Url,
        range: Option<ByteRange>,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<Response, Error> {
        let held = self.acquire(purpose, permit, cancel).await?;
        if let Some(local) = &self.local
            && let Some(mut reader) = local
                .open(purpose, url, range, Some(&held.transfer))
                .await?
        {
            return Response {
                url: url.clone(),
                server_time: SystemTime::now(),
                body: Vec::new(),
            }
            .read(
                body_limit(purpose),
                purpose,
                range,
                MediaReader::Local(&mut reader),
                cancel,
            )
            .await;
        }
        let request = RangeRequest {
            // hls 保证 offset + length 不溢出且 length ≥ 1
            span: range.map(|r| Span {
                start: r.offset,
                end: Some(r.offset + r.length),
            }),
            if_range: None,
        };
        let (final_url, response, clock) = self.send(purpose, url, &request, cancel).await?;
        check_status(&response, &final_url, range)?;
        let mut stream = self.streaming(final_url, response, clock, held);
        match stream
            .read_into_response(Vec::new(), body_limit(purpose), purpose, range, cancel)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) => {
                if !stream.h2_downgraded {
                    return Err(err);
                }
                drop(stream);
                let held_retry = self.acquire(purpose, permit, cancel).await?;
                let (retry_url, retry_resp, retry_clock) =
                    self.send(purpose, url, &request, cancel).await?;
                check_status(&retry_resp, &retry_url, range)?;
                self.streaming(retry_url, retry_resp, retry_clock, held_retry)
                    .read_to_end(Vec::new(), body_limit(purpose), purpose, range, cancel)
                    .await
            }
        }
    }

    /// 发出 GET `url`、收到响应头即返回，响应体由调用方读（见 [`Streaming`]）；用于文件任务、认出地址是什么与取回小资
    /// 源。`request` 为要的范围与 If-Range。名额（`permit`）、`on_request` 回调与 [`Http::get_once`] 相同，名额一直占到
    /// 返回的 [`Streaming`] 丢弃；不重试。非 2xx 为失败（同 [`check_status`]），2xx 的状态与 Content-Range 由调用方核
    /// 对。
    pub(crate) async fn open(
        &self,
        purpose: Purpose,
        url: &Url,
        request: &RangeRequest,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<Streaming, OpenFailure> {
        let held = self.acquire(purpose, permit, cancel).await?;
        let opened = async {
            let (url, response, clock) = self.send(purpose, url, request, cancel).await?;
            check_status(&response, &url, None)?;
            Ok((url, response, clock))
        };
        match opened.await {
            Ok((url, response, clock)) => Ok(self.streaming(url, response, clock, held)),
            // 还占着位置（`held`）时看：放开之后等着的会补上来
            Err(error) => Err(OpenFailure {
                error,
                others: self.in_flight.load(Ordering::Relaxed) > 1,
            }),
        }
    }

    /// 发出 `method` 的 `url`、带上请求体 `body`，收到响应头即返回，响应体由调用方读（见 [`Streaming`]）；用于调用接
    /// 口。不占名额，`on_request` 回调同 [`Http::get_once`]；不重试，任何状态都作为响应返回。有请求体时回调改出的请求头
    /// 里有 Content-Type 报回调错误。
    ///
    /// 简化：同下载一样带 `Accept-Encoding: identity`，几百 KB 的 JSON 照原样传；接口响应的传输时间成为瓶颈时改为接受
    /// gzip、按解压后的大小算上限。
    pub(crate) async fn exchange(
        &self,
        purpose: Purpose,
        url: &Url,
        method: Method,
        body: Option<&Body>,
        cancel: &CancellationToken,
    ) -> Result<Streaming, SendFailure> {
        let unsent = |error| SendFailure {
            error,
            unsent: true,
        };
        let parts = self.prepare(purpose, url).await.map_err(unsent)?;
        if body.is_some() && parts.headers.iter().any(|(name, _)| is_content_type(name)) {
            let cause = "带了请求体时 Content-Type 随请求体给出，回调不能另加";
            return Err(unsent(Error::Hook {
                hook: HookKind::Request,
                cause: cause.into(),
            }));
        }
        let req_method = http_method(method);
        let (mut client, mut used_http1) = self.clients.get(&parts.url).map_err(unsent)?;
        let (response, clock) = loop {
            let mut builder = Self::build_request(&client, req_method.clone(), false, &parts);
            if let Some(body) = body {
                builder = builder
                    .header(CONTENT_TYPE, &body.content_type)
                    .body(body.data.clone());
            }
            match self.dispatch_raw(builder, cancel).await {
                Ok(ok) => break ok,
                Err(RawSendError::Reqwest(e))
                    if method == Method::Get && !used_http1 && is_http2_protocol_error(&e) =>
                {
                    let origins = fallback_origins(&parts.url, &e);
                    client = self.clients.fallback_http1(&origins).map_err(unsent)?;
                    used_http1 = true;
                }
                Err(raw) => return Err(raw.into_send_failure(&parts.url)),
            }
        };
        let held = Held {
            transfer: self.limits.admit(Pace::Free).await,
            _permit: None,
            _in_flight: InFlight::new(&self.in_flight),
        };
        Ok(self.streaming(parts.url, response, clock, held))
    }

    fn streaming(
        &self,
        url: Url,
        response: reqwest::Response,
        clock: Clock,
        held: Held,
    ) -> Streaming {
        Streaming {
            url,
            response,
            clock,
            observer: self.observer.clone(),
            http1_origins: self.clients.http1_origins(),
            h2_downgraded: false,
            held,
        }
    }

    /// 等到限速容许多传一个，再等到 `permit` 那一份引擎名额：等限速时不占着名额。
    async fn acquire(
        &self,
        purpose: Purpose,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<Held, Error> {
        let data = matches!(purpose, Purpose::Segment | Purpose::File);
        let (semaphore, pace) = match permit {
            Permit::Exempt => (None, Pace::Free),
            Permit::Vod if data => (Some(&self.requests.vod), Pace::Both),
            Permit::Live if data => (Some(&self.requests.live), Pace::Job),
            Permit::Vod => (Some(&self.requests.vod), Pace::Free),
            Permit::Live => (Some(&self.requests.live), Pace::Free),
        };
        let held = async {
            let transfer = self.limits.admit(pace).await;
            let permit = match semaphore {
                Some(semaphore) => {
                    let permit = semaphore.clone().acquire_owned().await;
                    Some(permit.expect("引擎的信号量从不关闭"))
                }
                None => None,
            };
            Held {
                transfer,
                _permit: permit,
                _in_flight: InFlight::new(&self.in_flight),
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(Error::Cancelled),
            held = held => Ok(held),
        }
    }

    /// 本次尝试的地址与请求头：经 `on_request` 回调修改，改后不合法时报回调错误（不重试）。
    async fn prepare(&self, purpose: Purpose, url: &Url) -> Result<RequestParts, Error> {
        let mut headers = self.headers.clone();
        if url.origin() == self.source {
            headers.extend(self.credentials.iter().cloned());
        }
        let parts = RequestParts {
            url: url.clone(),
            headers,
        };
        let parts = run_hook(&self.hooks, HookKind::Request, move |hooks| {
            let mut parts = parts;
            hooks.on_request(purpose, &mut parts).map(|()| parts)
        })
        .await?;
        let invalid = |message: String| Error::Hook {
            hook: HookKind::Request,
            cause: message.into(),
        };
        check_scheme(&parts.url).map_err(invalid)?;
        for (name, value) in &parts.headers {
            check_header(name, value).map_err(invalid)?;
        }
        Ok(parts)
    }

    /// 默认 Accept 被拒时至多协商一次。重新调用回调以更新签名，与首次请求共用名额和范围。
    /// 文件任务先收到首个响应再启动其他连接。清单和分片各自协商。
    async fn send(
        &self,
        purpose: Purpose,
        url: &Url,
        request: &RangeRequest,
        cancel: &CancellationToken,
    ) -> Result<(Url, reqwest::Response, Clock), Error> {
        let file = (purpose == Purpose::File).then_some(&self.file_navigation);
        let fixed = file.and_then(OnceLock::get);
        let mut navigate = fixed.is_some_and(|&n| n);
        loop {
            let parts = self.prepare(purpose, url).await?;
            let (response, clock) = self.send_get(navigate, &parts, request, cancel).await?;
            if response.status().is_success()
                && let Some(mode) = file
            {
                mode.get_or_init(|| navigate);
            }
            if response.status() != StatusCode::NOT_ACCEPTABLE
                || navigate
                || fixed.is_some()
                || parts.headers.iter().any(|(name, _)| {
                    name.eq_ignore_ascii_case("accept") || name.eq_ignore_ascii_case("user-agent")
                })
            {
                return Ok((parts.url, response, clock));
            }
            navigate = true;
        }
    }

    async fn send_get(
        &self,
        navigate: bool,
        parts: &RequestParts,
        request: &RangeRequest,
        cancel: &CancellationToken,
    ) -> Result<(reqwest::Response, Clock), Error> {
        let (mut client, mut used_http1) = self.clients.get(&parts.url)?;
        loop {
            let mut builder = Self::build_request(&client, reqwest::Method::GET, navigate, parts);
            if let Some(Span { start, end }) = request.span {
                let range = match end {
                    Some(end) => format!("bytes={start}-{}", end - 1),
                    None => format!("bytes={start}-"),
                };
                builder = builder.header(RANGE, range);
            }
            if let Some(validator) = &request.if_range {
                builder = builder.header(IF_RANGE, validator);
            }
            match self.dispatch_raw(builder, cancel).await {
                Ok(ok) => return Ok(ok),
                Err(RawSendError::Reqwest(e)) if !used_http1 && is_http2_protocol_error(&e) => {
                    let origins = fallback_origins(&parts.url, &e);
                    client = self.clients.fallback_http1(&origins)?;
                    used_http1 = true;
                }
                Err(raw) => return Err(raw.into_send_failure(&parts.url).error),
            }
        }
    }

    /// 发出请求 `builder`，收到响应头即返回；读空闲超时从发出时算起。
    async fn dispatch_raw(
        &self,
        builder: reqwest::RequestBuilder,
        cancel: &CancellationToken,
    ) -> Result<(reqwest::Response, Clock), RawSendError> {
        let clock = Clock {
            idle: self.timeouts.read_idle,
            total: match self.deadline {
                Deadline::Request => Some(self.timeouts.request),
                Deadline::Idle => None,
            },
            started: Instant::now(),
            paused: Duration::ZERO,
        };
        let sent = tokio::select! {
            _ = cancel.cancelled() => return Err(RawSendError::Cancelled),
            sent = tokio::time::timeout(clock.remaining(), builder.send()) => sent,
        };
        match sent {
            Ok(Ok(response)) => Ok((response, clock)),
            Ok(Err(e)) => Err(RawSendError::Reqwest(e)),
            Err(_) => Err(RawSendError::Timeout),
        }
    }

    /// 用 `client` 构造 `method` 请求，带上它的请求头、按浏览器补的请求头（见 [`browser`]）与
    /// `Accept-Encoding: identity`：本库不解压，要原样的字节（不带这个头即表示什么编码都接受，RFC 9110 12.5.3）。
    fn build_request(
        client: &reqwest::Client,
        method: reqwest::Method,
        navigate: bool,
        parts: &RequestParts,
    ) -> reqwest::RequestBuilder {
        let mut builder = client.request(method, parts.url.as_str());
        for (name, value) in &parts.headers {
            builder = builder.header(name, value);
        }
        for (name, value) in browser::headers(navigate, &parts.url, &parts.headers) {
            builder = builder.header(name, value);
        }
        builder.header(ACCEPT_ENCODING, "identity")
    }

    /// 第 `attempt` 次失败后的等待，抖动由地址与次数的哈希决定。
    fn backoff(&self, url: &Url, attempt: u32) -> Duration {
        let permille = 750 + (self.jitter.hash_one((url.as_str(), attempt)) % 500) as u32;
        backoff_delay(&self.retry, attempt, permille)
    }
}

/// 一次尝试的计时，见 [`Deadline`]。不用 HTTP 库的读超时与总时限：它们在等限速时照走。
struct Clock {
    idle: Duration,
    total: Option<Duration>,
    started: Instant,
    /// 等限速的时间，不算进 `total`
    paused: Duration,
}

impl Clock {
    /// 等下一块数据（或响应头）最多等多久。
    fn remaining(&self) -> Duration {
        let spent = self.started.elapsed().saturating_sub(self.paused);
        self.total.map_or(self.idle, |total| {
            self.idle.min(total.saturating_sub(spent))
        })
    }
}

/// 一个请求占着的：限速里的位置与引擎名额。
struct Held {
    transfer: Transfer,
    _permit: Option<OwnedSemaphorePermit>,
    _in_flight: InFlight,
}

/// 在 [`Http`] 的在途请求数里占一个，丢弃即减去。
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        InFlight(count.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// [`Http::open`] 失败。
pub(crate) struct OpenFailure {
    pub error: Error,
    /// 失败时同一任务还有别的请求在途
    pub others: bool,
}

impl From<OpenFailure> for Error {
    fn from(failure: OpenFailure) -> Self {
        failure.error
    }
}

impl From<Error> for OpenFailure {
    fn from(error: Error) -> Self {
        OpenFailure {
            error,
            others: false,
        }
    }
}

/// 收集需要回落 HTTP/1.1 的源站（初始请求源站与重定向失败落点源站）。
fn fallback_origins(url: &Url, error: &reqwest::Error) -> Vec<url::Origin> {
    let mut origins = vec![url.origin()];
    if let Some(err_url) = error.url() {
        let err_origin = err_url.origin();
        if !origins.contains(&err_origin) {
            origins.push(err_origin);
        }
    }
    origins
}

enum RawSendError {
    Cancelled,
    Timeout,
    Reqwest(reqwest::Error),
}

impl RawSendError {
    fn into_send_failure(self, url: &Url) -> SendFailure {
        match self {
            RawSendError::Cancelled => SendFailure {
                error: Error::Cancelled,
                unsent: false,
            },
            RawSendError::Timeout => SendFailure {
                unsent: false,
                error: http_error(url, HttpErrorKind::Timeout),
            },
            RawSendError::Reqwest(e) => SendFailure {
                // 连接（含 TLS 握手、经代理的隧道）没建成：请求还没写出
                unsent: e.is_connect(),
                error: http_error(url, classify(e)),
            },
        }
    }
}

/// 没收到响应的一次请求。
pub(crate) struct SendFailure {
    pub error: Error,
    /// 确定请求没有发出，重发不会让服务器多处理一次；false 时可能已发出
    pub unsent: bool,
}

fn http_method(method: Method) -> reqwest::Method {
    match method {
        Method::Get => reqwest::Method::GET,
        Method::Post => reqwest::Method::POST,
        Method::Patch => reqwest::Method::PATCH,
        Method::Delete => reqwest::Method::DELETE,
    }
}

/// 请求要的字节范围与 If-Range（调用方与回调不能给，见 [`crate::check_option_header`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RangeRequest {
    /// None 时不带 Range，要整个
    pub span: Option<Span>,
    /// If-Range 的值：强 ETag 或 HTTP 日期
    pub if_range: Option<String>,
}

impl RangeRequest {
    /// 不带 Range 与 If-Range，要整个。
    pub(crate) fn whole() -> Self {
        RangeRequest {
            span: None,
            if_range: None,
        }
    }
}

/// 要的字节：从 `start` 起，到 `end`（不含，须大于 `start`）为止；`end` 为 None 时到末尾。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub start: u64,
    pub end: Option<u64>,
}

/// 收到了响应头的请求（见 [`Http::open`]）；丢弃即断开连接、放开名额。
pub(crate) struct Streaming {
    /// 发出请求的地址（`on_request` 改写之后），用于错误信息
    url: Url,
    response: reqwest::Response,
    clock: Clock,
    observer: Option<Arc<dyn Observer>>,
    http1_origins: Arc<Mutex<HashSet<url::Origin>>>,
    h2_downgraded: bool,
    held: Held,
}

impl Streaming {
    pub(crate) fn status(&self) -> StatusCode {
        self.response.status()
    }

    pub(crate) fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    /// 跟随重定向之后的最终地址
    pub(crate) fn final_url(&self) -> &Url {
        self.response.url()
    }

    /// 服务器的当前时刻：Date，或 Date 加上在缓存里放了多久（Age）——有的 CDN 保留源站的 Date，有的换成自己的——取离本机时钟近
    /// 的；没有 Date 时为本机的。
    fn server_time(&self) -> SystemTime {
        let now = SystemTime::now();
        let header = |name| self.headers().get(name)?.to_str().ok();
        let date = header(DATE).and_then(|date| httpdate::parse_http_date(date).ok());
        let Some(date) = date else {
            return now;
        };
        let age = header(AGE).and_then(|age| age.trim().parse().ok());
        let aged = date.checked_add(Duration::from_secs(age.unwrap_or(0)));
        let distance = |at: &SystemTime| {
            let ahead = at.duration_since(now);
            ahead.unwrap_or_else(|behind| behind.duration())
        };
        let candidates = [Some(date), aged].into_iter().flatten();
        candidates.min_by_key(distance).unwrap_or(now)
    }

    /// 发出请求的地址（`on_request` 改写之后）
    pub(crate) fn url(&self) -> &Url {
        &self.url
    }

    /// Content-Range（见 [`content_range`]）；没有或写法不对时为 None。
    pub(crate) fn content_range(&self) -> Option<(u64, u64, Option<u64>)> {
        content_range(self.headers().get(CONTENT_RANGE)?.to_str().ok()?)
    }

    /// 读完响应体，追加在 `body`（已读到的开头）之后，返回它与最终地址；读到的每块计入进度。响应体超过 `limit` 字节时读
    /// 到即停，报用途为 `purpose` 的 [`Error::ResponseTooLarge`]；字节范围请求 `range` 的响应体超过请求的长度时同样读到
    /// 即停，且须恰好是请求的长度。
    pub(crate) async fn read_to_end(
        mut self,
        body: Vec<u8>,
        limit: Option<u64>,
        purpose: Purpose,
        range: Option<ByteRange>,
        cancel: &CancellationToken,
    ) -> Result<Response, Error> {
        self.read_into_response(body, limit, purpose, range, cancel)
            .await
    }

    async fn read_into_response(
        &mut self,
        body: Vec<u8>,
        limit: Option<u64>,
        purpose: Purpose,
        range: Option<ByteRange>,
        cancel: &CancellationToken,
    ) -> Result<Response, Error> {
        let final_url = self.final_url().clone();
        let server_time = self.server_time();
        Response {
            url: final_url,
            server_time,
            body,
        }
        .read(limit, purpose, range, MediaReader::Remote(self), cancel)
        .await
    }

    /// 读下一块响应体追加到 `buf`，返回读到的字节数，读完时为 0；先按限速等，读到的计入限速与进度（见
    /// [`Observer::received`]）。
    pub(crate) async fn read_into(
        &mut self,
        buf: &mut Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<usize, Error> {
        let Some(chunk) = self.read_chunk(cancel).await? else {
            return Ok(0);
        };
        buf.extend_from_slice(chunk.as_ref());
        Ok(chunk.as_ref().len())
    }

    /// 不借用目标缓冲，等下一块时调用方可以先写出已经收到的内容。
    pub(crate) async fn read_chunk(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<impl AsRef<[u8]>>, Error> {
        let asked = Instant::now();
        tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = self.held.transfer.ready() => {}
        }
        // 不知道长度的响应可能没有尽头，全靠总时限停住
        if self.response.content_length().is_some() {
            self.clock.paused += asked.elapsed();
        }
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            chunk = tokio::time::timeout(self.clock.remaining(), self.response.chunk()) => chunk
                .map_err(|_| http_error(&self.url, HttpErrorKind::Timeout))?
                .map_err(|e| {
                    if self.response.version() == http::Version::HTTP_2
                        && is_http2_protocol_error(&e)
                    {
                        self.h2_downgraded = true;
                        let mut set = self
                            .http1_origins
                            .lock()
                            .expect("源站降级集合持锁期间不会 panic");
                        for origin in fallback_origins(&self.url, &e) {
                            set.insert(origin);
                        }
                        set.insert(self.response.url().origin());
                    }
                    http_error(&self.url, classify(e))
                })?,
        };
        let Some(chunk) = chunk else { return Ok(None) };
        self.held.transfer.charge(chunk.len());
        if let Some(observer) = &self.observer {
            observer.received(chunk.len() as u64);
        }
        Ok(Some(chunk))
    }
}

/// 检查响应 `response` 的状态：非 2xx 为失败（429/503 时带上 Retry-After），字节范围请求 `range` 须返回 206 且
/// Content-Range 与请求的相符。`url` 为发出请求的地址，用于错误信息。
fn check_status(
    response: &reqwest::Response,
    url: &Url,
    range: Option<ByteRange>,
) -> Result<(), Error> {
    let status = response.status();
    if !status.is_success() {
        let retry_after = matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        )
        .then(|| {
            let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
            requested_wait(value, SystemTime::now())
        })
        .flatten();
        return Err(Error::Http {
            url: Box::new(url.clone()),
            kind: HttpErrorKind::Status(status.as_u16()),
            retry_after,
        });
    }
    if let Some(r) = range {
        if status != StatusCode::PARTIAL_CONTENT {
            return Err(http_error(
                url,
                HttpErrorKind::RangeIgnored(status.as_u16()),
            ));
        }
        let content_range = response
            .headers()
            .get(CONTENT_RANGE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
        if !content_range
            .as_deref()
            .is_some_and(|v| range_matches(v, r))
        {
            return Err(http_error(url, HttpErrorKind::RangeMismatch(content_range)));
        }
    }
    Ok(())
}

/// 用途为 `purpose` 的响应体的上限，字节（见 [`Error::ResponseTooLarge`]）。分片不设：合法的分片随码率与时长相差
/// 很大，由请求的超时限住。
pub(crate) fn body_limit(purpose: Purpose) -> Option<u64> {
    match purpose {
        // 十万个分片、每个带几百字节签名地址的点播播放列表也在这之内
        Purpose::Playlist => Some(64 << 20),
        // init 段只有各轨的编码参数，没有样本
        Purpose::Init => Some(16 << 20),
        // key 本身 16 字节；交给 on_key 回调换算的原始内容（如 JSON、加了密的）也不会大
        Purpose::Key => Some(1 << 20),
        // 文件的大小由来源决定，认出是播放列表之后按播放列表的上限读；取回小资源与调用接口的上限由调用方给
        Purpose::Segment | Purpose::File | Purpose::Call => None,
    }
}

/// 206 响应的 Content-Range `value` 是不是请求的那一段 `r`：只看首尾，总长不看（HLS 的字节范围不需要它，有的服务器
/// 写得不对）。
fn range_matches(value: &str, r: ByteRange) -> bool {
    // hls 保证 offset + length 不溢出且 length ≥ 1
    content_span(value)
        .is_some_and(|((first, last), _)| first == r.offset && last == r.offset + r.length - 1)
}

/// Content-Range（RFC 9110 14.4：`bytes 首-尾/总长`）的首尾（尾含在内）与没解析的总长部分；首尾写法不对时为 None。
fn content_span(value: &str) -> Option<((u64, u64), &str)> {
    let (span, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    Some((
        (first.trim().parse().ok()?, last.trim().parse().ok()?),
        total,
    ))
}

/// 206 响应的 Content-Range：首、尾（含在内）与总长，总长为 `*` 时为 None。写法不对（含首大于尾、尾不小于总长）时整个
/// 为 None。
fn content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let ((first, last), total) = content_span(value)?;
    let total = match total.trim() {
        "*" => None,
        total => Some(total.parse().ok()?),
    };
    let fits = first <= last && total.is_none_or(|t| last < t);
    fits.then_some((first, last, total))
}

/// Retry-After 要求的等待：秒数，或 HTTP 日期离 `now` 还有多久（已经过去的为 0）；无法解析的值视为没有要求。
fn requested_wait(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

pub(crate) fn http_error(url: &Url, kind: HttpErrorKind) -> Error {
    Error::Http {
        url: Box::new(url.clone()),
        kind,
        retry_after: None,
    }
}

/// 第 `attempt`（从 1 起）次失败后的等待：base × 2^(attempt-1)，不超过 max，再乘以 `permille`‰ 的抖动
/// （750..1250）。逐次翻倍、到 max 即止，Duration 至多约 2^94 纳秒，翻倍不超过 94 次；各步饱和运算，
/// 调用方用极大的时长表示「不封顶」时不溢出。
fn backoff_delay(retry: &RetryPolicy, attempt: u32, permille: u32) -> Duration {
    let mut delay = retry.base_delay;
    for _ in 1..attempt {
        if delay >= retry.max_delay || delay.is_zero() {
            break;
        }
        delay = delay.saturating_mul(2);
    }
    (delay.min(retry.max_delay) / 1000).saturating_mul(permille)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    /// HLS 的字节范围只核对首尾：总长写错的照样接受。
    #[test]
    fn content_range_must_be_the_requested_span() {
        let r = ByteRange {
            offset: 100,
            length: 50,
        };
        for value in [
            "bytes 100-149/1000",
            "bytes 100-149/*",
            " bytes 100-149/1000 ",
            "bytes 100-149/120",
            "bytes 100-149/abc",
        ] {
            assert!(range_matches(value, r), "{value}");
        }
        for value in [
            "bytes 0-49/1000",
            "bytes 100-150/1000",
            "bytes 100-149",
            "100-149/1000",
            "items 100-149/1000",
        ] {
            assert!(!range_matches(value, r), "{value}");
        }
    }

    #[test]
    fn content_range_is_parsed_and_checked() {
        assert_eq!(content_range("bytes 0-99/1000"), Some((0, 99, Some(1000))));
        assert_eq!(content_range(" bytes 5-5/* "), Some((5, 5, None)));
        for bad in [
            "bytes 0-99",
            "bytes 99-0/1000",
            "bytes 0-1000/1000",
            "bytes */1000",
            "items 0-1/2",
        ] {
            assert_eq!(content_range(bad), None, "{bad}");
        }
    }

    #[test]
    fn retry_after_takes_seconds_or_an_http_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let later = httpdate::fmt_http_date(now + Duration::from_secs(90));
        let earlier = httpdate::fmt_http_date(now - Duration::from_secs(90));
        assert_eq!(requested_wait(" 120 ", now), Some(Duration::from_secs(120)));
        assert_eq!(requested_wait(&later, now), Some(Duration::from_secs(90)));
        assert_eq!(requested_wait(&earlier, now), Some(Duration::ZERO));
        // RFC 9110 认可的旧写法（RFC 850 与 asctime）同样认得：都是 2027-01-15 08:00:00 GMT，即 `before` 之后 1000 秒
        let before = now - Duration::from_secs(1000);
        for legacy in ["Friday, 15-Jan-27 08:00:00 GMT", "Fri Jan 15 08:00:00 2027"] {
            assert_eq!(
                requested_wait(legacy, before),
                Some(Duration::from_secs(1000)),
                "{legacy}"
            );
        }
        assert_eq!(requested_wait("soon", now), None);
    }

    #[test]
    fn backoff_grows_exponentially_up_to_the_cap_and_never_overflows() {
        let retry = RetryPolicy {
            attempts: NonZeroU32::new(8).unwrap(),
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(3),
        };
        assert_eq!(backoff_delay(&retry, 1, 1000), Duration::from_millis(500));
        assert_eq!(backoff_delay(&retry, 3, 1000), Duration::from_secs(2));
        assert_eq!(backoff_delay(&retry, 4, 1000), Duration::from_secs(3));
        assert_eq!(backoff_delay(&retry, 4, 750), Duration::from_millis(2250));
        let unbounded = RetryPolicy {
            attempts: NonZeroU32::new(8).unwrap(),
            base_delay: Duration::MAX,
            max_delay: Duration::MAX,
        };
        assert_eq!(backoff_delay(&unbounded, 8, 1249), Duration::MAX);
        // 上限是基础间隔的 2^20 倍以上时照样翻倍到上限
        let patient = RetryPolicy {
            attempts: NonZeroU32::MAX,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_secs(3600),
        };
        assert_eq!(
            backoff_delay(&patient, 22, 1000),
            Duration::from_millis(1 << 21)
        );
        assert_eq!(
            backoff_delay(&patient, u32::MAX, 1000),
            Duration::from_secs(3600)
        );
        let immediate = RetryPolicy {
            base_delay: Duration::ZERO,
            ..patient
        };
        assert_eq!(backoff_delay(&immediate, u32::MAX, 1000), Duration::ZERO);
    }
}
