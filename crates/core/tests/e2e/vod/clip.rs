//! 只下一段：只取重叠的分片，合并文件按关键帧裁，实际的起止按播放列表的时间线报告。

use std::time::Duration;

use hs_m3u8_core::{Clip, Error, JobRequest, Output};

use crate::live::{playlist, put_long};
use crate::server::Server;
use crate::{both_targets, engine, request, run, test_dir};

fn clip(start: u64, end: Option<u64>) -> Option<Clip> {
    Some(Clip {
        start: Duration::from_millis(start),
        end: end.map(Duration::from_millis),
    })
}

/// 合并文件实际的起止（毫秒）与 `start`、`end` 差不过几帧。
fn assert_range(output: &Output, start: u64, end: u64) {
    let found = output.merged.as_ref().unwrap().report.clip.unwrap();
    let off = |time: Duration, wanted: u64| time.as_millis().abs_diff(u128::from(wanted));
    assert!(off(found.start, start) < 100, "{found:?}");
    assert!(off(found.end.unwrap(), end) < 300, "{found:?}");
}

/// 四个各 1 秒的分片，第 2、3 个之间不连续。
async fn source(name: &str) -> (Server, JobRequest, std::path::PathBuf) {
    let dir = test_dir(name);
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    let text = playlist(&[0, 1, 2, 3], true);
    let text = text.replace("#EXTINF:1,\nseg2", "#EXT-X-DISCONTINUITY\n#EXTINF:1,\nseg2");
    server.put("index.m3u8", text);
    let req = request(server.url("index.m3u8"), &dir);
    (server, req, dir)
}

/// 跨不连续段的一段：只下重叠的分片，进度只算它们；本地 HLS 按整个分片。
#[tokio::test(flavor = "multi_thread")]
async fn only_overlapping_segments_are_downloaded() {
    let (server, mut req, dir) = source("clip_overlap").await;
    req.output.target = both_targets(dir.join("out.mp4"), dir.join("hls"));
    req.clip = clip(1200, Some(2500));
    let job = engine().start(req).unwrap();
    let progress = job.control().progress();
    let output = job.wait().await.unwrap();

    assert_range(&output, 1000, 2500);
    let hits = [0, 1, 2, 3].map(|i| server.hits(&format!("seg{i}.ts")));
    assert_eq!(hits, [0, 1, 1, 0]);
    let last = progress.borrow().clone();
    assert_eq!((last.segments.done, last.segments.total), (2, 2));
    assert_eq!(last.duration, Duration::from_secs(2));
    let index = std::fs::read_to_string(dir.join("hls/index.m3u8")).unwrap();
    assert_eq!(index.matches("#EXTINF").count(), 2);
}

/// 同一任务目录换一段：已下的沿用，不在新的一段里的不计入进度。
#[tokio::test(flavor = "multi_thread")]
async fn another_clip_reuses_the_work_dir() {
    let (_server, mut req, _dir) = source("clip_reuse").await;
    req.output.keep_work_dir = true;
    req.output.overwrite = true;
    req.clip = clip(0, Some(2000));
    run(req.clone()).await.unwrap();

    req.clip = clip(1500, None);
    let job = engine().start(req).unwrap();
    let progress = job.control().progress();
    let output = job.wait().await.unwrap();

    assert_range(&output, 1000, 4000);
    let last = progress.borrow().clone();
    assert_eq!((last.segments.done, last.segments.total), (3, 3));
    assert_eq!(last.duration, Duration::from_secs(3));
}

/// 标了 EXT-X-GAP 而合并不了的段不在输出里，起止仍按播放列表的时间线。
#[tokio::test(flavor = "multi_thread")]
async fn skipped_groups_do_not_shift_the_clip() {
    let (server, mut req, _dir) = source("clip_skipped").await;
    let text = playlist(&[0, 1, 2, 3], true)
        .replace(
            "#EXTINF:1,\nseg1",
            "#EXT-X-DISCONTINUITY\n#EXT-X-GAP\n#EXTINF:1,\nseg1",
        )
        .replace("#EXTINF:1,\nseg2", "#EXT-X-DISCONTINUITY\n#EXTINF:1,\nseg2");
    server.put("index.m3u8", text);
    req.clip = clip(0, Some(3000));
    let output = run(req).await.unwrap();

    assert_range(&output, 0, 3000);
    let report = &output.merged.unwrap().report;
    let length = report.streams[0].duration.as_millis();
    assert!((1900..2300).contains(&length), "{length}");
}

#[tokio::test(flavor = "multi_thread")]
async fn impossible_clips_have_their_own_errors() {
    let (server, mut req, _dir) = source("clip_errors").await;
    req.clip = clip(4000, None);
    let err = run(req.clone()).await.unwrap_err();
    let Error::ClipBeyondEnd { duration } = err else {
        panic!("实际 {err:?}");
    };
    assert_eq!(duration, Duration::from_secs(4));

    req.clip = clip(1000, Some(1000));
    let err = engine().start(req.clone()).err().unwrap();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");

    server.put("index.m3u8", playlist(&[0, 1], false));
    req.clip = clip(0, None);
    let err = run(req).await.unwrap_err();
    assert!(matches!(err, Error::ClipLive), "{err:?}");
}
