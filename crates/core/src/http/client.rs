//! HTTP 客户端：按任务的超时、TLS、Cookie 与代理设置建；跟系统代理时随系统设置更新。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::HeaderValue;
use tokio::time::Instant;
use url::Url;

use super::classify::chain_text;
use crate::Error;
use crate::ident::bare_url;
use crate::proxy::{self, SystemProxy};
use crate::request::{HttpOptions, Proxy};

use super::Redirects;

/// 系统代理多久重读一次：设置改了（如代理软件换了端口）几秒内新的请求就照新设置走，又不必每个请求都读。
const SYSTEM_PROXY_TTL: Duration = Duration::from_secs(5);

/// HTTP/2 响应头的总大小上限（字节，按 RFC 9113 的算法：每项的名与值的字节数再加 32），同 Chrome。HTTP 库默认的
/// 16 KiB 收不下有的网站（如 YouTube 网页的响应头约 20 KiB），超过时整个请求失败。
const MAX_RESPONSE_HEADER_LIST: u32 = 256 * 1024;

/// HTTP/2 连接级的接收窗口，字节：大过同一连接上各个流的窗口（各 2 MiB）之和。等限速而没读的分片占满它时，同一连接上的
/// 播放列表与 key 也收不到。
const CONNECTION_WINDOW: u32 = 1 << 30;

/// 本任务的 Cookie 存储：调用方给的（见 [`crate::CookieStore`]）或本任务自己的，换客户端时沿用。
pub(super) struct Cookies(pub(super) Box<dyn reqwest::cookie::CookieStore>);

impl reqwest::cookie::CookieStore for Cookies {
    fn set_cookies(&self, headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        self.0.set_cookies(headers, url);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        self.0.cookies(url)
    }
}

/// 建客户端要的设置（代理除外）。
struct Config {
    /// 建立连接的时限；读空闲与整次尝试的由 [`super::Clock`] 计
    connect_timeout: Duration,
    redirects: Redirects,
    insecure: bool,
    cookies: Arc<Cookies>,
}

/// 请求经不经代理、经哪个。
enum Route<'a> {
    Direct,
    Fixed(&'a Url),
    System(&'a SystemProxy),
}

/// 固定代理（直连或显式代理）或系统代理各自持有的双客户端对：`http1` 按需惰性构建。
struct ClientPair {
    default: reqwest::Client,
    http1: Option<reqwest::Client>,
}

/// 固定的路由配置。
enum FixedRoute {
    Direct,
    Url(Url),
}

impl FixedRoute {
    fn as_route(&self) -> Route<'_> {
        match self {
            FixedRoute::Direct => Route::Direct,
            FixedRoute::Url(url) => Route::Fixed(url),
        }
    }
}

/// 发请求用的客户端：默认自动协商 HTTP/2 与 HTTP/1.1；遇到违规发送 HTTP/2 协议错误头的源站时，
/// 按源站记忆并惰性切换至同配置、同 Cookie 存储的 HTTP/1.1 客户端。
pub(super) struct Clients {
    config: Config,
    kind: Kind,
    /// 已回落到 HTTP/1.1 的源站集合（按 `scheme + host + port` 隔离），跨 `Streaming` 共享
    http1_origins: Arc<Mutex<HashSet<url::Origin>>>,
}

enum Kind {
    /// 代理固定：直连或调用方给的地址
    Fixed {
        route: FixedRoute,
        pair: Mutex<ClientPair>,
    },
    /// 跟系统代理（[`Proxy::System`]）
    System(Box<Following>),
}

/// 跟系统代理时的客户端。
struct Following {
    current: Mutex<Current>,
}

/// 跟系统代理时当前的客户端。
struct Current {
    /// 读系统代理的时刻
    read_at: Instant,
    proxy: Option<SystemProxy>,
    pair: ClientPair,
}

impl Clients {
    /// 按 `options`（已校验过）建；跟系统代理时读一次系统代理，读不出或值用不了时报 [`Error::SystemProxy`]。
    pub(super) fn new(
        options: &HttpOptions,
        cookies: Cookies,
        redirects: Redirects,
    ) -> Result<Self, Error> {
        let config = Config {
            connect_timeout: options.timeouts.connect,
            redirects,
            insecure: options.insecure,
            cookies: Arc::new(cookies),
        };
        let kind = match &options.proxy {
            Proxy::Direct => Kind::Fixed {
                pair: Mutex::new(ClientPair {
                    default: build(&config, Route::Direct, false)?,
                    http1: None,
                }),
                route: FixedRoute::Direct,
            },
            Proxy::Url(url) => Kind::Fixed {
                pair: Mutex::new(ClientPair {
                    default: build(&config, Route::Fixed(url), false)?,
                    http1: None,
                }),
                route: FixedRoute::Url(url.clone()),
            },
            Proxy::System => {
                let proxy = proxy::system_proxy()?;
                let default = build(&config, system_route(proxy.as_ref()), false)?;
                let current = Current {
                    read_at: Instant::now(),
                    proxy,
                    pair: ClientPair {
                        default,
                        http1: None,
                    },
                };
                Kind::System(Box::new(Following {
                    current: Mutex::new(current),
                }))
            }
        };
        Ok(Clients {
            config,
            kind,
            http1_origins: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// 供流式读取阶段在读体中途遇到 HTTP/2 协议错误时记录源站降级。
    pub(super) fn http1_origins(&self) -> Arc<Mutex<HashSet<url::Origin>>> {
        self.http1_origins.clone()
    }

    /// 这次尝试用的客户端与是否已走 HTTP/1.1。跟系统代理时距上次读取满 [`SYSTEM_PROXY_TTL`] 就重读，设置变了就换一个按新设置建的；
    /// 读不出或值用不了时报 [`Error::SystemProxy`]，同开始任务时。
    pub(super) fn get(&self, url: &Url) -> Result<(reqwest::Client, bool), Error> {
        let prefer_http1 = self
            .http1_origins
            .lock()
            .expect("源站降级集合持锁期间不会 panic")
            .contains(&url.origin());
        let client = self.select(prefer_http1)?;
        Ok((client, prefer_http1))
    }

    /// 将 `origins` 标记为使用 HTTP/1.1 并返回当前路由下的 HTTP/1.1 客户端。
    pub(super) fn fallback_http1(&self, origins: &[url::Origin]) -> Result<reqwest::Client, Error> {
        {
            let mut set = self
                .http1_origins
                .lock()
                .expect("源站降级集合持锁期间不会 panic");
            for origin in origins {
                set.insert(origin.clone());
            }
        }
        self.select(true)
    }

    fn select(&self, http1_only: bool) -> Result<reqwest::Client, Error> {
        match &self.kind {
            Kind::Fixed { route, pair } => {
                let mut guard = pair
                    .lock()
                    .expect("持锁期间只克隆或惰性建客户端，不会 panic");
                if http1_only {
                    if let Some(client) = &guard.http1 {
                        return Ok(client.clone());
                    }
                    let client = build(&self.config, route.as_route(), true)?;
                    guard.http1 = Some(client.clone());
                    Ok(client)
                } else {
                    Ok(guard.default.clone())
                }
            }
            Kind::System(following) => {
                let mut current = following
                    .current
                    .lock()
                    .expect("持锁期间只读系统代理、建客户端，不会 panic");
                let now = Instant::now();
                if now.duration_since(current.read_at) >= SYSTEM_PROXY_TTL {
                    let proxy = proxy::system_proxy()?;
                    if proxy != current.proxy {
                        current.pair = ClientPair {
                            default: build(&self.config, system_route(proxy.as_ref()), false)?,
                            http1: None,
                        };
                        current.proxy = proxy;
                    }
                    current.read_at = now;
                }
                if http1_only {
                    if let Some(client) = &current.pair.http1 {
                        return Ok(client.clone());
                    }
                    let client = build(&self.config, system_route(current.proxy.as_ref()), true)?;
                    current.pair.http1 = Some(client.clone());
                    Ok(client)
                } else {
                    Ok(current.pair.default.clone())
                }
            }
        }
    }
}

fn system_route(proxy: Option<&SystemProxy>) -> Route<'_> {
    proxy.map_or(Route::Direct, Route::System)
}

fn build(config: &Config, route: Route<'_>, http1_only: bool) -> Result<reqwest::Client, Error> {
    // 不自动写 Referer：开着时 reqwest 跟随重定向会把它换成上一跳的地址，盖掉调用方给的
    // User-Agent 按请求补（见 browser.rs），这里不设默认的
    let builder = reqwest::Client::builder()
        .referer(false)
        .cookie_provider(config.cookies.clone())
        .connect_timeout(config.connect_timeout)
        // 本库要原样的字节：别的依赖打开 reqwest 的压缩特性时也不自动解压
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .tls_danger_accept_invalid_certs(config.insecure);
    let builder = if http1_only {
        builder.http1_only()
    } else {
        builder
            .http2_max_header_list_size(MAX_RESPONSE_HEADER_LIST)
            .http2_initial_connection_window_size(CONNECTION_WINDOW)
    };
    let builder = match config.redirects {
        Redirects::Follow => builder,
        Redirects::Return => builder.redirect(reqwest::redirect::Policy::none()),
    };
    let builder = match route {
        Route::Direct => builder.no_proxy(),
        Route::Fixed(url) => {
            let proxy = reqwest::Proxy::all(url.as_str()).map_err(|e| {
                Error::InvalidInput(format!(
                    "代理地址不可用 {}：{}",
                    bare_url(url),
                    e.without_url()
                ))
            })?;
            builder.proxy(proxy)
        }
        Route::System(system) => {
            let system = system.clone();
            builder.proxy(reqwest::Proxy::custom(move |url| {
                system.proxy_for(url).cloned()
            }))
        }
    };
    builder
        .build()
        .map_err(|e| Error::HttpClientInit(chain_text(&e)))
}
