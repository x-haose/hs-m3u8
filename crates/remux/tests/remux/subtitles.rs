//! 字幕轨：WebVTT 分片按 X-TIMESTAMP-MAP 对齐到画面，封进 Matroska（SubRip）或 MP4（mov_text），轨道写上标注。

use std::path::{Path, PathBuf};
use std::time::Duration;

use hs_m3u8_remux::{
    Clip, Container, Control, DiscontinuityGroup, ExternalAudio, ExternalInputs, ExternalSubtitle,
    Label, Segment, Shape, StreamKind, Streams, SubtitleMode, Track, TrackSegments,
    align_subtitles, remux_with_external,
};

use crate::media::MediaFile;
use crate::{fixtures, group, track, work_dir};

/// ts_a 第 0 组最早的 PTS（音频的第一个包），90 kHz：字幕的 MPEGTS 写它时，本地时刻即输出时刻。
const TS_A_START: u64 = 131_280;

/// 在 `dir` 里写两个字幕分片：第二片重写了跨片的第一条 cue（应去重）。
fn vtt_track(dir: &Path) -> TrackSegments {
    let header = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{TS_A_START},LOCAL:00:00:00.000\n\n");
    let first = "00:00.500 --> 00:01.500\n<b>一</b>\n\n00:00.800 --> 00:01.200\n二\n";
    let second =
        "00:00.500 --> 00:01.500\n<b>一</b>\n\n00:01.500 --> 00:01.900 line:0\n三 &amp; 四\n";
    let segments = [first, second]
        .iter()
        .enumerate()
        .map(|(i, body)| {
            let path = dir.join(format!("sub{i}.vtt"));
            std::fs::write(&path, format!("{header}{body}")).unwrap();
            Segment {
                path,
                duration_us: 1_000_000,
            }
        })
        .collect();
    TrackSegments {
        init: None,
        segments,
        gaps: Vec::new(),
    }
}

fn tracks() -> Vec<Track> {
    vec![
        Track {
            streams: Streams::All,
            label: Label::default(),
        },
        Track {
            streams: Streams::Subtitles,
            label: Label {
                language: Some("zh-Hans".into()),
                name: None,
                default: true,
                forced: false,
            },
        },
    ]
}

/// 输出里的字幕流。
struct SubtitleStream {
    codec: String,
    language: String,
    title: String,
    default: bool,
    /// (起点毫秒, 时长毫秒, 内容)
    packets: Vec<(i64, i64, Vec<u8>)>,
}

fn subtitle_stream(path: &Path) -> SubtitleStream {
    let file = MediaFile::open(path).unwrap();
    let stream = file.first(StreamKind::Subtitle).unwrap();
    let (num, den) = stream.time_base;
    let ms = |ts: i64| ts * 1000 * i64::from(num) / i64::from(den);
    let packets = file
        .packets()
        .into_iter()
        .filter(|p| p.stream == stream.index)
        .map(|p| (ms(p.pts.unwrap()), ms(p.duration), p.data))
        .collect();
    SubtitleStream {
        codec: stream.codec.to_owned(),
        language: stream.language,
        title: stream.title,
        default: stream.default,
        packets,
    }
}

fn merged(container: Container, name: &str) -> (PathBuf, hs_m3u8_remux::Merged) {
    let dir = work_dir(name);
    let output = dir.join(name);
    let groups: Vec<DiscontinuityGroup> = vec![group([track("ts_a"), vtt_track(&dir)])];
    let merged = hs_m3u8_remux::remux(
        &tracks(),
        &groups,
        &output,
        container,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    (output, merged)
}

/// Matroska：每条 cue 一个 SubRip 包，重叠的照样重叠，跨片重复的只留一条；语言写书目代码，标题写原标签。
#[test]
fn subtitles_are_aligned_and_embedded_in_matroska() {
    let (output, merged) = merged(Container::Matroska, "sub.mkv");
    let shapes: Vec<Shape> = merged.report.streams.iter().map(|s| s.shape).collect();
    assert_eq!(shapes[2], Shape::Subtitle { codec: "subrip" });
    assert_eq!(merged.report.streams[2].packets, 3);
    let starts: Vec<i64> = merged.subtitles[0]
        .cues
        .iter()
        .map(|c| c.start_us)
        .collect();
    assert_eq!(starts, [500_000, 800_000, 1_500_000]);

    let SubtitleStream {
        codec,
        language,
        title,
        default,
        packets,
    } = subtitle_stream(&output);
    assert_eq!(
        (codec.as_str(), language.as_str(), title.as_str(), default),
        ("subrip", "chi", "zh-Hans", true)
    );
    assert_eq!(
        packets,
        [
            (500, 1000, b"<b>\xe4\xb8\x80</b>".to_vec()),
            (800, 400, "二".as_bytes().to_vec()),
            (1500, 400, "三 & 四".as_bytes().to_vec()),
        ]
    );
}

/// MP4：mov_text 同一时刻一个样本，重叠的合成一段；封装器在空档与末尾补清屏的空样本；语言写术语代码。
#[test]
fn subtitles_are_sliced_into_mov_text_for_mp4() {
    let (output, merged) = merged(Container::Mp4, "sub.mp4");
    assert_eq!(
        merged.report.streams[2].shape,
        Shape::Subtitle { codec: "mov_text" }
    );
    let SubtitleStream {
        codec,
        language,
        packets,
        ..
    } = subtitle_stream(&output);
    assert_eq!((codec.as_str(), language.as_str()), ("mov_text", "zho"));
    let sample = |text: &str| {
        let mut s = u16::try_from(text.len()).unwrap().to_be_bytes().to_vec();
        s.extend_from_slice(text.as_bytes());
        s
    };
    let timed: Vec<(i64, Vec<u8>)> = packets
        .into_iter()
        .filter(|(_, _, data)| data.len() > 2)
        .map(|(start, _, data)| (start, data))
        .collect();
    assert_eq!(
        timed,
        [
            (500, sample("一")),
            (800, sample("一\n二")),
            (1200, sample("一")),
            (1500, sample("三 & 四")),
        ]
    );
}

/// 没有文字的 cue 不封进输出、计入丢掉的 cue：只有时间行的 cue 两种容器都不写；只有样式标签的，SubRip 保留标签照写，
/// mov_text 只留纯文字、不写。另存用的 cue 不受影响。
#[test]
fn cues_without_text_are_not_embedded() {
    let dir = work_dir("sub_blank");
    let header = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{TS_A_START},LOCAL:00:00:00.000\n\n");
    let body = "00:00.500 --> 00:00.700\n\n00:00.800 --> 00:01.000\n<i></i>\n\n00:01.200 --> 00:01.500\n五\n";
    let path = dir.join("blank.vtt");
    std::fs::write(&path, format!("{header}{body}")).unwrap();
    let subtitles = TrackSegments {
        init: None,
        segments: vec![Segment {
            path,
            duration_us: 1_000_000,
        }],
        gaps: Vec::new(),
    };
    let groups = vec![group([track("ts_a"), subtitles])];
    for (container, name, written, discarded) in [
        (Container::Matroska, "blank.mkv", 2, 1),
        (Container::Mp4, "blank.mp4", 1, 2),
    ] {
        let output = dir.join(name);
        let merged = hs_m3u8_remux::remux(
            &tracks(),
            &groups,
            &output,
            container,
            SubtitleMode::Embed,
            &Control::default(),
        )
        .unwrap();
        let report = &merged.report.streams[2];
        assert_eq!(
            (report.packets, report.discarded_cues),
            (written, discarded),
            "{name}"
        );
        assert_eq!(merged.subtitles[0].cues.len(), 3, "{name}");
        let texts: Vec<Vec<u8>> = subtitle_stream(&output)
            .packets
            .into_iter()
            .map(|(_, _, data)| data)
            .filter(|data| data.len() > 2)
            .collect();
        let expected: Vec<Vec<u8>> = match container {
            Container::Matroska => vec![b"<i></i>".to_vec(), "五".as_bytes().to_vec()],
            Container::Mp4 => vec![[&[0, 3], "五".as_bytes()].concat()],
        };
        assert_eq!(texts, expected, "{name}");
    }
}

/// 不封进输出时只给出对齐后的 cue，输出里没有字幕流。
#[test]
fn subtitles_can_be_left_out_of_the_output() {
    let dir = work_dir("sub_separate");
    let output = dir.join("out.mkv");
    let groups = vec![group([track("ts_a"), vtt_track(&dir)])];
    let merged = hs_m3u8_remux::remux(
        &tracks(),
        &groups,
        &output,
        Container::Matroska,
        SubtitleMode::CuesOnly,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(merged.report.streams.len(), 2);
    assert_eq!(merged.subtitles[0].cues.len(), 3);
}

/// 几条音频轨各成一路，语言换成 ISO 639-2，名称照写；没有标默认的时第一路音频为默认。
#[test]
fn audio_tracks_carry_their_labels() {
    let dir = work_dir("labels");
    let output = dir.join("labels.mkv");
    let audio = |language: &str, name: Option<&str>| Track {
        streams: Streams::Audio,
        label: Label {
            language: Some(language.into()),
            name: name.map(str::to_owned),
            ..Label::default()
        },
    };
    let tracks = [
        Track {
            streams: Streams::Video,
            label: Label::default(),
        },
        audio("de-AT", Some("Deutsch")),
        audio("yue", None),
    ];
    let groups = vec![group([track("ts_a"), track("ts_a"), track("ts_a")])];
    hs_m3u8_remux::remux(
        &tracks,
        &groups,
        &output,
        Container::Matroska,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();

    let labels: Vec<(String, String, bool)> = MediaFile::open(&output)
        .unwrap()
        .streams()
        .into_iter()
        .filter(|s| s.kind == Some(StreamKind::Audio))
        .map(|s| (s.language, s.title, s.default))
        .collect();
    assert_eq!(
        labels,
        [
            ("ger".into(), "Deutsch".into(), true),
            // 链接的 FFmpeg 读 Matroska 时语言为 und 的不给出
            (String::new(), "yue".into(), false)
        ]
    );
}

/// 两个不连续段组：每组的字幕按自己的 X-TIMESTAMP-MAP 对齐到这一组的画面，第二组的 cue 落在第二组的起点之后。第一组里结束
/// 晚于画面的 cue 不截短；延续到第二组的那条挡住了第二组的 cue：Matroska 里第二组的推后到它的起点之后（可以重叠），MP4
/// 里推到它结束之后、没了长度的丢掉，计入字幕流的丢弃数，另存的 cue 不受影响。时间行写坏的块在两种容器里都计数。
#[test]
fn subtitles_follow_each_discontinuity_group() {
    let dir = work_dir("sub_groups");
    let vtt = |name: &str, body: &str| {
        let path = dir.join(name);
        let header = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{TS_A_START},LOCAL:00:00:00.000\n\n");
        std::fs::write(&path, format!("{header}{body}")).unwrap();
        TrackSegments {
            init: None,
            segments: vec![Segment {
                path,
                duration_us: 1_000_000,
            }],
            gaps: Vec::new(),
        }
    };
    let video = track("ts_a");
    let first = vtt(
        "g0.vtt",
        "00:00.500 --> 00:00.900\n一\n\n00:01.900 --> 00:09.000\n比画面长\n\n00:01.000 --> 写坏了\n坏\n",
    );
    let second = vtt("g1.vtt", "00:00.500 --> 00:00.900\n二\n");
    let groups = vec![group([video.clone(), first]), group([video, second])];
    let merge = |container: Container, name: &str| {
        hs_m3u8_remux::remux(
            &tracks(),
            &groups,
            &dir.join(name),
            container,
            SubtitleMode::Embed,
            &Control::default(),
        )
        .unwrap()
    };

    let mkv = merge(Container::Matroska, "groups.mkv");
    let subtitles = &mkv.subtitles[0];
    let times: Vec<(i64, i64, &str)> = subtitles
        .cues
        .iter()
        .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.as_str()))
        .collect();
    assert_eq!(times[0], (500, 900, "一"));
    assert_eq!(times[1], (1900, 9000, "比画面长"));
    assert_eq!(times[2].2, "二");
    // 第二组从第一组的画面结尾开始（组间首尾相接），字幕与它一起平移
    let second_start = times[2].0 - 500;
    assert!((2000..2100).contains(&second_start), "{times:?}");
    assert_eq!(times.len(), 3);
    assert_eq!(subtitles.discarded_cues, 1);
    assert_eq!(
        (
            mkv.report.streams[2].packets,
            mkv.report.streams[2].discarded_cues
        ),
        (3, 1)
    );

    let mp4 = merge(Container::Mp4, "groups.mp4");
    assert_eq!(mp4.subtitles[0].cues.len(), 3);
    assert_eq!(mp4.subtitles[0].discarded_cues, 1);
    assert_eq!(
        (
            mp4.report.streams[2].packets,
            mp4.report.streams[2].discarded_cues
        ),
        (2, 2)
    );
}

/// 第一组里起点晚于这一组画面结尾的 cue 与第二组开头的 cue：另存用的 cue 按起点排列，不按组的先后。
#[test]
fn cues_for_files_are_ordered_across_groups() {
    let dir = work_dir("sub_order");
    let vtt = |name: &str, body: &str| {
        let path = dir.join(name);
        let header = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{TS_A_START},LOCAL:00:00:00.000\n\n");
        std::fs::write(&path, format!("{header}{body}")).unwrap();
        TrackSegments {
            init: None,
            segments: vec![Segment {
                path,
                duration_us: 1_000_000,
            }],
            gaps: Vec::new(),
        }
    };
    let video = track("ts_a");
    let first = vtt("g0.vtt", "00:05.000 --> 00:05.500\n晚\n");
    let second = vtt("g1.vtt", "00:00.500 --> 00:00.900\n二\n");
    let merged = hs_m3u8_remux::remux(
        &tracks(),
        &[group([video.clone(), first]), group([video, second])],
        &dir.join("order.mkv"),
        Container::Matroska,
        SubtitleMode::CuesOnly,
        &Control::default(),
    )
    .unwrap();
    let texts: Vec<&str> = merged.subtitles[0]
        .cues
        .iter()
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(texts, ["二", "晚"]);
    let starts: Vec<i64> = merged.subtitles[0]
        .cues
        .iter()
        .map(|c| c.start_us)
        .collect();
    assert!(starts.is_sorted(), "{starts:?}");
}

/// MP4 里几条音频各成一路：语言写 ISO 639-2 的术语代码；Matroska 的字幕写强制标志。
#[test]
fn labels_in_mp4_and_forced_subtitles_in_matroska() {
    let dir = work_dir("labels_mp4");
    let mp4 = dir.join("labels.mp4");
    let audio = |language: &str| Track {
        streams: Streams::Audio,
        label: Label {
            language: Some(language.into()),
            ..Label::default()
        },
    };
    let tracks = [
        Track {
            streams: Streams::Video,
            label: Label::default(),
        },
        audio("de"),
        audio("zh-Hant"),
    ];
    let groups = vec![group([track("ts_a"), track("ts_a"), track("ts_a")])];
    hs_m3u8_remux::remux(
        &tracks,
        &groups,
        &mp4,
        Container::Mp4,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    let languages: Vec<String> = MediaFile::open(&mp4)
        .unwrap()
        .streams()
        .into_iter()
        .filter(|s| s.kind == Some(StreamKind::Audio))
        .map(|s| s.language)
        .collect();
    assert_eq!(languages, ["deu", "zho"]);

    let mkv = dir.join("forced.mkv");
    let mut tracks = self::tracks();
    tracks[1].label.forced = true;
    let groups = vec![group([track("ts_a"), vtt_track(&dir)])];
    hs_m3u8_remux::remux(
        &tracks,
        &groups,
        &mkv,
        Container::Matroska,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    let file = MediaFile::open(&mkv).unwrap();
    assert!(file.first(StreamKind::Subtitle).unwrap().forced);
}

/// 只要的一段里没有台词，或连字幕分片也没有：照常合并，字幕轨是空的。
#[test]
fn clips_without_cues_are_merged() {
    let control = Control {
        clip: Some(Clip {
            start: Duration::ZERO,
            end: Some(Duration::from_millis(400)),
        }),
        ..Control::default()
    };
    for (container, name) in [
        (Container::Mp4, "clip_no_cues.mp4"),
        (Container::Matroska, "clip_no_cues.mkv"),
    ] {
        let dir = work_dir(name);
        let silent = vtt_track(&dir);
        let missing = TrackSegments {
            segments: Vec::new(),
            ..silent.clone()
        };
        for subtitles in [silent, missing] {
            let merged = hs_m3u8_remux::remux(
                &tracks(),
                &[group([track("ts_a"), subtitles])],
                &dir.join(name),
                container,
                SubtitleMode::Embed,
                &control,
            )
            .unwrap();
            assert!(merged.subtitles[0].cues.is_empty(), "{name}");
            assert!(merged.report.streams[0].packets > 0, "{name}");
        }
    }
}

/// 同组内个别分片丢失 X-TIMESTAMP-MAP 时沿用前一片的映射基准，不跳变回 0。
#[test]
fn subtitles_carry_timestamp_map_across_segments_when_dropped() {
    let dir = work_dir("sub_drop_map");
    let seg0 = dir.join("s0.vtt");
    let seg1 = dir.join("s1.vtt");
    std::fs::write(
        &seg0,
        format!(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{TS_A_START},LOCAL:00:00:00.000\n\n\
             00:00.200 --> 00:00.800\n第一片\n"
        ),
    )
    .unwrap();
    // 第二片丢失 X-TIMESTAMP-MAP，但本地时间仍延续同一条时间线
    std::fs::write(&seg1, "WEBVTT\n\n00:01.200 --> 00:01.700\n第二片\n").unwrap();
    let sub = TrackSegments {
        init: None,
        segments: vec![
            Segment {
                path: seg0,
                duration_us: 1_000_000,
            },
            Segment {
                path: seg1,
                duration_us: 1_000_000,
            },
        ],
        gaps: Vec::new(),
    };
    let output = dir.join("carry.mkv");
    let merged = hs_m3u8_remux::remux(
        &tracks(),
        &[group([track("ts_a"), sub])],
        &output,
        Container::Matroska,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    let times: Vec<(i64, i64, &str)> = merged.subtitles[0]
        .cues
        .iter()
        .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.as_str()))
        .collect();
    assert_eq!(times, [(200, 800, "第一片"), (1200, 1700, "第二片")]);
}

/// 同组内无 X-TIMESTAMP-MAP 且各分片各自从 0 重新计时：按分片时长累加偏移，不堆叠在第 0 秒。
#[test]
fn subtitles_resetting_to_zero_per_segment_accumulate_duration() {
    let dir = work_dir("sub_reset_zero");
    let seg0 = dir.join("s0.vtt");
    let seg1 = dir.join("s1.vtt");
    std::fs::write(&seg0, "WEBVTT\n\n00:00.200 --> 00:00.800\n片零\n").unwrap();
    std::fs::write(&seg1, "WEBVTT\n\n00:00.100 --> 00:00.600\n片一\n").unwrap();
    let sub = TrackSegments {
        init: None,
        segments: vec![
            Segment {
                path: seg0,
                duration_us: 1_000_000,
            },
            Segment {
                path: seg1,
                duration_us: 1_000_000,
            },
        ],
        gaps: Vec::new(),
    };
    let output = dir.join("reset.mkv");
    let merged = hs_m3u8_remux::remux(
        &tracks(),
        &[group([track("ts_a"), sub])],
        &output,
        Container::Matroska,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    let times: Vec<(i64, i64, &str)> = merged.subtitles[0]
        .cues
        .iter()
        .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.as_str()))
        .collect();
    assert_eq!(times, [(200, 800, "片零"), (1100, 1600, "片一")]);
}

/// 纯字幕对齐（align_subtitles）：支持多组与 clip 精确裁切并平移至 0 起算。
#[test]
fn align_subtitles_handles_full_and_clipped_ranges() {
    let dir = work_dir("sub_align_only");
    let s0 = dir.join("g0.vtt");
    let s1 = dir.join("g1.vtt");
    std::fs::write(
        &s0,
        "WEBVTT\n\n00:00.500 --> 00:01.500\n早\n\n00:01.800 --> 00:02.400\n跨界\n",
    )
    .unwrap();
    std::fs::write(&s1, "WEBVTT\n\n00:00.500 --> 00:01.500\n后组\n").unwrap();
    let groups = vec![
        vec![TrackSegments {
            init: None,
            segments: vec![Segment {
                path: s0,
                duration_us: 2_000_000,
            }],
            gaps: Vec::new(),
        }],
        vec![TrackSegments {
            init: None,
            segments: vec![Segment {
                path: s1,
                duration_us: 2_000_000,
            }],
            gaps: Vec::new(),
        }],
    ];

    let full = align_subtitles(&groups, None).unwrap();
    let full_times: Vec<(i64, i64, &str)> = full[0]
        .cues
        .iter()
        .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.as_str()))
        .collect();
    assert_eq!(
        full_times,
        [
            (500, 1500, "早"),
            (1800, 2400, "跨界"),
            (2500, 3500, "后组")
        ]
    );

    let clipped = align_subtitles(
        &groups,
        Some(Clip {
            start: Duration::from_secs(2),
            end: Some(Duration::from_secs(3)),
        }),
    )
    .unwrap();
    let clipped_times: Vec<(i64, i64, &str)> = clipped[0]
        .cues
        .iter()
        .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.as_str()))
        .collect();
    assert_eq!(clipped_times, [(0, 400, "跨界"), (500, 1000, "后组")]);
}

/// remux_with_external：导入本地外部音轨与 SRT / TTML 字幕，并随 clip 同步裁切（MP4 与 MKV）。
#[test]
fn remux_with_external_imports_audio_and_text_subtitles_with_clip() {
    let dir = work_dir("sub_external_hls");
    let srt_path = dir.join("zh.srt");
    std::fs::write(
        &srt_path,
        "1\n00:00:00,400 --> 00:00:01,200\n早段\n\n2\n00:00:01,300 --> 00:00:02,800\n目标句\n",
    )
    .unwrap();
    let ttml_path = dir.join("en.ttml");
    std::fs::write(
        &ttml_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
  <p begin="00:00:01.000" end="00:00:02.000">Signs</p>
</div></body></tt>"#,
    )
    .unwrap();
    let ext_audio = [ExternalAudio {
        path: fixtures().join("files/audio_aac.m4a"),
        streams: Streams::Audio,
        label: Label {
            language: Some("fr".into()),
            name: Some("French".into()),
            default: false,
            forced: false,
        },
    }];
    let ext_subs = [
        ExternalSubtitle {
            path: srt_path,
            label: Label {
                language: Some("zh-Hans".into()),
                name: Some("简体".into()),
                default: true,
                forced: false,
            },
            offset_us: 100_000,
        },
        ExternalSubtitle {
            path: ttml_path,
            label: Label {
                language: Some("en".into()),
                name: Some("Forced".into()),
                default: false,
                forced: true,
            },
            offset_us: 0,
        },
    ];
    let external = ExternalInputs {
        audio: &ext_audio,
        subtitles: &ext_subs,
        ..ExternalInputs::default()
    };
    let hls_tracks = [Track {
        streams: Streams::All,
        label: Label::default(),
    }];
    let groups = [group([track("ts_long")])];
    let clip_ctrl = Control {
        clip: Some(Clip {
            start: Duration::from_millis(1200),
            end: Some(Duration::from_millis(2600)),
        }),
        ..Control::default()
    };

    for (container, name) in [
        (Container::Matroska, "ext.mkv"),
        (Container::Mp4, "ext.mp4"),
    ] {
        let output = dir.join(name);
        let merged = remux_with_external(
            &hls_tracks,
            &groups,
            external,
            &output,
            container,
            SubtitleMode::Embed,
            &clip_ctrl,
        )
        .unwrap();
        let kinds: Vec<StreamKind> = merged
            .report
            .streams
            .iter()
            .map(|s| s.shape.kind())
            .collect();
        assert_eq!(
            kinds,
            [
                StreamKind::Video,
                StreamKind::Audio,
                StreamKind::Audio,
                StreamKind::Subtitle,
                StreamKind::Subtitle
            ],
            "{name}"
        );
        // 关键帧裁切起点约 1.0s：zh.srt 第二条 (1300+100=1400ms..2900ms) 平移后应落在约 400ms..1600ms
        assert_eq!(merged.subtitles.len(), 2, "{name}");
        assert!(
            merged.subtitles[0]
                .cues
                .iter()
                .any(|c| c.text == "目标句" && (300_000..=500_000).contains(&c.start_us)),
            "{name}: {:?}",
            merged.subtitles[0].cues
        );
        assert!(
            merged.subtitles[1].cues.iter().any(|c| c.text == "Signs"),
            "{name}: {:?}",
            merged.subtitles[1].cues
        );
        let file = MediaFile::open(&output).unwrap();
        let subs: Vec<_> = file
            .streams()
            .into_iter()
            .filter(|s| s.kind == Some(StreamKind::Subtitle))
            .collect();
        assert_eq!(subs.len(), 2, "{name}");
        if container == Container::Matroska {
            assert!(subs[1].forced, "{name}");
        }
    }
}

/// 经 `remux_with_external` 完整路径验证：跳片裁切恰好落在分片边界（`clip.start = 0, end = None` 且
/// `timeline_offset_us = 10s`，视频首片 PTS >= 10s）时：
/// 1. 仅含前置已裁字幕时不得因高 PTS 回退将其复活（开放终点下若复活必留存在 `cues` 中）；
/// 2. 同时含前置已裁字幕与区间内有效字幕时，保留区间内字幕且前置已裁字幕不计入 `discarded_cues`。
#[test]
fn clipped_vod_with_timeline_offset_does_not_revive_cues_or_count_discarded() {
    let dir = work_dir("sub_clip_timeline_offset");
    let seg5 = fixtures().join("benchmark/seg5.ts");
    let video = || TrackSegments {
        init: None,
        segments: vec![Segment {
            path: seg5.clone(),
            duration_us: 2_000_000,
        }],
        gaps: Vec::new(),
    };
    let external = ExternalInputs {
        timeline_offset_us: 10_000_000,
        ..ExternalInputs::default()
    };
    let control = Control {
        clip: Some(Clip {
            start: Duration::ZERO,
            end: None,
        }),
        ..Control::default()
    };

    // 场景 1：仅含前置台词 + 开放终点，独立守住 1A（不误触发高 PTS 回退复活台词）
    let pre_only = dir.join("pre_only.vtt");
    std::fs::write(&pre_only, "WEBVTT\n\n00:08.000 --> 00:09.500\n已裁掉\n").unwrap();
    let merged_empty = remux_with_external(
        &tracks(),
        &[group([
            video(),
            TrackSegments {
                init: None,
                segments: vec![Segment {
                    path: pre_only,
                    duration_us: 2_000_000,
                }],
                gaps: Vec::new(),
            },
        ])],
        external,
        &dir.join("out_empty.mkv"),
        Container::Matroska,
        SubtitleMode::Embed,
        &control,
    )
    .unwrap();
    assert_eq!(merged_empty.subtitles.len(), 1);
    assert!(
        merged_empty.subtitles[0].cues.is_empty(),
        "跳片裁切不得复活前置字幕：{:?}",
        merged_empty.subtitles[0].cues
    );
    assert_eq!(merged_empty.subtitles[0].discarded_cues, 0);

    // 场景 2：前置台词 + 区间内台词（第一遍 align 非空、不进高 PTS 回退），独立守住 1B（分片边界不计入 discarded_cues）
    let mixed = dir.join("mixed.vtt");
    std::fs::write(
        &mixed,
        "WEBVTT\n\n00:08.000 --> 00:09.500\n已裁掉\n\n00:11.600 --> 00:12.500\n区间内\n",
    )
    .unwrap();
    let merged_mixed = remux_with_external(
        &tracks(),
        &[group([
            video(),
            TrackSegments {
                init: None,
                segments: vec![Segment {
                    path: mixed,
                    duration_us: 2_000_000,
                }],
                gaps: Vec::new(),
            },
        ])],
        external,
        &dir.join("out_mixed.mkv"),
        Container::Matroska,
        SubtitleMode::Embed,
        &control,
    )
    .unwrap();
    assert_eq!(merged_mixed.subtitles.len(), 1);
    let texts: Vec<&str> = merged_mixed.subtitles[0]
        .cues
        .iter()
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(texts, ["区间内"]);
    assert_eq!(
        merged_mixed.subtitles[0].discarded_cues, 0,
        "分片边界裁切被裁掉的前置字幕不得计入 discarded_cues"
    );
}
