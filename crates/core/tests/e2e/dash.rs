//! DASH：点播的两种寻址方式，直播的滑动窗口与续录。素材是 fmp4_a，期望输出与直接合并同一批文件的相同。

use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use hs_m3u8_core::hls::Renditions;
use hs_m3u8_core::{Error, LiveEnd, Progress, Resource, SubtitleFileFormat, Unsupported};
use hs_m3u8_remux::{DiscontinuityGroup, Label, Streams, Track};

use crate::live::live_request;
use crate::server::Server;
use crate::{assert_output, engine, expected, fixture, request, run, test_dir, track, video};

const VIDEO: [&str; 2] = ["seg0.m4s", "seg1.m4s"];
const AUDIO: [&str; 3] = ["seg0.m4s", "seg1.m4s", "seg2.m4s"];

/// fmp4_a 全部分片合并的结果；音频标注为来源写的语言。
fn whole(dir: &Path) -> Vec<u8> {
    let audio = Track {
        streams: Streams::Audio,
        label: Label {
            language: Some("en".to_owned()),
            default: true,
            ..Label::default()
        },
    };
    let group = DiscontinuityGroup {
        tracks: vec![
            track("fmp4_a/video", Some("init.mp4"), &VIDEO),
            track("fmp4_a/audio", Some("init.mp4"), &AUDIO),
        ],
    };
    expected(dir, &[video(), audio], &[group])
}

fn put_segments(server: &Server) {
    for (kind, names) in [("video", &VIDEO[..]), ("audio", &AUDIO[..])] {
        for name in names.iter().chain(&["init.mp4"]) {
            let path = format!("{kind}/{name}");
            let body = fixture(&format!("fmp4_a/{path}"));
            server.put(&path, body);
        }
    }
}

/// 视频与音频各一条轨的 MPD，`attributes` 为 MPD 的属性；各轨列出从第 `first` 片起、每片一秒的几片。
fn mpd(attributes: &str, first: [usize; 2], count: [usize; 2]) -> String {
    let set = |kind: &str, more: &str, i: usize| {
        format!(
            "<AdaptationSet mimeType=\"{kind}/mp4\" {more}><Role value=\"main\"/>\
             <Representation id=\"{kind}\" bandwidth=\"1000\">\
             <SegmentTemplate initialization=\"$RepresentationID$/init.mp4\" media=\"$RepresentationID$/seg$Number$.m4s\" \
              startNumber=\"{0}\"><SegmentTimeline><S t=\"{0}\" d=\"1\" r=\"{1}\"/></SegmentTimeline></SegmentTemplate>\
             </Representation></AdaptationSet>",
            first[i],
            count[i] - 1
        )
    };
    format!(
        "<?xml version=\"1.0\"?><MPD {attributes}><Period id=\"p\" start=\"PT0S\">{}{}</Period></MPD>",
        set("video", "", 0),
        set("audio", "lang=\"en\"", 1)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn templates_download_into_one_file() {
    let dir = test_dir("dash_template");
    let server = Server::start().await;
    put_segments(&server);
    server.put("a.mpd", mpd("type=\"static\"", [0, 0], [2, 3]));

    let source = request(server.url("a.mpd"), &dir).source;
    let Resource::Playlist(probe) = engine().identify(&source).await.unwrap() else {
        panic!("应认出是播放列表");
    };
    let segments: Vec<usize> = probe.tracks.iter().map(|t| t.segments).collect();
    assert_eq!((probe.live, segments), (false, vec![2, 3]));

    let output = run(request(server.url("a.mpd"), &dir)).await.unwrap();
    assert_output(&output, &whole(&dir));
}

/// 整条轨是一个文件、清单没列出分片：从文件开头的索引（sidx）读出；没有索引时报错。
#[tokio::test(flavor = "multi_thread")]
async fn single_files_are_cut_by_their_index() {
    let dir = test_dir("dash_indexed");
    let server = Server::start().await;
    for (kind, names) in [("video", &VIDEO[..]), ("audio", &AUDIO[..])] {
        let read = |name: &str| fixture(&format!("fmp4_a/{kind}/{name}"));
        let segments: Vec<Vec<u8>> = names.iter().map(|name| read(name)).collect();
        let references = segments
            .iter()
            .flat_map(|s| [s.len() as u32, 1, 0x9000_0000]);
        let count = segments.len() as u32;
        let fields: Vec<u8> = [0, 1, 1, 0, 0, count]
            .into_iter()
            .chain(references)
            .flat_map(u32::to_be_bytes)
            .collect();
        let mut file = read("init.mp4");
        file.extend((fields.len() as u32 + 8).to_be_bytes());
        file.extend(b"sidx");
        file.extend(fields);
        file.extend(segments.concat());
        server.put(&format!("{kind}.mp4"), file);
    }
    let manifest = |video: &str| {
        format!(
            "<MPD mediaPresentationDuration=\"PT3S\"><Period>\
             <AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\"><BaseURL>{video}</BaseURL></Representation></AdaptationSet>\
             <AdaptationSet mimeType=\"audio/mp4\" lang=\"en\"><Role value=\"main\"/>\
             <Representation id=\"a\"><BaseURL>audio.mp4</BaseURL></Representation></AdaptationSet></Period></MPD>"
        )
    };
    server.put("a.mpd", manifest("video.mp4"));
    let output = run(request(server.url("a.mpd"), &dir)).await.unwrap();
    assert_output(&output, &whole(&dir));

    server.put("plain.mp4", fixture("fmp4_a/video/seg0.m4s"));
    server.put("b.mpd", manifest("plain.mp4"));
    let failed = run(request(server.url("b.mpd"), &test_dir("dash_unindexed"))).await;
    assert!(
        matches!(&failed, Err(Error::Unsupported(Unsupported::NoSegmentIndex(url))) if url.path() == "/plain.mp4"),
        "{failed:?}"
    );
}

const LIVE: &str =
    "type=\"dynamic\" availabilityStartTime=\"2020-01-01T00:00:00Z\" maxSegmentDuration=\"PT0.1S\"";

/// 窗口滑动、最后变成点播的直播：每片录一次，前后相接。
#[tokio::test(flavor = "multi_thread")]
async fn live_windows_are_followed_to_the_end() {
    let dir = test_dir("dash_live");
    let server = Server::start().await;
    put_segments(&server);
    server.put_sequence(
        "a.mpd",
        vec![
            mpd(LIVE, [0, 0], [1, 1]),
            mpd(LIVE, [0, 0], [2, 2]),
            mpd(LIVE, [0, 0], [2, 2]),
            mpd("type=\"static\"", [1, 1], [1, 2]),
        ],
    );
    let req = live_request(server.url("a.mpd"), &dir, Duration::from_secs(10));
    let output = run(req).await.unwrap();

    assert_output(&output, &whole(&dir));
    assert_eq!(output.missed, []);
    assert_eq!(output.live.unwrap().end, Some(LiveEnd::EndList));
}

/// 两个 Period 的内容不相接（init 段的地址不同），音频有一片跨在边界上、两边都列出：各自成一段，都合并进来。
#[tokio::test(flavor = "multi_thread")]
async fn a_segment_across_a_period_boundary_is_in_both() {
    let dir = test_dir("dash_boundary");
    let server = Server::start().await;
    put_segments(&server);
    for kind in ["video", "audio"] {
        server.put(
            &format!("{kind}/init2.mp4"),
            fixture(&format!("fmp4_a/{kind}/init.mp4")),
        );
    }
    let period = |init: &str, offset: usize, video: usize, audio: usize| {
        let set = |kind: &str, first: usize, count: usize| {
            format!(
                "<AdaptationSet mimeType=\"{kind}/mp4\"><Representation id=\"{kind}\">\
                 <SegmentTemplate initialization=\"{kind}/{init}\" media=\"{kind}/seg$Number$.m4s\" startNumber=\"{first}\" \
                  presentationTimeOffset=\"{offset}\" timescale=\"2\"><SegmentTimeline><S t=\"{0}\" d=\"2\" r=\"{1}\"/></SegmentTimeline>\
                 </SegmentTemplate></Representation></AdaptationSet>",
                first * 2 + usize::from(kind == "audio" && first > 0),
                count - 1
            )
        };
        format!(
            "<Period duration=\"PT1.5S\">{}{}</Period>",
            set("video", video, 1),
            set("audio", audio, 2)
        )
    };
    let text = format!(
        "<MPD>{}{}</MPD>",
        period("init.mp4", 0, 0, 0),
        period("init2.mp4", 3, 1, 1)
    );
    server.put("a.mpd", text);
    let output = run(request(server.url("a.mpd"), &dir)).await.unwrap();
    assert_eq!(output.segments, 6);
    assert_eq!(output.missed, []);
}

/// 直播字幕（fMP4 里的 TTML）的 init 段取不到：只有字幕缺失，录制照常。
#[tokio::test(flavor = "multi_thread")]
async fn forbidden_subtitles_do_not_stop_a_live_recording() {
    let dir = test_dir("dash_subtitle_init");
    let server = Server::start().await;
    put_segments(&server);
    server.status("s/init.mp4", StatusCode::FORBIDDEN);
    let subtitles = "<AdaptationSet mimeType=\"application/mp4\" codecs=\"stpp\" lang=\"en\"><Representation id=\"s\">\
        <SegmentTemplate initialization=\"s/init.mp4\" media=\"s/$Number$\"><SegmentTimeline><S t=\"0\" d=\"1\"/></SegmentTimeline>\
        </SegmentTemplate></Representation></AdaptationSet></Period>";
    let with = |text: String| text.replace("</Period>", subtitles);
    server.put_sequence(
        "a.mpd",
        vec![
            with(mpd(LIVE, [0, 0], [1, 1])),
            with(mpd("type=\"static\"", [0, 0], [2, 3])),
        ],
    );
    let mut req = live_request(server.url("a.mpd"), &dir, Duration::from_secs(10));
    req.source.preference.subtitles = Renditions::All;
    req.output.subtitles.files = Some(SubtitleFileFormat::Srt);
    let output = run(req).await.unwrap();

    assert_eq!(output.segments, 5);
    assert!(
        output.missed.iter().all(|m| m.track == 2),
        "{:?}",
        output.missed
    );
    assert!(!output.missed.is_empty());
}

/// 中断后续录：窗口已前移，按分片认出录过的，接着同一个会话录。
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_recordings_continue() {
    let dir = test_dir("dash_resume");
    let server = Server::start().await;
    put_segments(&server);
    server.put("a.mpd", mpd(LIVE, [0, 0], [1, 2]));
    let req = live_request(server.url("a.mpd"), &dir, Duration::from_secs(10));
    let job = engine().start(req.clone()).unwrap();
    let done = |p: &Progress| p.tracks.iter().map(|t| t.segments.done).sum::<usize>() == 3;
    job.control().progress().wait_for(done).await.unwrap();
    job.control().cancel();
    assert!(matches!(job.wait().await, Err(Error::Cancelled)));

    server.put("a.mpd", mpd("type=\"static\"", [0, 1], [2, 2]));
    let output = run(req).await.unwrap();

    assert_output(&output, &whole(&dir));
    assert_eq!(output.missed, []);
    assert_eq!(output.live.unwrap().session_count, 1);
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
}

fn full(kind: &[u8; 4], fields: &[u32]) -> Vec<u8> {
    let body: Vec<u8> = fields.iter().flat_map(|f| f.to_be_bytes()).collect();
    boxed(kind, &body)
}

/// fMP4 字幕轨（stpp）的 init 段，时间基为毫秒。
fn subtitle_init() -> Vec<u8> {
    let mdia = boxed(b"mdia", &full(b"mdhd", &[0, 0, 0, 1000, 0]));
    let trak = boxed(b"trak", &[full(b"tkhd", &[0, 0, 0, 1]), mdia].concat());
    let mvex = boxed(b"mvex", &full(b"trex", &[0, 1, 1, 0, 0, 0]));
    boxed(b"moov", &[trak, mvex].concat())
}

/// 第 `second` 秒的字幕分片，长一秒，文字为 `t<second>`。
fn subtitle_segment(second: u32) -> Vec<u8> {
    let text = format!("<tt><body><p>t{second}</p></body></tt>").into_bytes();
    let moof = |offset: u32| {
        let traf = [
            full(b"tfhd", &[0x02_0000, 1]),
            full(b"tfdt", &[0, second * 1000]),
            full(b"trun", &[0x301, 1, offset, 1000, text.len() as u32]),
        ];
        boxed(b"moof", &boxed(b"traf", &traf.concat()))
    };
    let offset = moof(0).len() as u32 + 8;
    [moof(offset), boxed(b"mdat", &text)].concat()
}

/// 带 fMP4 字幕的直播中断后续录，字幕录过的那片已滑出窗口：音视频与字幕都接着同一个会话录。
#[tokio::test(flavor = "multi_thread")]
async fn recordings_continue_with_fmp4_subtitles() {
    let dir = test_dir("dash_subtitle_resume");
    let server = Server::start().await;
    put_segments(&server);
    server.put("s/init.mp4", subtitle_init());
    for second in 0..3 {
        server.put(&format!("s/{second}"), subtitle_segment(second));
    }
    let with_subtitles = |manifest: String, first: usize, count: usize| {
        let set = format!(
            "<AdaptationSet mimeType=\"application/mp4\" codecs=\"stpp\" lang=\"en\"><Representation id=\"s\">\
             <SegmentTemplate initialization=\"s/init.mp4\" media=\"s/$Time$\"><SegmentTimeline>\
             <S t=\"{first}\" d=\"1\" r=\"{}\"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period>",
            count - 1
        );
        manifest.replace("</Period>", &set)
    };
    server.put("a.mpd", with_subtitles(mpd(LIVE, [0, 0], [1, 2]), 0, 1));
    let mut req = live_request(server.url("a.mpd"), &dir, Duration::from_secs(10));
    req.source.preference.subtitles = Renditions::All;
    req.output.subtitles.files = Some(SubtitleFileFormat::Srt);
    let job = engine().start(req.clone()).unwrap();
    let done = |p: &Progress| p.tracks.iter().map(|t| t.segments.done).sum::<usize>() == 4;
    job.control().progress().wait_for(done).await.unwrap();
    job.control().cancel();
    assert!(matches!(job.wait().await, Err(Error::Cancelled)));

    let ended = mpd("type=\"static\"", [0, 1], [2, 2]);
    server.put("a.mpd", with_subtitles(ended, 1, 2));
    let output = run(req).await.unwrap();

    assert_eq!((output.segments, output.missed), (5, vec![]));
    let live = output.live.unwrap();
    assert_eq!((live.session_count, live.unrecorded_tails), (1, vec![]));
    let srt = std::fs::read_to_string(&output.subtitle_files[0].path).unwrap();
    let texts: Vec<&str> = srt.lines().filter(|l| l.starts_with('t')).collect();
    assert_eq!(texts, ["t0", "t1", "t2"]);
}
