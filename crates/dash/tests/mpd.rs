//! MPD 解析：可选的轨、各种寻址方式列出的分片、多个 Period、直播的窗口、文件里的分片索引。

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hs_m3u8_dash::{
    Error, Feature, Index, IndexError, Indexed, Presentation, looks_like_mpd, parse, read_index,
};
use hs_m3u8_hls::{ByteRange, MediaPlaylist, RenditionKind, Url, renditions};

/// 2020-01-01T00:00:00Z
const NEW_YEAR: u64 = 1_577_836_800;

fn parse_at(text: &str, seconds: u64) -> Result<Presentation, Error> {
    let url = Url::parse("https://cdn.example/a/manifest.mpd?token=1").unwrap();
    let now: SystemTime = UNIX_EPOCH + Duration::from_secs(NEW_YEAR + seconds);
    parse(text, &url, now)
}

/// 一个 Period、`body` 为其中内容的点播清单，长 10 秒。
fn vod(body: &str) -> Presentation {
    let text = format!(
        "<MPD type=\"static\" mediaPresentationDuration=\"PT10S\"><Period>{body}</Period></MPD>"
    );
    parse_at(&text, 0).unwrap()
}

/// 第 `index` 个变体的分片：地址（去掉共同的开头）、时长（毫秒）、不连续段。
fn segments(presentation: &Presentation, index: usize) -> Vec<(String, u64, u64)> {
    let track = &presentation.master.variants[index].uri;
    let media = media(presentation, track).unwrap();
    let short = |url: &Url| url.as_str().replace("https://cdn.example/", "");
    media
        .segments
        .iter()
        .map(|s| (short(&s.uri), s.duration_us / 1000, s.discontinuity))
        .collect()
}

/// 地址为 `address` 的轨的分片；没有要先读的索引。
fn media(presentation: &Presentation, address: &Url) -> Result<MediaPlaylist, Error> {
    let track = presentation.track(address).unwrap();
    presentation.media(&track, &HashMap::new())
}

fn listed(segments: &[(String, u64, u64)]) -> Vec<(&str, u64)> {
    segments.iter().map(|(u, d, _)| (u.as_str(), *d)).collect()
}

/// 视频为变体、音频与字幕为 rendition；同一 AdaptationSet 里码率低的音频标为备选；缩略图、快进用的与 WebM 不列。
#[test]
fn representations_become_variants_and_renditions() {
    let template = "<SegmentTemplate media=\"$RepresentationID$/$Number$.m4s\" duration=\"5\"/>";
    let presentation = vod(&format!(
        "{template}\
         <AdaptationSet contentType=\"video\" mimeType=\"video/mp4\" frameRate=\"30000/1001\">\
           <Representation id=\"v1\" bandwidth=\"900\" codecs=\"avc1.64001f\" width=\"1280\" height=\"720\"/>\
           <SupplementalProperty schemeIdUri=\"urn:mpeg:mpegB:cicp:TransferCharacteristics\" value=\"16\"/>\
         </AdaptationSet>\
         <AdaptationSet mimeType=\"video/mp4\">\
           <EssentialProperty schemeIdUri=\"http://dashif.org/guidelines/trickmode\" value=\"1\"/>\
           <Representation id=\"trick\" codecs=\"avc1.64001f\"/>\
         </AdaptationSet>\
         <AdaptationSet mimeType=\"audio/mp4\" lang=\"en\"><Role value=\"main\"/><Label>English</Label>\
           <AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"2\"/>\
           <Representation id=\"low\" bandwidth=\"64\" codecs=\"mp4a.40.2\"/>\
           <Representation id=\"high\" bandwidth=\"128\" codecs=\"mp4a.40.2\"/>\
         </AdaptationSet>\
         <AdaptationSet mimeType=\"audio/webm\"><Representation id=\"opus\" codecs=\"opus\"/></AdaptationSet>\
         <AdaptationSet mimeType=\"image/jpeg\"><Representation id=\"thumbs\"/></AdaptationSet>\
         <AdaptationSet mimeType=\"text/vtt\" lang=\"zh\"><Representation id=\"s\"><BaseURL>s.vtt</BaseURL></Representation></AdaptationSet>"
    ));
    let master = &presentation.master;
    let [variant] = &master.variants[..] else {
        panic!("应只有一个变体：{:?}", master.variants);
    };
    assert_eq!(variant.uri.fragment(), Some("v1"));
    assert_eq!(variant.frame_rate, Some(29_970));
    assert_eq!(variant.video_range.as_deref(), Some("PQ"));
    assert_eq!(variant.codecs, ["avc1.64001f", "mp4a.40.2"]);
    let audio: Vec<_> = renditions(master, RenditionKind::Audio)
        .map(|(_, r)| (r.stable_id.as_deref().unwrap(), r.bandwidth, r.alternate))
        .collect();
    assert_eq!(audio, [("low", Some(64), true), ("high", Some(128), false)]);
    let (_, english) = renditions(master, RenditionKind::Audio).next().unwrap();
    assert_eq!(english.name.as_deref(), Some("English"));
    assert_eq!(english.channels.as_deref(), Some("2"));
    assert!(english.default);
    assert_eq!(renditions(master, RenditionKind::Subtitles).count(), 1);
}

/// 模板的各种写法；属性与 BaseURL 逐级继承，最后一片的时长到 Period 结束为止。
#[test]
fn templates_are_expanded_with_inherited_attributes() {
    let presentation = vod("<BaseURL>media/</BaseURL>\
         <SegmentTemplate timescale=\"1000\" startNumber=\"7\" duration=\"4000\"/>\
         <AdaptationSet mimeType=\"video/mp4\"><BaseURL>hd/</BaseURL>\
           <SegmentTemplate media=\"$RepresentationID$-$Bandwidth$-$Number%03d$-$$.m4s\" initialization=\"$RepresentationID$.mp4\"/>\
           <Representation id=\"v\" bandwidth=\"9\"/>\
         </AdaptationSet>");
    assert_eq!(
        listed(&segments(&presentation, 0)),
        [
            ("a/media/hd/v-9-007-$.m4s", 4000),
            ("a/media/hd/v-9-008-$.m4s", 4000),
            ("a/media/hd/v-9-009-$.m4s", 2000),
        ]
    );
    let track = &presentation.master.variants[0].uri;
    let media = media(&presentation, track).unwrap();
    let init = media.segments[0].init.as_ref().unwrap();
    assert_eq!(init.uri.as_str(), "https://cdn.example/a/media/hd/v.mp4");
}

/// SegmentTimeline：重复、跳到新的时刻、负的重复次数（到下一个 S 或 Period 结束）。
#[test]
fn timelines_repeat_until_the_next_entry_or_the_end() {
    let presentation = vod(
        "<AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\">\
         <SegmentTemplate media=\"$Time$\" timescale=\"10\" presentationTimeOffset=\"100\"><SegmentTimeline>\
           <S t=\"80\" d=\"10\" r=\"2\"/><S d=\"20\" r=\"-1\"/><S t=\"150\" d=\"25\" r=\"-1\"/>\
         </SegmentTimeline></SegmentTemplate></Representation></AdaptationSet>",
    );
    assert_eq!(
        listed(&segments(&presentation, 0)),
        [
            ("a/100", 1000),
            ("a/110", 2000),
            ("a/130", 2000),
            ("a/150", 2500),
            ("a/175", 2500),
        ]
    );
}

#[test]
fn segment_lists_give_addresses_and_byte_ranges() {
    let presentation = vod(
        "<AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\"><BaseURL>v.mp4</BaseURL>\
         <SegmentList duration=\"5\"><Initialization range=\"0-99\"/>\
           <SegmentURL mediaRange=\"100-199\"/><SegmentURL media=\"next.mp4\"/>\
         </SegmentList></Representation></AdaptationSet>",
    );
    let track = &presentation.master.variants[0].uri;
    let media = media(&presentation, track).unwrap();
    let [first, second] = &media.segments[..] else {
        panic!("应有两片");
    };
    let range = |offset| ByteRange {
        offset,
        length: 100,
    };
    assert_eq!(first.uri.path(), "/a/v.mp4");
    assert_eq!(first.byte_range, Some(range(100)));
    assert_eq!(first.init.as_ref().unwrap().byte_range, Some(range(0)));
    assert_eq!(
        (second.uri.path(), second.byte_range),
        ("/a/next.mp4", None)
    );
}

/// 时间线相接的两个 Period 并成一段，边界上两边都列出的分片只算一次；另行编码的广告自成一段，取最接近的轨。
#[test]
fn periods_join_when_their_timelines_continue() {
    let content = |offset: u64, first: u64, id: &str| {
        format!(
            "<Period duration=\"PT5S\"><AdaptationSet mimeType=\"video/mp4\">\
             <Representation id=\"{id}\" width=\"1280\" height=\"720\" bandwidth=\"9\">\
             <SegmentTemplate media=\"{id}/$Number$\" initialization=\"{id}/init\" startNumber=\"{first}\" \
              duration=\"2\" presentationTimeOffset=\"{offset}\"/></Representation>\
             <Representation id=\"{id}-low\" width=\"640\" height=\"360\" bandwidth=\"3\">\
             <SegmentTemplate media=\"{id}-low/$Number$\" initialization=\"{id}-low/init\" startNumber=\"{first}\" \
              duration=\"2\" presentationTimeOffset=\"{offset}\"/></Representation></AdaptationSet></Period>"
        )
    };
    let text = format!(
        "<MPD>{}{}{}</MPD>",
        content(0, 1, "main"),
        content(5, 3, "main"),
        content(0, 1, "ad")
    );
    let presentation = parse_at(&text, 0).unwrap();
    let found = segments(&presentation, 0);
    let names: Vec<_> = found
        .iter()
        .map(|(u, _, group)| (u.as_str(), *group))
        .collect();
    assert_eq!(
        names,
        [
            ("a/main/1", 0),
            ("a/main/2", 0),
            ("a/main/3", 0),
            ("a/main/4", 0),
            ("a/main/5", 0),
            ("a/ad/1", 10_000),
            ("a/ad/2", 10_000),
            ("a/ad/3", 10_000),
        ]
    );
    let low = segments(&presentation, 1);
    assert_eq!(low.last().unwrap().0, "a/ad-low/3");
}

/// 字幕文件里的时刻 0 是 Period 的起点，即画面的时间线上写明的那一刻。
#[test]
fn subtitle_files_start_with_the_period() {
    let presentation = vod(
        "<AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\">\
         <SegmentTemplate media=\"$Number$\" duration=\"5\" presentationTimeOffset=\"100\"/></Representation></AdaptationSet>\
         <AdaptationSet mimeType=\"text/vtt\"><Representation id=\"s\"><BaseURL>s.vtt</BaseURL></Representation></AdaptationSet>",
    );
    let track = presentation.master.renditions[0].uri.clone().unwrap();
    let media = media(&presentation, &track).unwrap();
    let [subtitle] = &media.segments[..] else {
        panic!("应是一个文件");
    };
    assert_eq!(subtitle.duration_us, 10_000_000);
    assert_eq!(subtitle.local_offset_us, 100_000_000);
}

/// 刻度比时长粗时不丢末尾；第一个 S 没写 t 时从 0 起、写了 n 时编号从它起；只有一片的不写时长。
#[test]
fn unusual_templates_list_every_segment() {
    let list = |template: &str, duration: &str| {
        let text = format!(
            "<MPD mediaPresentationDuration=\"{duration}\"><Period><AdaptationSet mimeType=\"video/mp4\">\
             <Representation id=\"v\"><SegmentTemplate {template}</SegmentTemplate></Representation></AdaptationSet></Period></MPD>"
        );
        segments(&parse_at(&text, 0).unwrap(), 0)
    };
    let names = |found: &[(String, u64, u64)]| -> Vec<String> {
        found
            .iter()
            .map(|(uri, ..)| uri.replace("a/", ""))
            .collect()
    };
    let coarse = list("media=\"$Number$\" duration=\"4\">", "PT8.4S");
    assert_eq!(names(&coarse), ["1", "2", "3"]);
    assert_eq!(coarse[2].1, 400);
    let numbered = list(
        "media=\"$Number$-$Time$\" presentationTimeOffset=\"4\"><SegmentTimeline><S n=\"9\" d=\"3\" r=\"2\"/></SegmentTimeline>",
        "PT5S",
    );
    assert_eq!(names(&numbered), ["10-3", "11-6"]);
    let single = list("media=\"whole.mp4\">", "PT5S");
    assert_eq!(single, [("a/whole.mp4".to_owned(), 5000, 0)]);
    let repeated = list(
        "media=\"whole.mp4\" timescale=\"1000000000000\" duration=\"1\">",
        "PT5S",
    );
    assert_eq!(repeated, single);
    let late = list(
        "media=\"$Number$\" presentationTimeOffset=\"9000000000000\"><SegmentTimeline><S t=\"0\" d=\"1\" r=\"9000000000000\"/></SegmentTimeline>",
        "PT5S",
    );
    assert_eq!(names(&late), ["9000000000001"]);
}

/// 时间线相接的 Period 里第一个滑出清单后，后面的仍在原来的不连续段里。
#[test]
fn followed_manifests_keep_their_discontinuities() {
    let period = |start: u64| {
        format!(
            "<Period start=\"PT{start}S\" duration=\"PT2S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\">\
             <SegmentTemplate media=\"$Time$\" initialization=\"init\" presentationTimeOffset=\"{start}\">\
             <SegmentTimeline><S t=\"{start}\" d=\"2\"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period>"
        )
    };
    let manifest = |starts: &[u64]| {
        let periods: String = starts.iter().map(|&start| period(start)).collect();
        parse_at(&format!("<MPD type=\"dynamic\">{periods}</MPD>"), 0).unwrap()
    };
    let mut followed = manifest(&[2, 4]);
    followed.follow(&manifest(&[0, 2]));
    let mut later = manifest(&[4, 6]);
    later.follow(&followed);
    let groups: Vec<u64> = segments(&later, 0)
        .iter()
        .map(|(_, _, group)| *group)
        .collect();
    assert_eq!(groups, [0, 0]);
}

/// 直播按时钟推算：时移窗口里、已整个生成的分片；序号为起点的毫秒数，过一会儿再拉时同一片的不变。
#[test]
fn live_templates_list_what_the_clock_says_is_available() {
    let text = "<MPD type=\"dynamic\" availabilityStartTime=\"2020-01-01T00:00:00Z\" timeShiftBufferDepth=\"PT10S\">\
        <Period id=\"0\" start=\"PT0S\"><AdaptationSet mimeType=\"video/mp4\"><Representation id=\"v\">\
        <SegmentTemplate media=\"$Number$\" duration=\"4\" startNumber=\"1\"/></Representation></AdaptationSet></Period></MPD>";
    let at = |seconds| {
        let presentation = parse_at(text, seconds).unwrap();
        assert!(presentation.live);
        let track = presentation.master.variants[0].uri.clone();
        let media = media(&presentation, &track).unwrap();
        assert!(!media.ended);
        let shown = |s: &hs_m3u8_hls::Segment| (s.uri.path().to_owned(), s.sequence);
        media.segments.iter().map(shown).collect::<Vec<_>>()
    };
    let segment = |number: u64| (format!("/a/{number}"), (number - 1) * 4000);
    assert_eq!(at(3), []);
    // 离结束不到两秒的留到下次：各机器的时钟有出入
    assert_eq!(at(101), [segment(24)]);
    assert_eq!(at(102), [segment(24), segment(25)]);
}

#[test]
fn unsupported_manifests_say_what_is_wrong() {
    let representation = "<Representation id=\"v\"><SegmentTemplate media=\"$Number$\" duration=\"1\"/></Representation>";
    let protected = vod(&format!(
        "<AdaptationSet mimeType=\"video/mp4\">\
         <ContentProtection schemeIdUri=\"urn:mpeg:dash:mp4protection:2011\" value=\"cenc\"/>\
         <ContentProtection schemeIdUri=\"urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED\"/>{representation}</AdaptationSet>"
    ));
    let track = &protected.master.variants[0].uri;
    let drm = media(&protected, track).unwrap_err();
    assert!(
        matches!(&drm, Error::Unsupported { what: Feature::Drm { scheme }, .. }
            if scheme == "urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"),
        "{drm:?}"
    );

    let failed = |text: &str| parse_at(text, 0).unwrap_err();
    let webm = format!(
        "<MPD mediaPresentationDuration=\"PT1S\"><Period><AdaptationSet mimeType=\"video/webm\">{representation}</AdaptationSet></Period></MPD>"
    );
    assert!(matches!(
        failed(&webm),
        Error::Unsupported { what: Feature::MediaTypes(types), .. } if types == ["video/webm"]
    ));
    // 音频只有 WebM 而视频下得了：不能下出没有声音的视频
    let silent = webm.replace("video/webm", "video/mp4").replace(
        "</Period>",
        "<AdaptationSet mimeType=\"audio/webm\"><Representation id=\"a\"/></AdaptationSet></Period>",
    );
    assert!(matches!(
        failed(&silent),
        Error::Unsupported { what: Feature::MediaTypes(types), .. } if types == ["audio/webm"]
    ));
    let remote =
        "<MPD xmlns:xlink=\"http://www.w3.org/1999/xlink\">\n<Period xlink:href=\"ad.xml\"/></MPD>";
    assert_eq!(
        failed(remote),
        Error::Unsupported {
            line: 2,
            what: Feature::RemoteElement
        }
    );
    assert_eq!(failed("<MPD><Period>"), Error::Truncated);
    assert!(matches!(failed("<MPD/>"), Error::Malformed { .. }));
}

#[test]
fn manifests_are_recognized_by_their_root_element() {
    for head in [
        "<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">",
        "\u{FEFF}<?xml version=\"1.0\"?>\n<!-- <x> -->\r\n<mpd:MPD>",
    ] {
        assert!(looks_like_mpd(head.as_bytes()), "{head}");
    }
    for head in [
        "",
        "#EXTM3U",
        "<html>",
        "<?xml version=\"1.0\"?><MPDx>",
        "<!-- MPD",
    ] {
        assert!(!looks_like_mpd(head.as_bytes()), "{head}");
    }
}

fn boxed(kind: &[u8; 4], body: &[u32]) -> Vec<u8> {
    let body: Vec<u8> = body.iter().flat_map(|v| v.to_be_bytes()).collect();
    [&(body.len() as u32 + 8).to_be_bytes()[..], kind, &body].concat()
}

/// 两级索引：第一级指向两个下一级的，它们各指向自己的媒体数据。
#[test]
fn nested_indexes_are_flattened() {
    let child = boxed(b"sidx", &[0, 1, 10, 0, 0, 1, 500, 20, 0]);
    let size = child.len() as u32;
    // 第一个下一级索引之后隔着第二个，用 first_offset 跳过
    let first = boxed(b"sidx", &[0, 1, 10, 0, size, 1, 500, 20, 0]);
    let second = boxed(b"sidx", &[0, 1, 10, 20, 500, 1, 400, 15, 0]);
    let nested = 1 << 31 | size;
    let top = boxed(b"sidx", &[0, 1, 10, 0, 0, 2, nested, 20, 0, nested, 15, 0]);
    let head = [
        boxed(b"ftyp", &[0]),
        boxed(b"moov", &[0]),
        top,
        first,
        second,
    ]
    .concat();

    let index = read_index(&head).unwrap();
    let end = head.len() as u64;
    let segment = |offset, length, start_us, duration_us| Indexed {
        range: ByteRange { offset, length },
        start_us,
        duration_us,
    };
    assert_eq!(
        index,
        Index {
            init: ByteRange {
                offset: 0,
                length: 24
            },
            segments: vec![
                segment(end, 500, 0, 2_000_000),
                segment(end + 500, 400, 2_000_000, 1_500_000),
            ],
        }
    );
    for cut in 0..head.len() {
        assert!(matches!(
            read_index(&head[..cut]),
            Err(IndexError::Incomplete(needed)) if needed > cut as u64
        ));
    }
    let fragmented = [boxed(b"moov", &[0]), boxed(b"moof", &[0])].concat();
    assert_eq!(read_index(&fragmented), Err(IndexError::Missing));
    assert_eq!(read_index(&[0; 64]), Err(IndexError::Malformed));
}
