//! 点播：只下一段、解密、轨道与分片（音视频分离、字节范围、EXT-X-GAP）、重试、没写完的分片、失败与续传、回调，以及错误说明与下载
//! 前的拒绝。

mod audio_only;
mod clip;
mod decrypt;
mod errors;
mod hooks;
mod incomplete;
mod resume;
mod retry;
mod subtitles;
mod tracks;

use std::path::Path;

use hs_m3u8_remux::DiscontinuityGroup;

use crate::server::Server;
use crate::{all, expected, fixture, track};

/// ts_a 的分片（H.264 + AAC 的 TS）。
const TS_A: [&str; 2] = ["seg0.ts", "seg1.ts"];

/// ts_a 两个分片单轨合并的期望输出。
fn expected_ts_a(dir: &Path) -> Vec<u8> {
    let tracks = vec![track("ts_a", None, &TS_A)];
    expected(dir, &[all()], &[DiscontinuityGroup { tracks }])
}

/// ts_a 的两个分片，明文；`duration` 为每个分片声明的时长。
fn put_ts_a(server: &Server, playlist: &str, duration: f64) {
    for name in TS_A {
        server.put(name, fixture(&format!("ts_a/{name}")));
    }
    server.put(
        playlist,
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:{duration},\nseg0.ts\n\
             #EXTINF:{duration},\nseg1.ts\n#EXT-X-ENDLIST\n"
        ),
    );
}

#[tokio::test]
async fn vod_manifest_and_prioritize_segment_hoists_later_piece() {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use hs_m3u8_core::{Engine, JobRequest, OutputOptions, Source, TrackKind};

    let server = Server::start().await;
    let mut m3u8 = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..8 {
        if i == 4 {
            m3u8.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let name = format!("p{i}.ts");
        let src = format!("ts_long/seg{}.ts", i % 4);
        server.put(&name, fixture(&src));
        m3u8.push_str(&format!("#EXTINF:1.0,\n{name}\n"));
    }
    m3u8.push_str("#EXT-X-ENDLIST\n");
    server.put("index.m3u8", m3u8);
    let gate_p0 = server.gate("p0.ts");
    let gate_p6 = server.gate("p6.ts");

    let dir = crate::test_dir("vod_manifest_prioritize");
    let out = dir.join("out.mp4");
    let mut req = JobRequest::new(
        Source::new(server.url("index.m3u8")),
        OutputOptions::new(crate::mp4_target(&out)),
    );
    req.concurrency = NonZeroUsize::new(1).unwrap();

    let engine = Engine::new(NonZeroUsize::new(4).unwrap());
    let job = engine.start(req).unwrap();
    let control = job.control();

    // 在 heads 探针阶段（p0 刚到达门控）manifest 已定稿且列出全部 8 片
    tokio::time::timeout(Duration::from_secs(10), gate_p0.arrived.notified())
        .await
        .expect("等待 p0 门控超时");
    let manifest = control.vod_manifest().expect("点播清单应已就绪");
    assert_eq!(manifest.tracks.len(), 1);
    assert_eq!(manifest.tracks[0].kind, TrackKind::Video);
    assert_eq!(manifest.tracks[0].segments.len(), 8);
    assert_eq!(manifest.tracks[0].segments[6].sequence, 6);
    assert!(manifest.tracks[0].segments[6].file_name.ends_with(".seg"));

    // 即使在 heads 探针阶段提前调用提权，进入主下载阶段后也应立即先拉 p6 而不是 p1
    control.prioritize_segment(0, 6);
    gate_p0.release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(10), gate_p6.arrived.notified())
        .await
        .expect("提权后应立即请求 p6");
    assert_eq!(server.hits("p1.ts"), 0, "p6 应抢在 p1 之前拉取");

    gate_p6.release.notify_waiters();
    let output = job.wait().await.unwrap();
    assert!(output.merged.is_some());
    assert!(out.is_file());
    server.stop().await;
}
