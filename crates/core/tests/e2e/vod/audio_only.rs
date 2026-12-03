//! 只要音频：有独立音频时不下视频分片，混在视频里的只写音频。

use axum::http::StatusCode;
use hs_m3u8_core::hls::{Renditions, VariantChoice, VariantOrder, VariantPreference};
use hs_m3u8_core::remux::StreamKind;
use hs_m3u8_core::{Error, Output, Target, WorkDirProblem};

use super::{TS_A, put_ts_a};
use crate::server::Server;
use crate::{fixture, request, run, test_dir};

/// 输出里各路流的种类。
fn kinds(output: &Output) -> Vec<StreamKind> {
    let streams = &output.merged.as_ref().unwrap().report.streams;
    streams.iter().map(|s| s.shape.kind()).collect()
}

/// 主播放列表：变体 video.m3u8（TS，混有音频），`separate` 时另引用独立音频 audio.m3u8。
fn put_master(server: &Server, separate: bool) {
    put_ts_a(server, "video.m3u8", 1.0);
    let mut audio =
        String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"audio/init.mp4\"\n");
    server.put("audio/init.mp4", fixture("fmp4_a/audio/init.mp4"));
    for name in ["seg0.m4s", "seg1.m4s", "seg2.m4s"] {
        let path = format!("audio/{name}");
        server.put(&path, fixture(&format!("fmp4_a/{path}")));
        audio += &format!("#EXTINF:1,\n{path}\n");
    }
    server.put("audio.m3u8", audio + "#EXT-X-ENDLIST\n");
    let group = if separate { ",AUDIO=\"aud\"" } else { "" };
    server.put(
        "master.m3u8",
        format!(
            "#EXTM3U\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=1{group}\nvideo.m3u8\n"
        ),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_audio_is_written() {
    for (name, entry, separate) in [
        ("audio_only_separate", "master.m3u8", true),
        ("audio_only_muxed", "master.m3u8", false),
        ("audio_only_media", "video.m3u8", false),
    ] {
        let dir = test_dir(name);
        let server = Server::start().await;
        put_master(&server, separate);
        let mut req = request(server.url(entry), &dir);
        req.audio_only = true;
        let output = run(req).await.unwrap();
        assert_eq!(kinds(&output), [StreamKind::Audio], "{name}");
        let video_hits: usize = TS_A.iter().map(|s| server.hits(s)).sum();
        assert_eq!(video_hits > 0, !separate, "{name}");
        assert_eq!(server.hits("video.m3u8") > 0, !separate, "{name}");
    }
}

/// 中断后续传：照样只要音频的接着下，改要视频的报错。
#[tokio::test(flavor = "multi_thread")]
async fn resuming_keeps_the_choice() {
    let dir = test_dir("audio_only_resume");
    let server = Server::start().await;
    put_master(&server, true);
    server.status("audio/seg2.m4s", StatusCode::FORBIDDEN);
    let mut req = request(server.url("master.m3u8"), &dir);
    req.audio_only = true;
    run(req.clone()).await.unwrap_err();

    let mut with_video = req.clone();
    with_video.audio_only = false;
    let err = run(with_video).await.unwrap_err();
    let mismatch = matches!(
        &err,
        Error::WorkDir {
            problem: WorkDirProblem::TracksMismatch,
            ..
        }
    );
    assert!(mismatch, "{err:?}");

    // 用不到的变体换了一档，照样接着下
    server.put(
        "master.m3u8",
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=640x360,AUDIO=\"aud\"\nvideo.m3u8\n",
    );
    server.put("audio/seg2.m4s", fixture("fmp4_a/audio/seg2.m4s"));
    let output = run(req).await.unwrap();
    assert_eq!(kinds(&output), [StreamKind::Audio]);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_cannot_be_audio_only_are_rejected() {
    let dir = test_dir("audio_only_invalid");
    let server = Server::start().await;
    let mut hls = request(server.url("master.m3u8"), &dir);
    hls.audio_only = true;
    let mut silent = hls.clone();
    hls.output.target = Target::Hls(dir.join("out"));
    silent.source.preference.audio = Renditions::None;
    for req in [hls, silent] {
        let err = run(req).await.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }
}

/// 经 core 的接口按画质上限与语言选，再只要音频。
#[tokio::test(flavor = "multi_thread")]
async fn preferences_apply_to_the_audio() {
    let dir = test_dir("audio_only_preference");
    let server = Server::start().await;
    put_master(&server, true);
    let mut req = request(server.url("master.m3u8"), &dir);
    req.source.preference.variant = VariantChoice::Preferred(VariantPreference {
        max_height: Some(720),
        order: VariantOrder::Compatibility,
    });
    req.source.preference.audio = Renditions::FirstLanguage(vec!["ja".into()]);
    req.audio_only = true;
    assert_eq!(kinds(&run(req).await.unwrap()), [StreamKind::Audio]);
}
