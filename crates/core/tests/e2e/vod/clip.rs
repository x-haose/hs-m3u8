//! 只下一段：只取重叠的分片，合并文件按关键帧裁，实际的起止按播放列表的时间线报告。

use std::time::Duration;

use axum::http::StatusCode;
use hs_m3u8_core::{Clip, Error, JobRequest, Output, WorkDirProblem};

use crate::live::{playlist, playlist_in, put_long, put_split_master};
use crate::server::Server;
use crate::{both_targets, engine, fixture, request, run, test_dir};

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

/// 同一任务目录换一段报错，给同一段时接着下。
#[tokio::test(flavor = "multi_thread")]
async fn work_dirs_belong_to_one_clip() {
    let (server, mut req, _dir) = source("clip_other").await;
    server.status("seg1.ts", StatusCode::FORBIDDEN);
    req.clip = clip(0, Some(2000));
    run(req.clone()).await.unwrap_err();
    put_long(&server, "", &[1]);

    let mut other = req.clone();
    other.clip = clip(2000, None);
    let err = run(other).await.unwrap_err();
    let changed = matches!(
        &err,
        Error::WorkDir {
            problem: WorkDirProblem::PlanChanged,
            ..
        }
    );
    assert!(changed, "{err:?}");
    assert_range(&run(req).await.unwrap(), 0, 2000);
}

/// 独立音频的分片比视频的长一点：切点错开一个分片以上也裁在同一处。
#[tokio::test(flavor = "multi_thread")]
async fn separate_audio_is_clipped_at_the_same_time() {
    let dir = test_dir("clip_split");
    let server = Server::start().await;
    put_split_master(&server);
    for (kind, duration) in [("video", "1"), ("audio", "1.021")] {
        put_long(&server, &format!("{kind}/"), &[0, 1, 2, 3]);
        let list = playlist_in(&format!("{kind}/"), &[0, 1, 2, 3], true);
        let list = list.replacen("#EXTINF:1,", &format!("#EXTINF:{duration},"), 1);
        server.put(&format!("{kind}.m3u8"), list);
    }
    for (start, end) in [(2200, 3500), (1000, 2000), (3900, 4000)] {
        let mut req = request(server.url("master.m3u8"), &dir.join(start.to_string()));
        req.clip = clip(start, Some(end));
        let output = run(req).await.unwrap();
        assert_range(&output, start / 1000 * 1000, end);
        let report = &output.merged.unwrap().report;
        let lengths = [0, 1].map(|i: usize| report.streams[i].duration.as_millis());
        assert!(lengths[0].abs_diff(lengths[1]) < 300, "{lengths:?}");
    }
}

/// 4 秒只有开头一个关键帧，切成两片；要后一片里的一段。
async fn long_gop(name: &str) -> (Server, JobRequest) {
    let dir = test_dir(name);
    let server = Server::start().await;
    let mut list = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for name in ["seg0.ts", "seg1.ts"] {
        server.put(name, fixture(&format!("ts_long_gop/{name}")));
        list += &format!("#EXTINF:2,\n{name}\n");
    }
    server.put("index.m3u8", list + "#EXT-X-ENDLIST\n");
    let mut req = request(server.url("index.m3u8"), &dir);
    req.clip = clip(3000, None);
    (server, req)
}

/// 分片不以关键帧开头：往前多取，直到有不晚于起点的。
#[tokio::test(flavor = "multi_thread")]
async fn earlier_segments_are_fetched_until_a_keyframe() {
    let (server, req) = long_gop("clip_keyframe").await;
    let output = run(req).await.unwrap();
    assert_range(&output, 0, 4000);
    assert_eq!((server.hits("seg0.ts"), server.hits("seg1.ts")), (1, 1));
}

/// 往前多取时中断，来源换了内容再续传：报错，不把两份内容拼在一起。
#[tokio::test(flavor = "multi_thread")]
async fn earlier_segments_of_changed_sources_are_not_mixed_in() {
    let (server, req) = long_gop("clip_changed").await;
    server.status("seg0.ts", StatusCode::FORBIDDEN);
    run(req.clone()).await.unwrap_err();

    for i in 0..2 {
        server.put(
            &format!("seg{i}.ts"),
            fixture(&format!("ts_long/seg{i}.ts")),
        );
    }
    let err = run(req).await.unwrap_err();
    let unverified = matches!(
        &err,
        Error::WorkDir {
            problem: WorkDirProblem::SourceUnverified,
            ..
        }
    );
    assert!(unverified, "{err:?}");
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
