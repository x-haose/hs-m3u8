//! 点播：只下一段、解密、轨道与分片（音视频分离、字节范围、EXT-X-GAP）、重试、没写完的分片、失败与续传、回调，以及错误说明与下载
//! 前的拒绝。

mod audio_only;
mod clip;
mod compat;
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
    server.ungate("p0.ts");
    tokio::time::timeout(Duration::from_secs(10), gate_p6.arrived.notified())
        .await
        .expect("提权后应立即请求 p6");
    assert_eq!(server.hits("p1.ts"), 0, "p6 应抢在 p1 之前拉取");

    server.ungate("p6.ts");
    let output = job.wait().await.unwrap();
    assert!(output.merged.is_some());
    assert!(out.is_file());
    server.stop().await;
}

/// 多 Period 静态 DASH + 高级双音轨选轨 + `with_track_info` 下，验证 `VodManifest` 完整列出主轨与双伴随音轨，
/// 且对主轨后段分片提权时同步抢先拉取双伴随音轨同期分片并正确合并为双音轨 MKV。
#[tokio::test(flavor = "multi_thread")]
async fn vod_manifest_and_prioritize_segment_syncs_multi_audio_dash() {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use hs_m3u8_core::remux::{Container, StreamKind};
    use hs_m3u8_core::{
        Engine, JobRequest, MergedFile, OutputOptions, Source, Target, TrackKind, TrackRules,
    };

    let server = Server::start().await;
    for period in ["p0", "p1"] {
        for stream in 0..3 {
            let init = format!("init-stream{stream}.m4s");
            server.put(
                &format!("{period}/{init}"),
                fixture(&format!("benchmark/dash/{init}")),
            );
            for n in 1..=6 {
                let chunk = format!("chunk-stream{stream}-{n:05}.m4s");
                server.put(
                    &format!("{period}/{chunk}"),
                    fixture(&format!("benchmark/dash/{chunk}")),
                );
            }
        }
    }
    let period_xml = |id: &str, start: &str| {
        format!(
            r#"<Period id="{id}" start="{start}">
                <AdaptationSet id="0" contentType="video" segmentAlignment="true" frameRate="25/1" lang="und">
                    <Representation id="0" mimeType="video/mp4" codecs="avc1.64000c" bandwidth="291274" width="320" height="180">
                        <SegmentTemplate timescale="12800" initialization="{id}/init-stream$RepresentationID$.m4s" media="{id}/chunk-stream$RepresentationID$-$Number%05d$.m4s" startNumber="1">
                            <SegmentTimeline><S t="0" d="25600" r="5" /></SegmentTimeline>
                        </SegmentTemplate>
                    </Representation>
                </AdaptationSet>
                <AdaptationSet id="1" contentType="audio" segmentAlignment="true" lang="eng">
                    <Representation id="1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="96281" audioSamplingRate="48000">
                        <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1" />
                        <SegmentTemplate timescale="48000" initialization="{id}/init-stream$RepresentationID$.m4s" media="{id}/chunk-stream$RepresentationID$-$Number%05d$.m4s" startNumber="1">
                            <SegmentTimeline><S t="0" d="95232" /><S d="96256" r="3" /><S d="95744" /></SegmentTimeline>
                        </SegmentTemplate>
                    </Representation>
                </AdaptationSet>
                <AdaptationSet id="2" contentType="audio" segmentAlignment="true" lang="zho">
                    <Representation id="2" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="96254" audioSamplingRate="48000">
                        <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1" />
                        <SegmentTemplate timescale="48000" initialization="{id}/init-stream$RepresentationID$.m4s" media="{id}/chunk-stream$RepresentationID$-$Number%05d$.m4s" startNumber="1">
                            <SegmentTimeline><S t="0" d="95232" /><S d="96256" r="3" /><S d="95744" /></SegmentTimeline>
                        </SegmentTemplate>
                    </Representation>
                </AdaptationSet>
            </Period>"#
        )
    };
    let mpd = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
        <MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT24.0S" minBufferTime="PT4.0S">
            {}
            {}
        </MPD>"#,
        period_xml("p0", "PT0.0S"),
        period_xml("p1", "PT12.0S"),
    );
    server.put("multi.mpd", mpd);

    let gate_head = server.gate("p0/chunk-stream0-00001.m4s");
    let gate_a1_boost = server.gate("p1/chunk-stream1-00003.m4s");
    let gate_a2_boost = server.gate("p1/chunk-stream2-00003.m4s");
    let gate_v_boost = server.gate("p1/chunk-stream0-00005.m4s");

    let dir = crate::test_dir("vod_manifest_multi_audio_dash");
    let out = dir.join("out.mkv");
    let mut source = Source::new(server.url("multi.mpd"));
    source.rules = TrackRules::parse(None, Some("lang=en|zh,each=best"), None, None).unwrap();
    let mut req = JobRequest::new(
        source,
        OutputOptions::new(Target::File(MergedFile {
            path: out.clone(),
            container: Container::Matroska,
        })),
    );
    req.concurrency = NonZeroUsize::new(1).unwrap();

    let engine = Engine::new(NonZeroUsize::new(4).unwrap()).with_track_info();
    let job = engine.start(req).unwrap();
    let control = job.control();

    // heads 探针阶段：track_info 与 vod_manifest 均已就绪
    tokio::time::timeout(Duration::from_secs(10), gate_head.arrived.notified())
        .await
        .expect("等待 p0 首片门控超时");
    let master = control.track_info().expect("主清单选轨信息应已就绪");
    assert_eq!(master.periods.len(), 2);
    assert_eq!(master.selected.audio.len(), 2);

    let manifest = control.vod_manifest().expect("点播清单应已就绪");
    assert_eq!(manifest.tracks.len(), 3);
    assert_eq!(manifest.tracks[0].kind, TrackKind::Video);
    assert_eq!(manifest.tracks[1].kind, TrackKind::Audio);
    assert_eq!(manifest.tracks[2].kind, TrackKind::Audio);
    for track in &manifest.tracks {
        assert_eq!(track.segments.len(), 12);
        assert!(track.segments.iter().all(|s| s.init_file.is_some()));
    }

    // 提权第 0 轨第 10 片（p1/chunk-stream0-00005.m4s，约 20s）：伴随双音轨应同步从 16s（p1/00003）起插队
    let target_seq = manifest.tracks[0].segments[10].sequence;
    control.prioritize_segment(0, target_seq);
    server.ungate("p0/chunk-stream0-00001.m4s");

    // 双伴随音轨的 p1/00003（约 16s）应抢在 p0/00002（2s）之前到达
    tokio::time::timeout(Duration::from_secs(10), gate_a1_boost.arrived.notified())
        .await
        .expect("伴随音轨 1 应抢先拉取 p1/00003");
    assert_eq!(server.hits("p0/chunk-stream0-00002.m4s"), 0);
    assert_eq!(server.hits("p0/chunk-stream1-00002.m4s"), 0);
    assert_eq!(server.hits("p0/chunk-stream2-00002.m4s"), 0);
    server.ungate("p1/chunk-stream1-00003.m4s");

    tokio::time::timeout(Duration::from_secs(10), gate_a2_boost.arrived.notified())
        .await
        .expect("伴随音轨 2 应抢先拉取 p1/00003");
    assert_eq!(server.hits("p0/chunk-stream0-00002.m4s"), 0);
    server.ungate("p1/chunk-stream2-00003.m4s");

    tokio::time::timeout(Duration::from_secs(10), gate_v_boost.arrived.notified())
        .await
        .expect("视频轨目标分片 p1/00005 应抢在 p0/00002 之前到达");
    assert_eq!(server.hits("p0/chunk-stream0-00002.m4s"), 0);
    server.ungate("p1/chunk-stream0-00005.m4s");

    let output = job.wait().await.unwrap();
    let merged = output.merged.expect("应产出双音轨 MKV");
    assert!(out.is_file());
    let kinds: Vec<StreamKind> = merged
        .report
        .streams
        .iter()
        .map(|s| s.shape.kind())
        .collect();
    assert_eq!(
        kinds,
        vec![StreamKind::Video, StreamKind::Audio, StreamKind::Audio]
    );
    assert_eq!(merged.report.streams[0].packets, 600);
    assert_eq!(merged.report.streams[1].packets, 1128);
    assert_eq!(merged.report.streams[2].packets, 1128);
    server.stop().await;
}
