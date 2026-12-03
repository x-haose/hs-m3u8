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

/// 每个分片等限速的时间都长过超时：照样一次下完，不重试。
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_the_limit_is_not_a_timeout() {
    let dir = test_dir("speed_timeouts");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("index.m3u8", playlist(&[0, 1], true));
    let mut req = request(server.url("index.m3u8"), &dir);
    req.source.http.timeouts.read_idle = Duration::from_millis(400);
    req.source.http.timeouts.request = Duration::from_millis(400);
    // 两个分片共 56588 字节，各要等半秒以上
    req.speed_limit = rate(40_000);

    let started = Instant::now();
    let output = engine().start(req).unwrap().wait().await.unwrap();

    assert!(started.elapsed() > Duration::from_secs(1));
    assert_output(&output, &expected_long(&dir, &[0, 1], &[2]));
    assert_eq!((server.hits("seg0.ts"), server.hits("seg1.ts")), (1, 1));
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

/// 文件任务：限得低时先只用一个连接，放开后其余的接上。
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
    assert_eq!(server.seen().len(), 1);
    job.control().set_speed_limit(None);
    let output = tokio::time::timeout(SOON, job.wait())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(std::fs::read(output.path).unwrap(), body);
}
