//! HTTP 请求：证书校验失败与重定向失败不重试，原因写在错误里；HTTP/2 收得下与 Chrome 一样大的响应头；重定向后保留调用方给的 Referer；没给 User-Agent 时按
//! 浏览器补请求头；HTTP 库用不上的代理
//! 报参数错误，拒绝 CONNECT 的代理报代理拒绝；Cookie 与 Authorization 的发送范围，调用方的 Cookie 存储；响应体的上限；
//! 取回小资源。

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hs_m3u8_core::{
    CookieHeader, CookieStore, Error, Expected, FileOutputOptions, FileRequest, HttpErrorKind,
    Proxy, Purpose, Resource, RetryPolicy, Source, Url,
};
use tokio::io::{AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use crate::server::Server;
use crate::{engine, fixture, read_request_head, request, run, test_dir};

/// 用 tests/fixtures/tls 的自签名证书握手的 TLS 服务端设置。
fn self_signed_config() -> ServerConfig {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/tls");
    let cert = CertificateDer::from(std::fs::read(dir.join("cert.der")).unwrap());
    let key = PrivatePkcs8KeyDer::from(std::fs::read(dir.join("key.der")).unwrap());
    ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap()
}

/// 用 tests/fixtures/tls 的自签名证书握手的 TLS 服务端。
fn self_signed_acceptor() -> TlsAcceptor {
    TlsAcceptor::from(Arc::new(self_signed_config()))
}

/// 只说 HTTP/2 的本地 TLS 服务（自签名证书），返回其上的地址：任何请求都回 200、`Content-Type: text/html`、没有响应体，
/// 响应头里另带一个值长 `filler` 字节的 `x-filler`。
async fn http2_server(filler: usize) -> Url {
    let mut config = self_signed_config();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let filler = "x".repeat(filler);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let filler = filler.clone();
            tokio::spawn(async move {
                let tls = acceptor.accept(stream).await.ok()?;
                let mut connection = h2::server::handshake(tls).await.ok()?;
                while let Some(Ok((_, mut respond))) = connection.accept().await {
                    let response = http::Response::builder()
                        .header("content-type", "text/html")
                        .header("x-filler", filler.as_str())
                        .body(())
                        .unwrap();
                    respond.send_response(response, true).ok()?;
                }
                Some(())
            });
        }
    });
    Url::parse(&format!("https://{addr}/watch")).unwrap()
}

/// 用自签名证书握手的本地 TLS 服务，返回其上的播放列表地址。握手后不回 HTTP 响应：证书不受信任时客户端在握手时就拒绝，
/// 握手失败在这里是预期的。
async fn self_signed_server() -> Url {
    let acceptor = self_signed_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(acceptor.accept(stream));
        }
    });
    Url::parse(&format!("https://{addr}/index.m3u8")).unwrap()
}

/// 把所有请求转给本地服务 `plain` 的 HTTP 代理，不看请求里的主机：CONNECT 的隧道里用自签名证书接下 TLS，解出的请求转
/// 给它；其余请求原样转给它。测试借它让任意主机名的 http 与 https 地址都落到同一个测试服务上。
async fn forwarding_proxy(plain: SocketAddr) -> Url {
    let acceptor = self_signed_acceptor();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let head = read_request_head(&mut client).await?;
                let mut upstream = TcpStream::connect(plain).await.ok()?;
                if head.starts_with(b"CONNECT ") {
                    let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
                    client.write_all(established).await.ok()?;
                    let mut tls = acceptor.accept(client).await.ok()?;
                    copy_bidirectional(&mut tls, &mut upstream).await.ok()
                } else {
                    upstream.write_all(&head).await.ok()?;
                    copy_bidirectional(&mut client, &mut upstream).await.ok()
                }
            });
        }
    });
    url
}

/// 证书不受信任：报证书校验失败、不可重试，原因里有 TLS 库给的说明；允许不受信任的证书后不再是这个错误。
#[tokio::test(flavor = "multi_thread")]
async fn untrusted_certificates_are_reported_without_retrying() {
    let mut source = Source::new(self_signed_server().await);

    let err = engine().probe(&source).await.unwrap_err();

    match &err {
        Error::Http {
            kind: HttpErrorKind::Certificate(reason),
            ..
        } => assert!(!reason.is_empty()),
        other => panic!("应报证书校验失败：{other}"),
    }
    assert!(!err.retryable());

    source.http.insecure = true;
    source.http.retry.attempts = NonZeroU32::MIN;
    let err = engine().probe(&source).await.unwrap_err();
    assert!(
        !matches!(
            err,
            Error::Http {
                kind: HttpErrorKind::Certificate(_),
                ..
            }
        ),
        "{err}"
    );
}

/// HTTP/2 的响应头超过 HTTP 库默认的上限（16 KiB）、不超过 Chrome 的（256 KiB）：照常认出，同浏览器。
#[tokio::test(flavor = "multi_thread")]
async fn large_http2_response_headers_are_accepted() {
    let mut source = Source::new(http2_server(64 * 1024).await);
    source.http.insecure = true;
    source.http.retry.attempts = NonZeroU32::MIN;

    let resource = engine().identify(&source).await.unwrap();

    assert_eq!(
        resource,
        Resource::Page {
            content_type: "text/html".into()
        }
    );
}

/// 两个地址互相重定向：报重定向失败、不可重试。
#[tokio::test(flavor = "multi_thread")]
async fn redirect_loops_are_reported_without_retrying() {
    let server = Server::start().await;
    server.redirect("a.m3u8", "b.m3u8");
    server.redirect("b.m3u8", "a.m3u8");

    let err = engine()
        .probe(&Source::new(server.url("a.m3u8")))
        .await
        .unwrap_err();

    assert!(
        matches!(
            err,
            Error::Http {
                kind: HttpErrorKind::Redirect(_),
                ..
            }
        ),
        "{err}"
    );
    assert!(!err.retryable());
}

/// 跟随重定向后的请求带的仍是调用方给的 Referer，不被换成上一跳的地址。
#[tokio::test(flavor = "multi_thread")]
async fn redirects_keep_the_callers_referer() {
    let server = Server::start().await;
    server.require_header("referer", "https://example.com/");
    server.put(
        "index.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
    );
    server.redirect("watch", "index.m3u8");
    let mut source = Source::new(server.url("watch"));
    source.http.headers = vec![("Referer".into(), "https://example.com/".into())];

    let probe = engine().probe(&source).await.unwrap();

    assert_eq!(probe.tracks[0].segments, 1);
}

/// 没给 User-Agent 时按 Chrome 补，Accept 照下载器的 `*/*`；认出地址时服务器回 406 就按在地址栏打开（网页导航的
/// Accept）再认一次；给了 User-Agent 时一个都不补。
#[tokio::test(flavor = "multi_thread")]
async fn requests_look_like_chrome_unless_the_caller_names_its_client() {
    let server = Server::start().await;
    server.put("a.bin", "data");
    server.put(
        "index.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
    );
    server.put_navigation("live", "<html></html>", "text/html");
    let chrome = |agent: Option<String>| agent.is_some_and(|a| a.contains(" Chrome/"));

    engine()
        .fetch(&Source::new(server.url("a.bin")), 1024)
        .await
        .unwrap();
    assert!(chrome(server.received("a.bin", "user-agent")));
    assert_eq!(server.received("a.bin", "accept").as_deref(), Some("*/*"));
    assert_eq!(server.received("a.bin", "upgrade-insecure-requests"), None);
    assert!(server.received("a.bin", "accept-language").is_some());

    engine()
        .probe(&Source::new(server.url("index.m3u8")))
        .await
        .unwrap();
    assert!(chrome(server.received("index.m3u8", "user-agent")));
    assert_eq!(
        server.received("index.m3u8", "accept").as_deref(),
        Some("*/*")
    );

    let page = engine()
        .identify(&Source::new(server.url("live")))
        .await
        .unwrap();
    assert_eq!(
        page,
        Resource::Page {
            content_type: "text/html".into()
        }
    );
    assert_eq!(server.hits("live"), 2);
    assert_eq!(
        server
            .received("live", "upgrade-insecure-requests")
            .as_deref(),
        Some("1")
    );

    let mut source = Source::new(server.url("a.bin"));
    source.http.headers = vec![("User-Agent".into(), "agent/1".into())];
    engine().fetch(&source, 1024).await.unwrap();
    assert_eq!(
        server.received("a.bin", "user-agent").as_deref(),
        Some("agent/1")
    );
    assert_eq!(server.received("a.bin", "accept-language"), None);
}

/// HTTP 库用不上的代理（协议写错，或 socks 地址的主机名它解析不了）：报参数错误，不发出请求。不报的话代理不起作用，
/// 请求直连。
#[tokio::test(flavor = "multi_thread")]
async fn proxies_the_http_library_cannot_use_are_rejected() {
    let server = Server::start().await;
    server.put(
        "index.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
    );
    for proxy in [
        "sock5://127.0.0.1:9",
        "socks5://例子:9",
        "socks5://{host}:9",
    ] {
        let mut source = Source::new(server.url("index.m3u8"));
        source.http.proxy = Proxy::Url(Url::parse(proxy).unwrap());
        match engine().probe(&source).await {
            Err(Error::InvalidInput(_)) => {}
            other => panic!("{proxy} 应报参数错误：{other:?}"),
        }
    }
    assert_eq!(server.hits("index.m3u8"), 0);
}

/// 来源 `server` 上的播放列表：seg0 在来源的主机（127.0.0.1）上，seg1 用另一个主机名（localhost）指向同一个服务。
/// 播放列表的响应下发 `sid=fresh`。
fn two_host_source(server: &Server) -> Url {
    let mut other = server.url("seg1.ts");
    other.set_host(Some("localhost")).unwrap();
    server.put(
        "index.m3u8",
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\n{other}\n#EXT-X-ENDLIST\n"
        ),
    );
    server.set_cookie("index.m3u8", "sid=fresh; Path=/");
    server.put("seg0.ts", fixture("ts_long/seg0.ts"));
    server.put("seg1.ts", fixture("ts_long/seg1.ts"));
    server.url("index.m3u8")
}

/// 一条 Cookie 请求头里的各项，排好序。
fn pairs(cookie: Option<String>) -> Vec<String> {
    let mut pairs: Vec<String> = cookie
        .iter()
        .flat_map(|c| c.split("; ").map(str::to_owned))
        .collect();
    pairs.sort();
    pairs
}

/// 调用方给的 Cookie 只发往来源地址的主机，来源下发的同名 Cookie 替换它；Authorization 只发往与来源同源的地址。
/// 播放列表里列出的别的主机上的分片两者都收不到。
#[tokio::test(flavor = "multi_thread")]
async fn cookies_and_authorization_go_only_to_the_source_host() {
    let dir = test_dir("http_credentials");
    let server = Server::start().await;
    let mut req = request(two_host_source(&server), &dir);
    req.source.http.headers = vec![
        ("Cookie".into(), "sid=stale; lang=zh".into()),
        ("Authorization".into(), "Bearer token".into()),
    ];

    run(req).await.unwrap();

    assert_eq!(
        pairs(server.received("seg0.ts", "cookie")),
        ["lang=zh", "sid=fresh"]
    );
    assert_eq!(
        server.received("seg0.ts", "authorization").as_deref(),
        Some("Bearer token")
    );
    assert_eq!(server.received("seg1.ts", "cookie"), None);
    assert_eq!(server.received("seg1.ts", "authorization"), None);
}

/// 来源是 https 时调用方给的 Cookie 与 Authorization 不发往 http 地址：来源（https）收到两者，它跳到同一主机的 http
/// 地址后，那里的播放列表与分片两者都收不到。主机用经代理指向本地服务的 a.example：Cookie 存储把回环地址的 http 也当作
/// 安全的来源。
#[tokio::test(flavor = "multi_thread")]
async fn credentials_from_an_https_source_are_not_sent_over_http() {
    let dir = test_dir("http_https_credentials");
    let server = Server::start().await;
    server.redirect("index.m3u8", "http://a.example/media.m3u8");
    server.put(
        "media.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
    );
    server.put("seg0.ts", fixture("ts_long/seg0.ts"));
    let plain = server.url("").socket_addrs(|| None).unwrap()[0];
    let mut req = request(Url::parse("https://a.example/index.m3u8").unwrap(), &dir);
    req.source.http.proxy = Proxy::Url(forwarding_proxy(plain).await);
    req.source.http.insecure = true;
    req.source.http.headers = vec![
        ("Cookie".into(), "sid=secret".into()),
        ("Authorization".into(), "Bearer token".into()),
    ];

    run(req).await.unwrap();

    assert_eq!(
        server.received("index.m3u8", "cookie").as_deref(),
        Some("sid=secret")
    );
    assert_eq!(
        server.received("index.m3u8", "authorization").as_deref(),
        Some("Bearer token")
    );
    for path in ["media.m3u8", "seg0.ts"] {
        assert_eq!(server.received(path, "cookie"), None, "{path}");
        assert_eq!(server.received(path, "authorization"), None, "{path}");
    }
}

/// 调用方的 Cookie 存储：只给来源主机 Cookie，记下收到的 Set-Cookie。
#[derive(Default)]
struct Store {
    received: Mutex<Vec<(String, Vec<String>)>>,
}

impl CookieStore for Store {
    fn cookies(&self, url: &Url) -> Option<CookieHeader> {
        (url.host_str() == Some("127.0.0.1")).then(|| CookieHeader::new("sid=app").unwrap())
    }

    fn set_cookies(&self, url: &Url, set_cookie: &[&str]) {
        let values = set_cookie.iter().map(|&v| v.to_owned()).collect();
        let path = url.path().to_owned();
        self.received.lock().unwrap().push((path, values));
    }
}

/// 给了 Cookie 存储：请求带它给的 Cookie，响应下发的 Set-Cookie 交给它；请求头里不能再带 Cookie。
#[tokio::test(flavor = "multi_thread")]
async fn the_callers_cookie_store_is_read_and_written() {
    let dir = test_dir("http_cookie_store");
    let server = Server::start().await;
    let store = Arc::new(Store::default());
    let mut req = request(two_host_source(&server), &dir);
    req.source.http.cookies = Some(store.clone());

    run(req.clone()).await.unwrap();

    assert_eq!(
        server.received("seg0.ts", "cookie").as_deref(),
        Some("sid=app")
    );
    assert_eq!(server.received("seg1.ts", "cookie"), None);
    let received = store.received.lock().unwrap().clone();
    assert_eq!(
        received,
        [(
            "/index.m3u8".to_owned(),
            vec!["sid=fresh; Path=/".to_owned()]
        )]
    );

    req.source.http.headers = vec![("Cookie".into(), "sid=stale".into())];
    assert!(matches!(engine().start(req), Err(Error::InvalidInput(_))));
}

/// key 地址返回的内容超过 key 的上限（地址指向了别的东西）：读到上限即停，报响应体过大，不可重试。
#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_key_response_is_rejected_without_retrying() {
    let dir = test_dir("http_oversized_key");
    let server = Server::start().await;
    server.put(
        "index.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
         #EXTINF:1,\nseg0.ts\n#EXT-X-ENDLIST\n",
    );
    server.put("seg0.ts", fixture("ts_long/seg0.ts"));
    server.put("key.bin", vec![0u8; (1 << 20) + 1]);

    let err = run(request(server.url("index.m3u8"), &dir))
        .await
        .unwrap_err();

    let Error::Segment { cause, .. } = &err else {
        panic!("应报分片失败：{err:?}");
    };
    let Error::Key { cause, .. } = &**cause else {
        panic!("应报取 key 失败：{err:?}");
    };
    assert!(
        matches!(
            &**cause,
            Error::ResponseTooLarge {
                purpose: Purpose::Key,
                limit,
                ..
            } if *limit == 1 << 20
        ),
        "{err:?}"
    );
    assert!(!err.retryable());
    assert_eq!(server.hits("key.bin"), 1);
}

/// 只回一种状态的 HTTP 代理：对每个连接读完请求头后回 `status`（如 `407 Proxy Authentication Required`）并关闭，
/// 返回代理地址与收到的连接数。
async fn refusing_proxy(status: &'static str) -> (Url, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = connections.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            counted.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                if read_request_head(&mut stream).await.is_none() {
                    return;
                }
                let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (url, connections)
}

/// 经 HTTP 代理访问 https 地址：代理对 CONNECT 回 407（要认证）报代理拒绝，不重试；回别的非成功状态（403 与上游
/// 故障的 502、503 分不开）按连接失败重试。
#[tokio::test(flavor = "multi_thread")]
async fn only_proxy_authentication_is_a_refusal_without_retrying() {
    for (status, refused) in [
        ("407 Proxy Authentication Required", true),
        ("403 Forbidden", false),
        ("502 Bad Gateway", false),
        ("503 Service Unavailable", false),
    ] {
        let (proxy, connections) = refusing_proxy(status).await;
        let mut source = Source::new(Url::parse("https://example.com/index.m3u8").unwrap());
        source.http.proxy = Proxy::Url(proxy);
        source.http.retry = RetryPolicy {
            attempts: NonZeroU32::new(3).unwrap(),
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        };

        let err = engine().probe(&source).await.unwrap_err();

        let kind = match &err {
            Error::Http { kind, .. } => kind,
            other => panic!("{status}：{other:?}"),
        };
        if refused {
            assert!(
                matches!(kind, HttpErrorKind::Proxy(_)),
                "{status}：{kind:?}"
            );
        } else {
            assert!(
                matches!(kind, HttpErrorKind::Connect(_)),
                "{status}：{kind:?}"
            );
        }
        assert_eq!(err.retryable(), !refused, "{status}");
        let tries = if refused { 1 } else { 3 };
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::Relaxed),
            tries,
            "{status}"
        );
    }
}

/// 取回小资源时快速重试的来源。
fn small_source(url: Url) -> Source {
    let mut source = Source::new(url);
    source.http.retry = RetryPolicy {
        attempts: NonZeroU32::new(3).unwrap(),
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
    };
    source
}

/// 取回小资源：原样给出响应体与跟随重定向之后的地址；临时故障按重试策略再试。
#[tokio::test(flavor = "multi_thread")]
async fn small_resources_are_fetched_whole() {
    let server = Server::start().await;
    let list = "udp://tracker.example:1337/announce\n\nhttp://tracker.example/announce\n";
    server.put("trackers.txt", list);
    server.redirect("best", "trackers.txt");
    server.put("flaky.txt", list);
    server.fail("flaky.txt", 1);

    for path in ["trackers.txt", "best", "flaky.txt"] {
        // 上限正好是响应体的长度：没超过，照常取回
        let fetched = engine()
            .fetch(&small_source(server.url(path)), list.len() as u64)
            .await
            .unwrap();
        assert_eq!(fetched.body, list.as_bytes(), "{path}");
        let last = if path == "best" { "trackers.txt" } else { path };
        assert_eq!(fetched.url, server.url(last), "{path}");
    }
    assert_eq!(server.hits("flaky.txt"), 2);
}

/// 取不到（404）报 HTTP 状态，超过上限读到即停、报响应体过大，都不重试。
#[tokio::test(flavor = "multi_thread")]
async fn small_resources_report_missing_and_oversized_bodies() {
    let server = Server::start().await;
    server.put("big.txt", vec![b'x'; 2000]);

    let missing = engine()
        .fetch(&small_source(server.url("gone.txt")), 1024)
        .await
        .unwrap_err();
    let oversized = engine()
        .fetch(&small_source(server.url("big.txt")), 1000)
        .await
        .unwrap_err();

    assert!(
        matches!(
            missing,
            Error::Http {
                kind: HttpErrorKind::Status(404),
                ..
            }
        ),
        "{missing:?}"
    );
    assert!(
        matches!(
            oversized,
            Error::ResponseTooLarge {
                purpose: Purpose::File,
                limit: 1000,
                ..
            }
        ),
        "{oversized:?}"
    );
    assert!(!oversized.retryable());
    assert_eq!((server.hits("gone.txt"), server.hits("big.txt")), (1, 1));
}

/// 取回小资源按 `source.http` 发请求：主机名解析不了的地址经调用方给的代理取得到、带着调用方给的请求头；直连时取不到。
#[tokio::test(flavor = "multi_thread")]
async fn small_resources_follow_the_callers_proxy() {
    let server = Server::start().await;
    server.put("trackers.txt", "udp://tracker.example:1337/announce\n");
    server.require_header("x-token", "secret");
    let plain = server.url("").socket_addrs(|| None).unwrap()[0];
    let mut source = small_source(Url::parse("http://tracker.invalid/trackers.txt").unwrap());
    source.http.headers = vec![("X-Token".into(), "secret".into())];
    source.http.proxy = Proxy::Url(forwarding_proxy(plain).await);

    let fetched = engine().fetch(&source, 1024).await.unwrap();
    source.http.proxy = Proxy::Direct;
    let direct = engine().fetch(&source, 1024).await.unwrap_err();

    assert_eq!(fetched.body, b"udp://tracker.example:1337/announce\n");
    assert!(
        matches!(
            direct,
            Error::Http {
                kind: HttpErrorKind::Connect(_),
                ..
            }
        ),
        "{direct:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn navigation_for_playlists_works_through_download() {
    let server = Server::start().await;
    server.put_navigation(
        "watch",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg0.ts\n#EXT-X-ENDLIST\n",
        "application/vnd.apple.mpegurl",
    );
    server.put("seg0.ts", fixture("benchmark/seg0.ts"));
    let req = request(server.url("watch"), &test_dir("http_navigation_hls"));
    assert!(matches!(
        engine().identify(&req.source).await.unwrap(),
        Resource::Playlist(_)
    ));
    engine().probe(&req.source).await.unwrap();
    run(req).await.unwrap();
    assert_eq!(server.hits("watch"), 6);
    assert_eq!(server.received("seg0.ts", "accept").as_deref(), Some("*/*"));
}

#[tokio::test(flavor = "multi_thread")]
async fn navigation_for_files_keeps_range_and_caller_headers() {
    let server = Server::start().await;
    server.put_navigation("report", "report data", "application/octet-stream");
    let mut source = Source::new(server.url("report"));
    let Resource::File(info) = engine().identify(&source).await.unwrap() else {
        panic!()
    };
    let path = test_dir("http_navigation_file").join("report");
    let mut req = FileRequest::new(source.clone(), FileOutputOptions::new(path.clone()));
    req.expected = Some(Expected::from(&info));
    engine().start_file(req).unwrap().wait().await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"report data");
    assert_eq!(
        server.received("report", "range").as_deref(),
        Some("bytes=0-")
    );
    assert_eq!(server.hits("report"), 4);
    let refused = |e: Error| {
        matches!(
            e,
            Error::Http {
                kind: HttpErrorKind::Status(406),
                ..
            }
        )
    };
    assert!(refused(engine().fetch(&source, 1024).await.unwrap_err()));
    for (name, value) in [("aCcEpT", "application/json"), ("User-AGENT", "custom")] {
        source.http.headers = vec![(name.into(), value.into())];
        assert!(refused(engine().identify(&source).await.unwrap_err()));
        assert_eq!(
            server
                .received("report", &name.to_ascii_lowercase())
                .as_deref(),
            Some(value)
        );
    }
    assert_eq!(server.hits("report"), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn same_length_login_page_is_not_the_expected_file() {
    let dir = test_dir("http_expected_type");
    let server = Server::start().await;
    let mut source = Source::new(server.url("report"));
    source.http.headers = vec![("Accept".into(), "text/html,*/*".into())];
    server.put_navigation("report", "0123456789abcdefgh", "application/octet-stream");
    let Resource::File(info) = engine().identify(&source).await.unwrap() else {
        panic!()
    };
    assert_eq!(info.length, Some(18));
    assert!(!info.accepts_ranges && info.etag.is_none() && info.last_modified.is_none());
    let path = dir.join("out.bin");
    let mut req = FileRequest::new(source, FileOutputOptions::new(path.clone()));
    req.expected = Some(Expected::from(&info));
    let login = "<html>login</html>";
    server.put_navigation("report", login, "Text/HTML; charset=utf-8");
    let error = engine()
        .start_file(req.clone())
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(error, Error::NotExpected { .. }));
    assert!(!error.retryable() && !path.exists());
    assert_eq!(server.hits("report"), 2);
    for (name, expected) in [
        (
            "page",
            Some(Expected {
                content_type: Some("text/html".into()),
                ..Expected::from(&info)
            }),
        ),
        ("unspecified", None),
    ] {
        let path = dir.join(name);
        req.expected = expected;
        req.output = FileOutputOptions::new(path.clone());
        engine()
            .start_file(req.clone())
            .unwrap()
            .wait()
            .await
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), login.as_bytes());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_keep_the_negotiated_representation() {
    let server = Server::start().await;
    server.vary_accept("resource", b"AAAAAAAA", b"BBBBBBBB");
    let path = test_dir("http_vary").join("result");
    let mut request = FileRequest::new(
        Source::new(server.url("resource")),
        FileOutputOptions::new(path.clone()),
    );
    request.chunk_size = std::num::NonZeroU64::new(4);
    engine().start_file(request).unwrap().wait().await.unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"AAAAAAAA");
    assert_eq!(server.hits("resource"), 3);
}

/// 服务端在 HTTP/2 上触发协议错误（如违规发送 `keep-alive` 逐跳头）而 HTTP/1.1 正常时：
/// 首个请求立即无感回落至 HTTP/1.1 并记住该源站，后续同源站分片不再重复尝试 HTTP/2，整片正常下载合并。
#[tokio::test(flavor = "multi_thread")]
async fn http2_protocol_error_falls_back_to_http1_and_remembers_origin() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut config = self_signed_config();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let h2_hits = Arc::new(AtomicUsize::new(0));
    let h1_hits = Arc::new(AtomicUsize::new(0));
    let playlist = Arc::new(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n"
            .to_vec(),
    );
    let seg0 = Arc::new(fixture("ts_a/seg0.ts"));
    let seg1 = Arc::new(fixture("ts_a/seg1.ts"));

    let h2_count = h2_hits.clone();
    let h1_count = h1_hits.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let h2_count = h2_count.clone();
            let h1_count = h1_count.clone();
            let playlist = playlist.clone();
            let seg0 = seg0.clone();
            let seg1 = seg1.clone();
            tokio::spawn(async move {
                let mut tls = acceptor.accept(stream).await.ok()?;
                let alpn = tls.get_ref().1.alpn_protocol().map(|p| p.to_vec());
                if alpn.as_deref() == Some(b"h2") {
                    let mut conn = h2::server::handshake(tls).await.ok()?;
                    while let Some(Ok((_, mut respond))) = conn.accept().await {
                        h2_count.fetch_add(1, Ordering::Relaxed);
                        respond.send_reset(h2::Reason::PROTOCOL_ERROR);
                    }
                } else {
                    while let Some(head) = read_request_head(&mut tls).await {
                        let line = String::from_utf8_lossy(&head);
                        let path = line
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        h1_count.fetch_add(1, Ordering::Relaxed);
                        let (status, body): (&str, &[u8]) = match path {
                            "/index.m3u8" => ("200 OK", &playlist),
                            "/seg0.ts" => ("200 OK", &seg0),
                            "/seg1.ts" => ("200 OK", &seg1),
                            _ => ("404 Not Found", b""),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nKeep-Alive: timeout=5\r\nConnection: keep-alive\r\n\r\n",
                            body.len()
                        );
                        tls.write_all(resp.as_bytes()).await.ok()?;
                        tls.write_all(body).await.ok()?;
                    }
                }
                Some(())
            });
        }
    });

    let dir = test_dir("http2_fallback_http1");
    let url = Url::parse(&format!("https://{addr}/index.m3u8")).unwrap();
    let mut req = request(url, &dir);
    req.source.http.insecure = true;
    req.source.http.retry.attempts = NonZeroU32::MIN;
    let output = run(req).await.unwrap();
    assert!(output.merged.is_some());
    assert!(dir.join("out.mp4").is_file());
    // 仅首次请求触发 HTTP/2 协议错误并切到 HTTP/1.1，后续分片不再重复尝试 HTTP/2
    assert_eq!(h2_hits.load(Ordering::Relaxed), 1);
    assert_eq!(h1_hits.load(Ordering::Relaxed), 3);
}

/// 服务端在 HTTP/2 发出 200 响应头后、传输 DATA 帧中途发送 `RST_STREAM(PROTOCOL_ERROR)`（`hyper` 包装为 `Kind::Body`）时：
/// 即使 `retry.attempts == 1` 无外层重试额度，`get_once` 也能按类型识别 `h2::Error` 并在当次请求内回落至 HTTP/1.1 完成下载。
#[tokio::test(flavor = "multi_thread")]
async fn http2_mid_body_data_protocol_error_falls_back_to_http1_without_retry_budget() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut config = self_signed_config();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let h2_hits = Arc::new(AtomicUsize::new(0));
    let h1_hits = Arc::new(AtomicUsize::new(0));
    let playlist = Arc::new(
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n"
            .to_vec(),
    );
    let seg0 = Arc::new(fixture("ts_a/seg0.ts"));
    let seg1 = Arc::new(fixture("ts_a/seg1.ts"));

    let h2_count = h2_hits.clone();
    let h1_count = h1_hits.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let h2_count = h2_count.clone();
            let h1_count = h1_count.clone();
            let playlist = playlist.clone();
            let seg0 = seg0.clone();
            let seg1 = seg1.clone();
            tokio::spawn(async move {
                let mut tls = acceptor.accept(stream).await.ok()?;
                let alpn = tls.get_ref().1.alpn_protocol().map(|p| p.to_vec());
                if alpn.as_deref() == Some(b"h2") {
                    let mut conn = h2::server::handshake(tls).await.ok()?;
                    while let Some(Ok((_, mut respond))) = conn.accept().await {
                        h2_count.fetch_add(1, Ordering::Relaxed);
                        let resp = http::Response::builder().status(200).body(()).unwrap();
                        let mut body_stream = respond.send_response(resp, false).ok()?;
                        let _ = body_stream.send_data(b"#EXTM3U\n"[..].into(), false);
                        body_stream.send_reset(h2::Reason::PROTOCOL_ERROR);
                    }
                } else {
                    while let Some(head) = read_request_head(&mut tls).await {
                        let line = String::from_utf8_lossy(&head);
                        let path = line
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        h1_count.fetch_add(1, Ordering::Relaxed);
                        let (status, body): (&str, &[u8]) = match path {
                            "/index.m3u8" => ("200 OK", &playlist),
                            "/seg0.ts" => ("200 OK", &seg0),
                            "/seg1.ts" => ("200 OK", &seg1),
                            _ => ("404 Not Found", b""),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nKeep-Alive: timeout=5\r\nConnection: keep-alive\r\n\r\n",
                            body.len()
                        );
                        tls.write_all(resp.as_bytes()).await.ok()?;
                        tls.write_all(body).await.ok()?;
                    }
                }
                Some(())
            });
        }
    });

    let dir = test_dir("http2_mid_body_fallback_http1");
    let url = Url::parse(&format!("https://{addr}/index.m3u8")).unwrap();
    let mut req = request(url, &dir);
    req.source.http.insecure = true;
    req.source.http.retry.attempts = NonZeroU32::MIN;
    let output = run(req).await.unwrap();
    assert!(output.merged.is_some());
    assert!(dir.join("out.mp4").is_file());
    assert_eq!(h2_hits.load(Ordering::Relaxed), 1);
    assert_eq!(h1_hits.load(Ordering::Relaxed), 3);
}
