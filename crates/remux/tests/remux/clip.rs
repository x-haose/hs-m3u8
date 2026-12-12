//! 只要一段：从不晚于起点的最近一个关键帧起，各路流从同一时刻起，到终点为止；裁出的都解得出。

use std::path::Path;
use std::time::Duration;

use hs_m3u8_remux::{
    Clip, Container, Control, Error, FileInput, MediaReport, Streams, merge_files,
};

use crate::media::decode_video;
use crate::{earliest, fixtures, group, remux, span, timelines, track, work_dir};

fn secs(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds)
}

fn control(start: f64, end: Option<f64>) -> Control {
    Control {
        clip: Some(Clip {
            start: secs(start),
            end: end.map(secs),
        }),
        ..Control::default()
    }
}

/// 报告的起点为 `start`，输出从 0 起、到 `end`（都是内容里的时刻，秒）为止，末尾可以多出几帧；各路流同时开始，视频的每个
/// 包都解出一帧。
fn assert_clipped(output: &Path, report: &MediaReport, start: f64, end: f64, what: &str) {
    let clip = report.clip.unwrap();
    let ends = |found: f64, wanted: f64| (-0.1..0.3).contains(&(found - wanted));
    assert!(
        (clip.start.as_secs_f64() - start).abs() < 0.1,
        "{what} {clip:?}"
    );
    assert!(
        ends(clip.end.unwrap().as_secs_f64(), end),
        "{what} {clip:?}"
    );
    let (video, audio) = timelines(output);
    for timeline in [&video, &audio].into_iter().filter(|t| !t.is_empty()) {
        let (first, length) = (earliest(timeline), span(timeline));
        assert!(first.abs() < 0.05, "{what} 从 {first} 起");
        assert!(ends(length, end - start), "{what} 时长 {length}");
    }
    if !video.is_empty() {
        let packets = video.len();
        assert_eq!(decode_video(output), (packets, 0, packets), "{what}");
    }
}

/// 音视频混在一起的 TS 与分开的 fMP4；每秒一个关键帧。
#[test]
fn hls_is_clipped_at_keyframes() {
    let dir = work_dir("clip_hls");
    let output = dir.join("ts.mp4");
    let long = group([track("ts_long")]);
    let report = remux(&[Streams::All], &[long], &output, &control(1.5, Some(2.6))).unwrap();
    assert_clipped(&output, &report, 1.0, 2.6, "TS");

    let output = dir.join("split.mp4");
    let split = group([track("fmp4_a/video"), track("fmp4_a/audio")]);
    let streams = [Streams::Video, Streams::Audio];
    let report = remux(&streams, &[split], &output, &control(1.2, None)).unwrap();
    assert_clipped(&output, &report, 1.0, 2.0, "fMP4");
}

/// 起点的关键帧后面有参考上一个 GOP 的前导帧：去掉它们，其余都解得出。
#[test]
fn leading_frames_of_the_start_are_dropped() {
    let dir = work_dir("clip_open_gop");
    for name in ["ts_h264_open_gop", "ts_hevc_open_gop", "ts_hevc_radl"] {
        let whole = dir.join(format!("{name}_whole.mp4"));
        let all = remux(
            &[Streams::Video],
            &[group([track(name)])],
            &whole,
            &Control::default(),
        )
        .unwrap();
        let end = all.streams[0].duration.as_secs_f64();
        let output = dir.join(format!("{name}.mp4"));
        let clip = control(end / 2.0, None);
        let report = remux(&[Streams::Video], &[group([track(name)])], &output, &clip).unwrap();
        let start = report.clip.unwrap().start.as_secs_f64();
        assert!(start <= end / 2.0, "{name} {start}");
        assert_clipped(&output, &report, start, end, name);
    }
}

/// 分开的视频与音频文件、单个文件、只有音频的文件。
#[test]
fn files_are_clipped_together() {
    let dir = work_dir("clip_files");
    let input = |name: &str, streams| FileInput {
        path: fixtures().join("files").join(name),
        streams,
    };
    let video = || input("video_h264_frag.mp4", Streams::Video);
    let audio = || input("audio_aac.m4a", Streams::Audio);
    let end = span(&timelines(&video().path).0);
    for (what, inputs) in [
        ("分开的", vec![video(), audio()]),
        ("视频", vec![video()]),
        ("音频", vec![audio()]),
        ("混在一起的", vec![input("av_h264_aac.ts", Streams::All)]),
    ] {
        let output = dir.join(format!("{what}.mp4"));
        let clip = control(end / 2.0, Some(end * 0.9));
        let report = merge_files(&inputs, &output, Container::Mp4, &clip).unwrap();
        let start = report.clip.unwrap().start.as_secs_f64();
        assert!(start <= end / 2.0 + 0.05, "{what} {start}");
        assert_clipped(&output, &report, start, end * 0.9, what);
    }
}

/// 起点在内容之外、终点不晚于起点。
#[test]
fn clips_outside_the_content_are_errors() {
    let dir = work_dir("clip_errors");
    let output = dir.join("out.mp4");
    for streams in [Streams::All, Streams::Audio] {
        let long = [group([track("ts_long")])];
        let beyond = remux(
            std::slice::from_ref(&streams),
            &long,
            &output,
            &control(60.0, None),
        )
        .unwrap_err();
        let Error::ClipBeyondEnd { duration } = beyond else {
            panic!("实际 {beyond:?}");
        };
        assert!((duration.as_secs_f64() - 4.0).abs() < 0.2, "{duration:?}");
        let empty = remux(&[streams], &long, &output, &control(2.0, Some(2.0)));
        assert!(matches!(empty, Err(Error::EmptyClip)), "{empty:?}");
    }
}
