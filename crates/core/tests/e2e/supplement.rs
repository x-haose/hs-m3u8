//! 仅下字幕、外部音轨/字幕导入、已有成品零视频流量补轨、以及任务目录增量补轨端到端测试。

use std::time::Duration;

use axum::http::StatusCode;
use hs_m3u8_core::hls::{RenditionChoice, Renditions};
use hs_m3u8_core::remux::{Container, ExternalAudio, ExternalSubtitle, Label, StreamKind, Streams};
use hs_m3u8_core::{
    Clip, Error, ExistingFile, MergedFile, OutputOptions, Source, SubtitleFileFormat,
    SubtitleFiles, SupplementRequest, Target, WorkDirProblem, file_sha256,
};

use crate::server::Server;
use crate::{engine, fixture, fixtures, request, run, test_dir};

/// fmp4_a 视频 + 两路独立音频（en/de）+ 两路 WebVTT 字幕（zh-Hans/en）。
fn put_multi_track_hls(server: &Server) {
    for (kind, dir, count) in [("video", "v", 2), ("audio", "a1", 3), ("audio", "a2", 3)] {
        server.put(
            &format!("{dir}/init.mp4"),
            fixture(&format!("fmp4_a/{kind}/init.mp4")),
        );
        let mut playlist =
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"{dir}/init.mp4\"\n");
        for i in 0..count {
            server.put(
                &format!("{dir}/seg{i}.m4s"),
                fixture(&format!("fmp4_a/{kind}/seg{i}.m4s")),
            );
            playlist += &format!("#EXTINF:1,\n{dir}/seg{i}.m4s\n");
        }
        server.put(&format!("{dir}.m3u8"), playlist + "#EXT-X-ENDLIST\n");
    }
    let header = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n";
    server.put(
        "zh/0.vtt",
        format!("{header}00:00.200 --> 00:01.300\n第一句中文\n"),
    );
    server.put(
        "zh/1.vtt",
        format!("{header}00:01.400 --> 00:01.900\n第二句中文\n"),
    );
    server.put(
        "zh.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nzh/0.vtt\n#EXTINF:1,\nzh/1.vtt\n#EXT-X-ENDLIST\n",
    );
    server.put(
        "en/0.vtt",
        format!("{header}00:00.300 --> 00:01.200\nFirst line\n"),
    );
    server.put(
        "en/1.vtt",
        format!("{header}00:01.500 --> 00:01.950\nSecond line\n"),
    );
    server.put(
        "en.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nen/0.vtt\n#EXTINF:1,\nen/1.vtt\n#EXT-X-ENDLIST\n",
    );
    server.put(
        "master.m3u8",
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"a1.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Deutsch\",LANGUAGE=\"de\",URI=\"a2.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"简体\",LANGUAGE=\"zh-Hans\",DEFAULT=YES,URI=\"zh.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",URI=\"en.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=320x180,AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
         v.m3u8\n",
    );
}

/// 12 秒 25fps 基准视频（6 片各 2 秒）+ 独立音频 + 双语跨界 WebVTT 字幕（覆盖 3s–7s 裁切区间）。
fn put_benchmark_with_subtitles(server: &Server) {
    let mut video = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    for i in 0..6 {
        let name = format!("v/seg{i}.ts");
        server.put(&name, fixture(&format!("benchmark/seg{i}.ts")));
        video += &format!("#EXTINF:2,\n{name}\n");
    }
    server.put("v.m3u8", video + "#EXT-X-ENDLIST\n");

    let mut audio =
        String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"a/init.mp4\"\n");
    server.put("a/init.mp4", fixture("benchmark/dash/init-stream2.m4s"));
    for i in 1..=6 {
        let name = format!("a/chunk{i}.m4s");
        server.put(
            &name,
            fixture(&format!("benchmark/dash/chunk-stream2-{i:05}.m4s")),
        );
        audio += &format!("#EXTINF:2,\n{name}\n");
    }
    server.put("a.m3u8", audio + "#EXT-X-ENDLIST\n");

    // 跨界字幕：0.5..2.0（区间外）、1.5..4.5（跨起点）、4.6..6.2（区间内）、6.5..8.5（跨终点）、9.0..10.5（区间外）
    let mut zh_list = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    let mut en_list = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
    let zh_cues = [
        "00:00.500 --> 00:02.000\n区间前\n",
        "00:01.500 --> 00:04.500\n跨起点\n",
        "00:04.600 --> 00:06.200\n区间内\n",
        "00:06.500 --> 00:08.500\n跨终点\n",
        "00:09.000 --> 00:10.500\n区间后\n",
        "",
    ];
    let en_cues = [
        "00:00.600 --> 00:01.800\nBefore\n",
        "00:02.500 --> 00:04.200\nAcrossStart\n",
        "00:04.800 --> 00:06.000\nInside\n",
        "00:06.600 --> 00:08.000\nAcrossEnd\n",
        "00:09.200 --> 00:10.000\nAfter\n",
        "",
    ];
    for i in 0..6 {
        server.put(&format!("zh/{i}.vtt"), format!("WEBVTT\n\n{}", zh_cues[i]));
        server.put(&format!("en/{i}.vtt"), format!("WEBVTT\n\n{}", en_cues[i]));
        zh_list += &format!("#EXTINF:2,\nzh/{i}.vtt\n");
        en_list += &format!("#EXTINF:2,\nen/{i}.vtt\n");
    }
    server.put("zh.m3u8", zh_list + "#EXT-X-ENDLIST\n");
    server.put("en.m3u8", en_list + "#EXT-X-ENDLIST\n");

    server.put(
        "master.m3u8",
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Chinese\",LANGUAGE=\"zh\",URI=\"a.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"简体\",LANGUAGE=\"zh-Hans\",DEFAULT=YES,URI=\"zh.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",URI=\"en.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=320x180,AUDIO=\"aud\",SUBTITLES=\"subs\"\n\
         v.m3u8\n",
    );
}

/// 仅下字幕（Target::Subtitles）：音视频播放列表与分片请求严格为 0，支持单/多轨、整片与 clip 裁切、SRT/VTT，并拦截非法组合。
#[tokio::test(flavor = "multi_thread")]
async fn subtitles_only_downloads_zero_media_bytes_full_and_clipped() {
    let dir = test_dir("subtitles_only");
    let server = Server::start().await;
    put_multi_track_hls(&server);

    // 1. 多轨整片导出 SRT
    let mut req = request(server.url("master.m3u8"), &dir.join("all_srt"));
    req.source.preference.subtitles = Renditions::All;
    req.output.target = Target::Subtitles(SubtitleFiles {
        path: dir.join("subs.srt"),
        format: SubtitleFileFormat::Srt,
    });
    let output = run(req).await.unwrap();
    assert!(output.merged.is_none());
    assert!(output.hls.is_none());
    assert_eq!(output.subtitle_files.len(), 2);
    assert_eq!(output.subtitle_files[0].path, dir.join("subs.zh-Hans.srt"));
    assert_eq!(output.subtitle_files[1].path, dir.join("subs.en.srt"));
    let zh_text = std::fs::read_to_string(&output.subtitle_files[0].path).unwrap();
    assert!(
        zh_text.contains("第一句中文") && zh_text.contains("第二句中文"),
        "{zh_text}"
    );

    // 2. 单轨 + clip 裁切导出 WebVTT（单轨直接写到指定路径）
    let single_path = dir.join("single.vtt");
    let mut single = request(server.url("master.m3u8"), &dir.join("clip_vtt"));
    single.source.preference.subtitles =
        Renditions::These(vec![RenditionChoice::Language("zh-Hans".into())]);
    single.output.target = Target::Subtitles(SubtitleFiles {
        path: single_path.clone(),
        format: SubtitleFileFormat::WebVtt,
    });
    single.clip = Some(Clip {
        start: Duration::from_secs(1),
        end: Some(Duration::from_millis(1600)),
    });
    let clipped = run(single).await.unwrap();
    assert_eq!(clipped.subtitle_files.len(), 1);
    assert_eq!(clipped.subtitle_files[0].path, single_path);
    let vtt = std::fs::read_to_string(&single_path).unwrap();
    assert!(vtt.starts_with("WEBVTT\n\n"), "{vtt}");
    assert!(vtt.contains("00:00:00.000 --> 00:00:00.300"), "{vtt}");
    assert!(vtt.contains("00:00:00.400 --> 00:00:00.600"), "{vtt}");

    // 断言视频和音频的播放列表、init 段与分片均严格 0 次请求
    for path in [
        "v.m3u8",
        "v/init.mp4",
        "v/seg0.m4s",
        "v/seg1.m4s",
        "a1.m3u8",
        "a1/init.mp4",
        "a1/seg0.m4s",
        "a2.m3u8",
        "a2/init.mp4",
        "a2/seg0.m4s",
    ] {
        assert_eq!(server.hits(path), 0, "仅下字幕不得请求媒体路径 {path}");
    }

    // 3. 非法组合应立即报 InvalidInput
    let mut bad_audio = request(server.url("master.m3u8"), &dir.join("bad1"));
    bad_audio.source.preference.subtitles = Renditions::All;
    bad_audio.audio_only = true;
    bad_audio.output.target = Target::Subtitles(SubtitleFiles {
        path: dir.join("bad1.srt"),
        format: SubtitleFileFormat::Srt,
    });
    assert!(matches!(run(bad_audio).await, Err(Error::InvalidInput(_))));

    let mut bad_off = request(server.url("master.m3u8"), &dir.join("bad2"));
    bad_off.source.preference.subtitles = Renditions::None;
    bad_off.output.target = Target::Subtitles(SubtitleFiles {
        path: dir.join("bad2.srt"),
        format: SubtitleFileFormat::Srt,
    });
    assert!(matches!(run(bad_off).await, Err(Error::InvalidInput(_))));
}

/// 正常下载任务导入本地外部音轨与外部 SRT 字幕（含偏移与 clip 同步裁切）。
#[tokio::test(flavor = "multi_thread")]
async fn download_with_external_audio_and_subtitles_full_and_clipped() {
    let dir = test_dir("download_external_tracks");
    let server = Server::start().await;
    put_multi_track_hls(&server);

    let ext_srt = dir.join("ext.srt");
    std::fs::write(
        &ext_srt,
        "1\n00:00:00,200 --> 00:00:00,800\n开场\n\n2\n00:00:01,100 --> 00:00:01,800\n中段\n",
    )
    .unwrap();
    let ext_audio = ExternalAudio {
        path: fixtures().join("files/audio_aac.m4a"),
        streams: Streams::Audio,
        label: Label {
            language: Some("fr".into()),
            name: Some("French".into()),
            default: false,
            forced: false,
        },
    };
    let ext_sub = ExternalSubtitle {
        path: ext_srt,
        label: Label {
            language: Some("ja".into()),
            name: Some("日本語".into()),
            default: false,
            forced: true,
        },
        offset_us: 100_000,
    };

    let mut req = request(server.url("master.m3u8"), &dir.join("clipped"));
    req.output.target = Target::File(MergedFile {
        path: dir.join("with_ext.mkv"),
        container: Container::Matroska,
    });
    req.output.subtitles.files = Some(SubtitleFileFormat::Srt);
    req.clip = Some(Clip {
        start: Duration::from_secs(1),
        end: Some(Duration::from_millis(1900)),
    });
    req.external_audio = vec![ext_audio];
    req.external_subtitles = vec![ext_sub];

    let output = run(req).await.unwrap();
    let merged = output.merged.unwrap();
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
            StreamKind::Subtitle
        ]
    );
    assert_eq!(output.subtitle_files.len(), 1);
    let srt = std::fs::read_to_string(&output.subtitle_files[0].path).unwrap();
    assert!(!srt.contains("开场") && srt.contains("中段"), "{srt}");
}

/// 已有成品零视频流量补轨（整片 + 非关键帧 clip 3.5s..7.0s 裁切对齐，原路径安全替换）。
#[tokio::test(flavor = "multi_thread")]
async fn supplement_existing_file_zero_video_bytes_full_and_clipped() {
    let dir = test_dir("supplement_existing");
    let server = Server::start().await;
    put_benchmark_with_subtitles(&server);

    // 1. 先产出整片视频成品（不含字幕，不选独立音频，只下视频）
    let full_path = dir.join("full.mkv");
    let mut full_req = request(server.url("master.m3u8"), &dir.join("base_full"));
    full_req.source.preference.audio = Renditions::None;
    full_req.source.preference.subtitles = Renditions::None;
    full_req.output.target = Target::File(MergedFile {
        path: full_path.clone(),
        container: Container::Matroska,
    });
    let full_out = run(full_req).await.unwrap();
    assert_eq!(full_out.merged.unwrap().report.streams.len(), 1);
    let full_sha = file_sha256(&full_path).unwrap();

    // 2. 再产出非关键帧起点的裁切成品（3.5s..7.0s，实际关键帧退到 ~2s）
    let clipped_path = dir.join("clipped.mkv");
    let mut clip_req = request(server.url("master.m3u8"), &dir.join("base_clip"));
    clip_req.source.preference.audio = Renditions::None;
    clip_req.source.preference.subtitles = Renditions::None;
    clip_req.clip = Some(Clip {
        start: Duration::from_millis(3500),
        end: Some(Duration::from_secs(7)),
    });
    clip_req.output.target = Target::File(MergedFile {
        path: clipped_path.clone(),
        container: Container::Matroska,
    });
    let clip_out = run(clip_req).await.unwrap();
    let actual_clip = clip_out.merged.unwrap().report.clip.unwrap();
    let clip_sha = file_sha256(&clipped_path).unwrap();

    // 记录视频路径的请求次数快照：此后两次 supplement_file 都必须严格为 0 增量
    let video_paths = [
        "v.m3u8",
        "v/seg0.ts",
        "v/seg1.ts",
        "v/seg2.ts",
        "v/seg3.ts",
        "v/seg4.ts",
        "v/seg5.ts",
    ];
    let before_hits: Vec<usize> = video_paths.iter().map(|p| server.hits(p)).collect();

    // 3. 整片原地补下双语字幕 + 独立音轨（原地 overwrite: true）
    let mut full_source = Source::new(server.url("master.m3u8"));
    full_source.preference.audio = Renditions::All;
    full_source.preference.subtitles = Renditions::All;
    let mut full_output = OutputOptions::new(Target::File(MergedFile {
        path: full_path.clone(),
        container: Container::Matroska,
    }));
    full_output.overwrite = true;
    full_output.subtitles.files = Some(SubtitleFileFormat::Srt);
    let full_sup = SupplementRequest::new(
        ExistingFile {
            path: full_path.clone(),
            expected_sha256: Some(full_sha),
            clip: None,
            keep_subtitles: true,
        },
        Some(full_source),
        full_output,
    );
    let sup_out = engine()
        .supplement_file(full_sup)
        .unwrap()
        .wait()
        .await
        .unwrap();
    let kinds: Vec<StreamKind> = sup_out
        .merged
        .unwrap()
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
            StreamKind::Subtitle,
            StreamKind::Subtitle
        ]
    );
    assert_eq!(sup_out.subtitle_files.len(), 2);

    // 4. 裁切成品按实际关键帧起点补双语字幕（跨界截断 + 区间外丢弃）
    let mut clip_source = Source::new(server.url("master.m3u8"));
    clip_source.preference.audio = Renditions::None;
    clip_source.preference.subtitles = Renditions::All;
    let mut clip_output = OutputOptions::new(Target::File(MergedFile {
        path: clipped_path.clone(),
        container: Container::Matroska,
    }));
    clip_output.overwrite = true;
    clip_output.subtitles.files = Some(SubtitleFileFormat::Srt);
    let clip_sup = SupplementRequest::new(
        ExistingFile {
            path: clipped_path.clone(),
            expected_sha256: Some(clip_sha),
            clip: Some(actual_clip),
            keep_subtitles: true,
        },
        Some(clip_source),
        clip_output,
    );
    let clipped_sup_out = engine()
        .supplement_file(clip_sup)
        .unwrap()
        .wait()
        .await
        .unwrap();
    let zh_srt = std::fs::read_to_string(&clipped_sup_out.subtitle_files[0].path).unwrap();
    assert!(!zh_srt.contains("区间前"), "{zh_srt}");
    assert!(!zh_srt.contains("区间后"), "{zh_srt}");
    assert!(
        zh_srt.contains("跨起点") && zh_srt.contains("区间内") && zh_srt.contains("跨终点"),
        "{zh_srt}"
    );

    // 关键硬性验收：两次补轨全程视频播放列表与视频分片增量请求严格为 0
    let after_hits: Vec<usize> = video_paths.iter().map(|p| server.hits(p)).collect();
    assert_eq!(
        before_hits, after_hits,
        "supplement_file 不得请求任何视频播放列表或分片"
    );
}

/// 已有成品 SHA-256 篡改拒绝（零网络请求）、远端失败不破坏原成品、以及纯本地补轨。
#[tokio::test(flavor = "multi_thread")]
async fn supplement_rejects_modified_base_and_preserves_original_on_failure() {
    let dir = test_dir("supplement_safety");
    let server = Server::start().await;
    put_multi_track_hls(&server);

    let base_path = dir.join("base.mp4");
    std::fs::copy(fixtures().join("benchmark/base.mp4"), &base_path).unwrap();
    let expected_sha = file_sha256(&base_path).unwrap();

    // 1. 篡改 1 字节，预期 BaseFileMismatch 且 0 网络请求
    let tampered = dir.join("tampered.mp4");
    let mut bytes = std::fs::read(&base_path).unwrap();
    bytes.push(0xFF);
    std::fs::write(&tampered, &bytes).unwrap();
    let tampered_before = file_sha256(&tampered).unwrap();

    let mut source = Source::new(server.url("master.m3u8"));
    source.preference.audio = Renditions::None;
    source.preference.subtitles = Renditions::All;
    let mut out_opts = OutputOptions::new(Target::File(MergedFile {
        path: tampered.clone(),
        container: Container::Mp4,
    }));
    out_opts.overwrite = true;
    let mismatch_req = SupplementRequest::new(
        ExistingFile {
            path: tampered.clone(),
            expected_sha256: Some(expected_sha),
            clip: None,
            keep_subtitles: true,
        },
        Some(source.clone()),
        out_opts,
    );
    let err = engine()
        .supplement_file(mismatch_req)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::BaseFileMismatch { path } if path == &tampered),
        "{err:?}"
    );
    assert_eq!(
        server.hits("master.m3u8"),
        0,
        "校验失败前不应发起任何网络请求"
    );
    assert_eq!(file_sha256(&tampered).unwrap(), tampered_before);

    // 2. 远端字幕 404 时原地补轨失败，原 base.mp4 完好无损
    server.status("zh.m3u8", StatusCode::NOT_FOUND);
    let mut fail_opts = OutputOptions::new(Target::File(MergedFile {
        path: base_path.clone(),
        container: Container::Mp4,
    }));
    fail_opts.overwrite = true;
    let fail_req = SupplementRequest::new(
        ExistingFile {
            path: base_path.clone(),
            expected_sha256: Some(expected_sha),
            clip: None,
            keep_subtitles: true,
        },
        Some(source),
        fail_opts,
    );
    let fail_err = engine()
        .supplement_file(fail_req)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(fail_err, Error::Http { .. }), "{fail_err:?}");
    assert_eq!(
        file_sha256(&base_path).unwrap(),
        expected_sha,
        "失败时不得破坏原成品文件"
    );

    // 3. 纯本地补轨（source: None）：仅混入本地外部 SRT 字幕，零网络请求
    let local_srt = dir.join("local.srt");
    std::fs::write(&local_srt, "1\n00:00:00,500 --> 00:00:02,000\n本地字幕\n").unwrap();
    let local_out_path = dir.join("local_out.mkv");
    let mut local_req = SupplementRequest::new(
        ExistingFile {
            path: base_path,
            expected_sha256: Some(expected_sha),
            clip: None,
            keep_subtitles: true,
        },
        None,
        OutputOptions::new(Target::File(MergedFile {
            path: local_out_path.clone(),
            container: Container::Matroska,
        })),
    );
    local_req.external_subtitles = vec![ExternalSubtitle {
        path: local_srt,
        label: Label {
            language: Some("zh".into()),
            name: Some("本地".into()),
            default: true,
            forced: false,
        },
        offset_us: 0,
    }];
    let local_out = engine()
        .supplement_file(local_req)
        .unwrap()
        .wait()
        .await
        .unwrap();
    let kinds: Vec<StreamKind> = local_out
        .merged
        .unwrap()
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
            StreamKind::Subtitle
        ]
    );
}

/// 任务目录 `.hsdl` 增量补轨（JobRequest::append = true）：同源复用已有视频/音轨槽位（零视频请求），源变更时拒收。
#[tokio::test(flavor = "multi_thread")]
async fn append_workdir_reuses_video_track_with_zero_video_requests() {
    let dir = test_dir("append_workdir");
    let server = Server::start().await;
    put_multi_track_hls(&server);

    let work_dir = dir.join("shared.hsdl");
    // 第一步：下视频 + 默认英音轨，保留任务目录
    let mut first = request(server.url("master.m3u8"), &dir);
    first.source.preference.audio = Renditions::Default;
    first.source.preference.subtitles = Renditions::None;
    first.output.work_dir = Some(work_dir.clone());
    first.output.keep_work_dir = true;
    first.output.target = Target::File(MergedFile {
        path: dir.join("v1.mkv"),
        container: Container::Matroska,
    });
    let out1 = run(first).await.unwrap();
    assert_eq!(out1.merged.unwrap().report.streams.len(), 2);

    let v_init_hits = server.hits("v/init.mp4");
    let v_seg0_hits = server.hits("v/seg0.m4s");
    let v_seg1_hits = server.hits("v/seg1.m4s");
    let a1_seg0_hits = server.hits("a1/seg0.m4s");
    assert_eq!(server.hits("a2/seg0.m4s"), 0);
    assert_eq!(server.hits("zh/0.vtt"), 0);

    // 第二步：append = true 追加全部音轨 + 中文字幕，已有视频和英音轨请求增量严格为 0
    let mut second = request(server.url("master.m3u8"), &dir);
    second.source.preference.audio = Renditions::All;
    second.source.preference.subtitles = Renditions::Default;
    second.output.work_dir = Some(work_dir.clone());
    second.output.keep_work_dir = true;
    second.output.target = Target::File(MergedFile {
        path: dir.join("v2.mkv"),
        container: Container::Matroska,
    });
    second.append = true;
    let out2 = run(second).await.unwrap();
    let kinds: Vec<StreamKind> = out2
        .merged
        .unwrap()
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
            StreamKind::Subtitle
        ]
    );
    assert_eq!(server.hits("v/init.mp4"), v_init_hits, "视频 init 不得重下");
    assert_eq!(
        server.hits("v/seg0.m4s"),
        v_seg0_hits,
        "视频分片 0 不得重下"
    );
    assert_eq!(
        server.hits("v/seg1.m4s"),
        v_seg1_hits,
        "视频分片 1 不得重下"
    );
    assert_eq!(server.hits("a1/seg0.m4s"), a1_seg0_hits, "已有音轨不得重下");
    assert_eq!(server.hits("a2/seg0.m4s"), 1, "新增音轨应被下载");
    assert_eq!(server.hits("zh/0.vtt"), 1, "新增字幕应被下载");

    // 第三步：append 与 reselect 互斥
    let mut conflict = request(server.url("master.m3u8"), &dir);
    conflict.append = true;
    conflict.reselect = true;
    assert!(matches!(run(conflict).await, Err(Error::InvalidInput(_))));

    // 第四步：远端视频播放列表分片变化时，append 拒绝复用并报 PlanChanged
    server.put(
        "v.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"v/init.mp4\"\n\
         #EXTINF:1,\nv/seg0.m4s\n#EXT-X-ENDLIST\n",
    );
    let mut changed = request(server.url("master.m3u8"), &dir);
    changed.source.preference.audio = Renditions::All;
    changed.source.preference.subtitles = Renditions::All;
    changed.output.work_dir = Some(work_dir);
    changed.output.target = Target::File(MergedFile {
        path: dir.join("v3.mkv"),
        container: Container::Matroska,
    });
    changed.append = true;
    let err = run(changed).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::PlanChanged,
                ..
            }
        ),
        "{err:?}"
    );
}

/// 审查回归：纯本地补轨绝不误删非空/已有任务目录；换源 URL 追加字幕另存 SRT 不 panic；
/// 坏外部字幕归类为 Remux 而非 WorkDir::Corrupt；补轨拒绝 video_rule 与直播字幕。
#[tokio::test(flavor = "multi_thread")]
async fn supplement_and_append_edge_guards() {
    let dir = test_dir("supplement_guards");
    let server = Server::start().await;
    put_multi_track_hls(&server);

    // 1. 纯本地补轨遇到非空用户 work_dir 时拒绝触碰，用户文件 100% 完好
    let base_path = dir.join("base.mp4");
    std::fs::copy(fixtures().join("benchmark/base.mp4"), &base_path).unwrap();
    let user_dir = dir.join("user_work");
    std::fs::create_dir_all(&user_dir).unwrap();
    let user_file = user_dir.join("precious.txt");
    std::fs::write(&user_file, "do not delete").unwrap();
    let good_srt = dir.join("ok.srt");
    std::fs::write(
        &good_srt,
        "1\n00:00:00,200 --> 00:00:01,500\nPrice < $10 & <3\n",
    )
    .unwrap();
    let mut bad_dir_out = OutputOptions::new(Target::File(MergedFile {
        path: dir.join("guarded.mkv"),
        container: Container::Matroska,
    }));
    bad_dir_out.work_dir = Some(user_dir.clone());
    let mut guarded_req =
        SupplementRequest::new(ExistingFile::new(base_path.clone()), None, bad_dir_out);
    guarded_req.external_subtitles = vec![ExternalSubtitle {
        path: good_srt.clone(),
        label: Label::default(),
        offset_us: 0,
    }];
    let err = engine()
        .supplement_file(guarded_req)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::NotEmpty,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&user_file).unwrap(),
        "do not delete"
    );

    // 2. 损坏的外部字幕归类为 Error::Remux（而非 WorkDir::Corrupt）
    let broken_srt = dir.join("broken.srt");
    std::fs::write(&broken_srt, "not a subtitle file at all").unwrap();
    let mut broken_req = SupplementRequest::new(
        ExistingFile::new(base_path.clone()),
        None,
        OutputOptions::new(Target::File(MergedFile {
            path: dir.join("broken_out.mkv"),
            container: Container::Matroska,
        })),
    );
    broken_req.external_subtitles = vec![ExternalSubtitle {
        path: broken_srt,
        label: Label::default(),
        offset_us: 0,
    }];
    let err = engine()
        .supplement_file(broken_req)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Remux(_)), "{err:?}");

    // 3. 含 `<` / `&` 的 SRT 外部字幕经纯本地补轨写出另存后文本完整不截断
    let mut literal_out = OutputOptions::new(Target::File(MergedFile {
        path: dir.join("literal.mkv"),
        container: Container::Matroska,
    }));
    literal_out.subtitles.files = Some(SubtitleFileFormat::Srt);
    let mut literal_req =
        SupplementRequest::new(ExistingFile::new(base_path.clone()), None, literal_out);
    literal_req.external_subtitles = vec![ExternalSubtitle {
        path: good_srt,
        label: Label {
            language: Some("en".into()),
            ..Label::default()
        },
        offset_us: 0,
    }];
    let literal_res = engine()
        .supplement_file(literal_req)
        .unwrap()
        .wait()
        .await
        .unwrap();
    let written_srt = std::fs::read_to_string(&literal_res.subtitle_files[0].path).unwrap();
    assert!(written_srt.contains("Price < $10 & <3"), "{written_srt}");

    // 4. append 换源 URL 追加字幕并另存 SRT 不 panic 且正确产出字幕文件
    let work_dir = dir.join("url_append.hsdl");
    let mut first = request(server.url("master.m3u8?v=1"), &dir);
    first.source.preference.audio = Renditions::Default;
    first.source.preference.subtitles = Renditions::None;
    first.output.work_dir = Some(work_dir.clone());
    first.output.keep_work_dir = true;
    first.output.target = Target::File(MergedFile {
        path: dir.join("u1.mkv"),
        container: Container::Matroska,
    });
    run(first).await.unwrap();

    let mut second = request(server.url("master.m3u8?v=2"), &dir);
    second.source.preference.audio = Renditions::Default;
    second.source.preference.subtitles = Renditions::Default;
    second.output.work_dir = Some(work_dir);
    second.output.target = Target::File(MergedFile {
        path: dir.join("u2.mkv"),
        container: Container::Matroska,
    });
    second.output.subtitles.files = Some(SubtitleFileFormat::Srt);
    second.append = true;
    let out2 = run(second).await.unwrap();
    assert_eq!(out2.subtitle_files.len(), 1);
    assert!(
        std::fs::read_to_string(&out2.subtitle_files[0].path)
            .unwrap()
            .contains("第一句中文")
    );

    // 5. 补轨拒绝 video_rule（零网络请求）
    let mut bad_source = Source::new(server.url("master.m3u8"));
    bad_source.preference.subtitles = Renditions::All;
    bad_source.rules =
        hs_m3u8_core::TrackRules::parse(Some("duration>=1"), None, None, None).unwrap();
    let bad_rule_req = SupplementRequest::new(
        ExistingFile::new(base_path.clone()),
        Some(bad_source),
        OutputOptions::new(Target::File(MergedFile {
            path: dir.join("never.mkv"),
            container: Container::Matroska,
        })),
    );
    assert!(matches!(
        engine().supplement_file(bad_rule_req),
        Err(Error::InvalidInput(_))
    ));

    // 6. 纯本地补轨在保留或遗留白名单 supplement/ 临时文件后可正常重试与清理，
    //    但 supplement/ 内混入非白名单用户文件时必须报 NotEmpty 且保护该文件
    let retry_work = dir.join("local_retry.hsdl");
    let sup_dir = retry_work.join("supplement");
    std::fs::create_dir_all(&sup_dir).unwrap();
    std::fs::write(sup_dir.join("ext_sub_0.vtt"), "WEBVTT\n").unwrap();
    let retry_srt = dir.join("retry.srt");
    std::fs::write(&retry_srt, "1\n00:00:00,200 --> 00:00:01,500\n重试成功\n").unwrap();
    let mut retry_out = OutputOptions::new(Target::File(MergedFile {
        path: dir.join("retried.mkv"),
        container: Container::Matroska,
    }));
    retry_out.work_dir = Some(retry_work.clone());
    let mut retry_req =
        SupplementRequest::new(ExistingFile::new(base_path.clone()), None, retry_out);
    retry_req.external_subtitles = vec![ExternalSubtitle {
        path: retry_srt.clone(),
        label: Label::default(),
        offset_us: 0,
    }];
    let retried = engine()
        .supplement_file(retry_req)
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(retried.merged.is_some());
    assert!(!retry_work.exists(), "重试完成后临时工作目录应被自动清理");

    let dirty_work = dir.join("local_dirty.hsdl");
    let dirty_sup = dirty_work.join("supplement");
    std::fs::create_dir_all(&dirty_sup).unwrap();
    let keep_me = dirty_sup.join("user_notes.txt");
    std::fs::write(&keep_me, "keep me").unwrap();
    let mut dirty_out = OutputOptions::new(Target::File(MergedFile {
        path: dir.join("dirty.mkv"),
        container: Container::Matroska,
    }));
    dirty_out.work_dir = Some(dirty_work);
    let mut dirty_req = SupplementRequest::new(ExistingFile::new(base_path), None, dirty_out);
    dirty_req.external_subtitles = vec![ExternalSubtitle {
        path: retry_srt,
        label: Label::default(),
        offset_us: 0,
    }];
    let dirty_err = engine()
        .supplement_file(dirty_req)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(
        matches!(
            dirty_err,
            Error::WorkDir {
                problem: WorkDirProblem::NotEmpty,
                ..
            }
        ),
        "{dirty_err:?}"
    );
    assert_eq!(std::fs::read_to_string(&keep_me).unwrap(), "keep me");
}
