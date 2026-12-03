//! 限速：等限速的时间不算超时，运行中改立即生效，直播不等引擎的总上限。

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use hs_m3u8_core::FileProgress;

use crate::file::{FileServer, Served, content, file_request};
use crate::live::{STALL, live_request, playlist, put_long};
use crate::server::Server;
use crate::{assert_output, engine, expected_long, request, test_dir};

/// 远大于正常用时：不该等限速的还在等时，到点即失败。
const SOON: Duration = Duration::from_secs(20);

fn rate(bytes: u64) -> Option<NonZeroU64> {
    NonZeroU64::new(bytes)
}

/// 等限速的时间长过超时：照样一次下完，不重试。
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_the_limit_is_not_a_timeout() {
    let dir = test_dir("speed_timeouts");
    let server = Server::start().await;
    put_long(&server, "", &[0]);
    server.put("index.m3u8", playlist(&[0], true));
    let mut req = request(server.url("index.m3u8"), &dir);
    let timeout = Duration::from_secs(2);
    req.source.http.timeouts.read_idle = timeout;
    req.source.http.timeouts.request = timeout;
    // 分片 26696 字节，要等 3 秒左右
    req.speed_limit = rate(9_000);

    let started = Instant::now();
    let output = engine().start(req).unwrap().wait().await.unwrap();

    assert!(started.elapsed() > timeout);
    assert_output(&output, &expected_long(&dir, &[0], &[1]));
    assert_eq!(server.hits("seg0.ts"), 1);
}

/// 引擎与任务的上限都低得下不动，运行中放开后立即接着下。
#[tokio::test(flavor = "multi_thread")]
async fn lifting_the_limits_releases_requests_in_flight() {
    let dir = test_dir("speed_lifted");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("index.m3u8", playlist(&[0, 1], true));
    let engine = engine();
    engine.set_speed_limit(rate(1));
    let mut req = request(server.url("index.m3u8"), &dir);
    req.speed_limit = rate(1);

    let job = engine.start(req).unwrap();
    let mut progress = job.control().progress();
    // 读到了第一个分片的内容，之后按 1 字节每秒要等几个小时
    progress.wait_for(|p| p.received > 1000).await.unwrap();
    assert_eq!(progress.borrow().segments.done, 0);
    engine.set_speed_limit(None);
    job.control().set_speed_limit(None);
    let output = tokio::time::timeout(SOON, job.wait()).await.unwrap();

    assert_output(&output.unwrap(), &expected_long(&dir, &[0, 1], &[2]));
}

/// 直播的分片不等引擎的总上限。
#[tokio::test(flavor = "multi_thread")]
async fn live_recordings_do_not_wait_for_the_engine_limit() {
    let dir = test_dir("speed_live");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let engine = engine();
    engine.set_speed_limit(rate(1));

    let job = engine
        .start(live_request(server.url("live.m3u8"), &dir, STALL))
        .unwrap();
    job.control().stop();
    let output = tokio::time::timeout(SOON, job.wait()).await.unwrap();

    assert_output(&output.unwrap(), &expected_long(&dir, &[0, 1], &[2]));
}

/// 文件任务也限速，放开后立即接着下。
#[tokio::test(flavor = "multi_thread")]
async fn file_downloads_are_limited_too() {
    let dir = test_dir("speed_file");
    let body = content(8 << 20);
    let server = FileServer::start().await;
    server.put("a.bin", Served::new(body.clone()));
    let mut req = file_request(server.url("a.bin"), &dir);
    req.speed_limit = rate(1);

    let job = engine().start_file(req).unwrap();
    let mut progress = job.control().progress();
    progress
        .wait_for(|p: &FileProgress| p.received > 0)
        .await
        .unwrap();
    assert!(progress.borrow().bytes < body.len() as u64);
    job.control().set_speed_limit(None);
    let output = tokio::time::timeout(SOON, job.wait())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(std::fs::read(output.path).unwrap(), body);
}

/// 限得只剩一个连接在传时，服务器出错是普通的失败，不当成它限制了连接数。
#[tokio::test(flavor = "multi_thread")]
async fn failures_of_the_only_connection_do_not_lower_the_connection_limit() {
    let dir = test_dir("speed_failures");
    let served = Served::new(content(8 << 20));
    let server = FileServer::start().await;
    server.put("a.bin", served.clone());
    let mut req = file_request(server.url("a.bin"), &dir);
    req.chunk_size = rate(50_000);
    req.speed_limit = rate(60_000);

    let job = engine().start_file(req).unwrap();
    let mut progress = job.control().progress();
    progress.wait_for(|p| p.received > 0).await.unwrap();
    // 之后的请求都回 503
    let unavailable = Served {
        max_concurrent: Some(0),
        ..served
    };
    server.put("a.bin", unavailable);

    assert!(job.wait().await.is_err());
    assert_eq!(progress.borrow().throttled, None);
}
