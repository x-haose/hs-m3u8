//! 主播放列表解析与选轨。

use hs_m3u8_hls::{
    Error, Malformed, MasterPlaylist, Playlist, Preference, RenditionChoice, RenditionKey,
    RenditionKind, Renditions, Resolution, SelectError, SelectedRendition, SyntaxError, Url,
    VariantChoice, VariantKey, VariantOrder, VariantPreference, parse, select,
};

const BASE: &str = "https://video.example.com/ext_tw_video/123/pu/pl/master.m3u8?tag=12";

fn master(text: &str) -> MasterPlaylist {
    match parse(text, &Url::parse(BASE).unwrap()).unwrap() {
        Playlist::Master(m) => m,
        Playlist::Media(_) => panic!("应解析为主播放列表"),
    }
}

/// 音视频分离（视频与音频是两条媒体播放列表）的主播放列表，另带一个纯音频变体与一个 I 帧变体。
const SPLIT: &str = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-INDEPENDENT-SEGMENTS\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO,URI=\"/aud/en/index.m3u8\"\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"中文\",LANGUAGE=\"zh\",DEFAULT=YES,URI=\"/aud/zh/index.m3u8\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=288000,RESOLUTION=480x270,CODECS=\"avc1.4d001e,mp4a.40.2\",AUDIO=\"aud\"\n\
    /vid/480x270/index.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=2176000,RESOLUTION=1280x720,CODECS=\"avc1.640020,mp4a.40.2\",AUDIO=\"aud\"\n\
    /vid/1280x720/index.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=9000000,CODECS=\"mp4a.40.2\",AUDIO=\"aud\"\n\
    audio_only.m3u8\n\
    #EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=100000,URI=\"iframe.m3u8\"\n";

#[test]
fn variants_and_renditions_are_parsed() {
    let m = master(SPLIT);
    assert_eq!(m.variants.len(), 3);
    let v = &m.variants[1];
    assert_eq!(
        v.uri.as_str(),
        "https://video.example.com/vid/1280x720/index.m3u8"
    );
    assert_eq!(v.bandwidth, Some(2_176_000));
    assert_eq!(
        v.resolution,
        Some(Resolution {
            width: 1280,
            height: 720
        })
    );
    assert_eq!(v.codecs, ["avc1.640020", "mp4a.40.2"]);
    assert_eq!(v.audio.as_deref(), Some("aud"));
    assert_eq!(
        m.variants[2].uri.as_str(),
        "https://video.example.com/ext_tw_video/123/pu/pl/audio_only.m3u8"
    );

    assert_eq!(m.renditions.len(), 2);
    let zh = &m.renditions[1];
    assert_eq!(zh.kind, RenditionKind::Audio);
    assert_eq!(
        (
            zh.group.as_str(),
            zh.name.as_deref(),
            zh.language.as_deref()
        ),
        ("aud", Some("中文"), Some("zh"))
    );
    assert!(zh.default);
    assert_eq!(
        zh.uri.as_ref().unwrap().as_str(),
        "https://video.example.com/aud/zh/index.m3u8"
    );
}

#[test]
fn stream_inf_without_uri_is_an_error() {
    let err = parse(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-STREAM-INF:BANDWIDTH=2\nb.m3u8\n",
        &Url::parse(BASE).unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        Error::Malformed(Malformed::Syntax {
            line: 2,
            kind: SyntaxError::InfoWithoutUri {
                tag: "EXT-X-STREAM-INF"
            }
        })
    );
}

#[test]
fn best_variant_has_the_highest_resolution_and_ignores_audio_only_variants() {
    let m = master(SPLIT);
    let selection = select(&m, &Preference::default()).unwrap();
    assert_eq!(
        selection.variant.resolution,
        Some(Resolution {
            width: 1280,
            height: 720
        })
    );
}

/// 视频变体没写 RESOLUTION（不合 RFC 8216，但有）时分辨率比不了，按带宽选；只把 CODECS 里全是音频编码的变体当纯音频
/// 排除。
#[test]
fn variants_without_resolution_are_compared_by_bandwidth() {
    let m = master(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,CODECS=\"avc1.640028,mp4a.40.2\"\nhigh.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=9000000,CODECS=\"mp4a.40.2\"\naudio.m3u8\n",
    );
    let selection = select(&m, &Preference::default()).unwrap();
    assert_eq!(selection.variant.bandwidth, Some(5_000_000));

    let only_audio =
        master("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.2\"\na.m3u8\n");
    assert_eq!(
        select(&only_audio, &Preference::default())
            .unwrap()
            .variant_index,
        0
    );
}

#[test]
fn equal_resolutions_fall_back_to_bandwidth() {
    let m = master(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=1920x1080\nlow.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=5000,RESOLUTION=1920X1080\nhigh.m3u8\n",
    );
    let selection = select(&m, &Preference::default()).unwrap();
    assert_eq!(selection.variant.bandwidth, Some(5000));
    assert!(selection.audio.is_empty());
}

#[test]
fn audio_rendition_is_chosen_by_default_flag_or_language() {
    let m = master(SPLIT);
    let default = select(&m, &Preference::default()).unwrap();
    let audio = default.audio.into_iter().next().unwrap();
    assert_eq!(audio.rendition.language.as_deref(), Some("zh"));
    assert_eq!(
        audio.uri.as_str(),
        "https://video.example.com/aud/zh/index.m3u8"
    );

    let english = Preference {
        variant: VariantChoice::Best,
        audio: Renditions::These(vec![RenditionChoice::Language("EN".into())]),
        subtitles: Renditions::None,
    };
    let audio = select(&m, &english)
        .unwrap()
        .audio
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(audio.rendition.name.as_deref(), Some("English"));

    let missing = Preference {
        variant: VariantChoice::Best,
        audio: Renditions::These(vec![RenditionChoice::Language("ja".into())]),
        subtitles: Renditions::None,
    };
    assert_eq!(
        select(&m, &missing).unwrap_err(),
        SelectError::LanguageNotFound {
            kind: RenditionKind::Audio,
            group: "aud".into(),
            language: "ja".into(),
            available: vec!["en".into(), "zh".into()],
        }
    );
}

/// 按下标选同组里的另一条音轨，下标只数音频 rendition；下标越界、不在所选变体音频组里时报错。
#[test]
fn audio_rendition_is_chosen_by_index() {
    let m = master(SPLIT);
    let by_index = |index| Preference {
        variant: VariantChoice::Best,
        audio: Renditions::These(vec![RenditionChoice::Index(index)]),
        subtitles: Renditions::None,
    };
    let audio = select(&m, &by_index(0))
        .unwrap()
        .audio
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(audio.rendition.name.as_deref(), Some("English"));
    assert_eq!(
        select(&m, &by_index(2)).unwrap_err(),
        SelectError::IndexOutOfRange {
            kind: RenditionKind::Audio,
            index: 2,
            count: 2
        }
    );

    // 下标只数音频：排在前面的字幕不算
    let with_subtitles = master(&SPLIT.replacen(
        "#EXT-X-MEDIA:TYPE=AUDIO",
        "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"sub\",NAME=\"zh\",URI=\"sub.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO",
        1,
    ));
    let audio = select(&with_subtitles, &by_index(1))
        .unwrap()
        .audio
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(
        (audio.index, audio.rendition.name.as_deref()),
        (1, Some("中文"))
    );

    let other_group = master(
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"x\",URI=\"x.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"y\",URI=\"y.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"a\"\nv.m3u8\n",
    );
    assert_eq!(
        select(&other_group, &by_index(1)).unwrap_err(),
        SelectError::NotInGroup {
            kind: RenditionKind::Audio,
            index: 1,
            group: Some("a".into())
        }
    );
}

#[test]
fn rendition_without_uri_means_audio_is_muxed_into_the_variant() {
    let m = master(
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\",DEFAULT=YES\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360,AUDIO=\"a\"\nv.m3u8\n",
    );
    let selection = select(&m, &Preference::default()).unwrap();
    assert!(selection.audio.is_empty());
    assert!(selection.muxed_audio);
}

#[test]
fn variant_index_is_bounds_checked() {
    let m = master(SPLIT);
    let first = Preference {
        variant: VariantChoice::Index(0),
        audio: Renditions::Default,
        subtitles: Renditions::None,
    };
    assert_eq!(
        select(&m, &first).unwrap().variant.resolution,
        Some(Resolution {
            width: 480,
            height: 270
        })
    );
    let out = Preference {
        variant: VariantChoice::Index(9),
        audio: Renditions::Default,
        subtitles: Renditions::None,
    };
    assert_eq!(
        select(&m, &out).unwrap_err(),
        SelectError::VariantIndexOutOfRange { index: 9, count: 3 }
    );
}

const EN: &str = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8?t=1\"\n";
const LOW: &str = "#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360,AUDIO=\"a\"\nlow.m3u8?t=1\n";

fn matching(master: &MasterPlaylist, variant: usize, audio: usize) -> Preference {
    Preference {
        variant: VariantChoice::Matching(VariantKey::of(master, variant).unwrap()),
        audio: Renditions::These(vec![RenditionChoice::Matching(
            RenditionKey::of(master, RenditionKind::Audio, audio).unwrap(),
        )]),
        subtitles: Renditions::None,
    }
}

/// 主播放列表前面多了变体与音频、地址换了令牌：按下标会选到别的，按身份仍是原来那两条。
#[test]
fn matching_finds_the_same_tracks_after_the_master_changes() {
    let before = master(&format!("#EXTM3U\n{EN}{LOW}"));
    let preference = matching(&before, 0, 0);
    let after = master(&format!(
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"fr\",LANGUAGE=\"fr\",URI=\"fr.m3u8\"\n{}\
         #EXT-X-STREAM-INF:BANDWIDTH=9000,RESOLUTION=1920x1080,AUDIO=\"a\"\nhigh.m3u8\n{}",
        EN.replace("t=1", "t=2"),
        LOW.replace("t=1", "t=2"),
    ));

    let selected = select(&after, &preference).unwrap();
    assert_eq!(
        selected.variant.uri.as_str(),
        "https://video.example.com/ext_tw_video/123/pu/pl/low.m3u8?t=2"
    );
    let audio = selected.audio.into_iter().next().unwrap();
    assert_eq!(audio.index, 1);
    assert_eq!(
        audio.uri.as_str(),
        "https://video.example.com/ext_tw_video/123/pu/pl/en.m3u8?t=2"
    );
}

/// 属性变了即不是同一条：报找不到，不退而选别的。
#[test]
fn matching_reports_tracks_that_are_gone() {
    let before = master(&format!("#EXTM3U\n{EN}{LOW}"));
    let preference = matching(&before, 0, 0);
    let without_variant = master(&format!(
        "#EXTM3U\n{EN}{}",
        LOW.replace("BANDWIDTH=1000", "BANDWIDTH=2000")
    ));
    assert_eq!(
        select(&without_variant, &preference).unwrap_err(),
        SelectError::VariantNotFound
    );
    let without_audio = master(&format!("#EXTM3U\n{}{LOW}", EN.replace("\"en\"", "\"fr\"")));
    assert_eq!(
        select(&without_audio, &preference).unwrap_err(),
        SelectError::NotFound {
            kind: RenditionKind::Audio
        }
    );
}

/// 属性完全相同的冗余流按排在第几区分。
#[test]
fn redundant_variants_are_told_apart_by_position() {
    let m = master(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\na/v.m3u8\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360\nb/v.m3u8\n",
    );
    for index in [0, 1] {
        let key = VariantKey::of(&m, index).unwrap();
        assert!(
            matches!(key, VariantKey::Attributes { occurrence, .. } if occurrence == index),
            "{key:?}"
        );
        let preference = Preference {
            variant: VariantChoice::Matching(key),
            audio: Renditions::Default,
            subtitles: Renditions::None,
        };
        assert_eq!(select(&m, &preference).unwrap().variant_index, index);
    }
}

/// 同一条流经两条路径分发（RFC 8216bis 的 Content Steering 示例）：两条路径的稳定 ID 相同，组名与地址不同。下面是两条
/// 路径各自的音频与变体。
const AUDIO_A: &str = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"A\",NAME=\"English\",DEFAULT=YES,URI=\"eng.m3u8\",LANGUAGE=\"en\",STABLE-RENDITION-ID=\"Audio-37262\"\n";
const AUDIO_B: &str = "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"B\",NAME=\"ENGLISH\",DEFAULT=YES,URI=\"https://b.example.com/audio-eng.m3u8\",LANGUAGE=\"en\",STABLE-RENDITION-ID=\"Audio-37262\"\n";
const VARIANTS_A: &str = "#EXT-X-STREAM-INF:BANDWIDTH=1280000,AUDIO=\"A\",STABLE-VARIANT-ID=\"Video-128\"\n128/video.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=7680000,AUDIO=\"A\",STABLE-VARIANT-ID=\"Video-768\"\n768/video.m3u8\n";
const VARIANTS_B: &str = "#EXT-X-STREAM-INF:BANDWIDTH=1280000,AUDIO=\"B\",STABLE-VARIANT-ID=\"Video-128\"\nhttps://backup.example.com/128/video.m3u8\n\
    #EXT-X-STREAM-INF:BANDWIDTH=7680000,AUDIO=\"B\",STABLE-VARIANT-ID=\"Video-768\"\nhttps://backup.example.com/768/video.m3u8\n";

/// 两条路径的音频之后依次是 `variants` 各段变体的主播放列表。
fn pathways(variants: &[&str]) -> MasterPlaylist {
    master(&format!("#EXTM3U\n{AUDIO_A}{AUDIO_B}{}", variants.concat()))
}

/// 写了稳定 ID 时按它与音频组认：之后拉到的主播放列表码率变了、地址换了令牌、前面多了变体、两条路径换了先后，仍选到
/// 同一路径上的那两条。
#[test]
fn stable_ids_find_the_same_tracks_after_attributes_change() {
    let before = pathways(&[VARIANTS_A, VARIANTS_B]);
    assert_eq!(before.variants[3].stable_id.as_deref(), Some("Video-768"));
    assert_eq!(
        before.renditions[1].stable_id.as_deref(),
        Some("Audio-37262")
    );
    let preference = matching(&before, 3, 1);
    assert_eq!(
        preference.variant,
        VariantChoice::Matching(VariantKey::Stable {
            id: "Video-768".into(),
            audio_group: Some("B".into()),
            occurrence: 0
        })
    );
    assert_eq!(
        preference.audio,
        Renditions::These(vec![RenditionChoice::Matching(RenditionKey::Stable {
            id: "Audio-37262".into(),
            occurrence: 0
        })])
    );

    // 码率变了、地址换了令牌，路径 B 排到了前面，最前面还多了一档
    let changed = |variants: &str| {
        variants
            .replace("7680000", "7700000")
            .replace("video.m3u8\n", "video.m3u8?t=2\n")
    };
    let after = pathways(&[
        "#EXT-X-STREAM-INF:BANDWIDTH=1,STABLE-VARIANT-ID=\"Video-2160\"\n2160/video.m3u8\n",
        &changed(VARIANTS_B),
        &changed(VARIANTS_A),
    ]);
    let selected = select(&after, &preference).unwrap();
    assert_eq!(selected.variant_index, 2);
    assert_eq!(
        selected.variant.uri.as_str(),
        "https://backup.example.com/768/video.m3u8?t=2"
    );
    let audio = selected.audio.into_iter().next().unwrap();
    assert_eq!((audio.index, audio.rendition.group.as_str()), (1, "B"));
}

/// 同一条视频流按音频组各列一行（稳定 ID 相同）：音频组区分这几行，之后中间多了一组、几行换了先后，按身份仍选到原来
/// 那组的那行。
#[test]
fn rows_of_one_stream_are_told_apart_by_audio_group() {
    let media = |group: &str, id: &str| {
        format!(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{group}\",NAME=\"en\",DEFAULT=YES,URI=\"{id}.m3u8\",STABLE-RENDITION-ID=\"{id}\"\n"
        )
    };
    let row = |group: &str, codec: &str| {
        format!(
            "#EXT-X-STREAM-INF:BANDWIDTH=5000000,CODECS=\"avc1.640028,{codec}\",AUDIO=\"{group}\",STABLE-VARIANT-ID=\"v1080\"\nv1080.m3u8\n"
        )
    };
    let before = master(&format!(
        "#EXTM3U\n{}{}{}{}",
        media("aac", "aac-en"),
        media("ec3", "ec3-en"),
        row("aac", "mp4a.40.2"),
        row("ec3", "ec-3"),
    ));
    let preference = Preference {
        variant: VariantChoice::Matching(VariantKey::of(&before, 1).unwrap()),
        audio: Renditions::Default,
        subtitles: Renditions::None,
    };
    let after = master(&format!(
        "#EXTM3U\n{}{}{}{}{}{}",
        media("aac", "aac-en"),
        media("ac3", "ac3-en"),
        media("ec3", "ec3-en"),
        row("ec3", "ec-3"),
        row("ac3", "ac-3"),
        row("aac", "mp4a.40.2"),
    ));

    let selected = select(&after, &preference).unwrap();

    assert_eq!(selected.variant.audio.as_deref(), Some("ec3"));
    assert_eq!(
        selected
            .audio
            .into_iter()
            .next()
            .unwrap()
            .rendition
            .stable_id
            .as_deref(),
        Some("ec3-en")
    );
}

/// 音频按身份在所选变体的音频组里找：另一条路径上的变体配它那一组里稳定 ID 相同的音频；变体没有引用音频组时报找不到。
#[test]
fn matching_audio_is_looked_up_in_the_variant_group() {
    let m = pathways(&[VARIANTS_A, VARIANTS_B]);
    let preference = Preference {
        variant: VariantChoice::Index(1),
        audio: Renditions::These(vec![RenditionChoice::Matching(
            RenditionKey::of(&m, RenditionKind::Audio, 1).unwrap(),
        )]),
        subtitles: Renditions::None,
    };
    let audio = select(&m, &preference)
        .unwrap()
        .audio
        .into_iter()
        .next()
        .unwrap();
    assert_eq!((audio.index, audio.rendition.group.as_str()), (0, "A"));

    let without_group = master(&format!(
        "#EXTM3U\n{EN}#EXT-X-STREAM-INF:BANDWIDTH=1000\nv.m3u8\n"
    ));
    let preference = Preference {
        variant: VariantChoice::Best,
        audio: Renditions::These(vec![RenditionChoice::Matching(
            RenditionKey::of(&without_group, RenditionKind::Audio, 0).unwrap(),
        )]),
        subtitles: Renditions::None,
    };
    assert_eq!(
        select(&without_group, &preference).unwrap_err(),
        SelectError::NotFound {
            kind: RenditionKind::Audio
        }
    );
}

/// 没写稳定 ID 时按属性认，之后来源写上了稳定 ID 也找得回。
#[test]
fn attribute_keys_find_tracks_that_gained_stable_ids() {
    let before = master(&format!("#EXTM3U\n{EN}{LOW}"));
    let preference = matching(&before, 0, 0);
    assert!(matches!(
        preference.variant,
        VariantChoice::Matching(VariantKey::Attributes { .. })
    ));
    let after = master(&format!(
        "#EXTM3U\n{}{}",
        EN.replace("DEFAULT=YES", "DEFAULT=YES,STABLE-RENDITION-ID=\"en\""),
        LOW.replace("AUDIO=", "STABLE-VARIANT-ID=\"low\",AUDIO="),
    ));
    let selected = select(&after, &preference).unwrap();
    assert_eq!(selected.variant_index, 0);
    assert_eq!(selected.audio.into_iter().next().unwrap().index, 0);
}

/// 两条音频、两条字幕（一条 DEFAULT=YES、FORCED=YES），变体引用两个组。
const TRACKS: &str = "#EXTM3U\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES,CHANNELS=\"2\",URI=\"en.m3u8\"\n\
    #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Deutsch\",LANGUAGE=\"de\",CHANNELS=\"6\",URI=\"de.m3u8\"\n\
    #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"简体\",LANGUAGE=\"zh-Hans\",URI=\"zh.m3u8\"\n\
    #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English (forced)\",LANGUAGE=\"en\",DEFAULT=YES,FORCED=YES,URI=\"enf.m3u8\"\n\
    #EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=640x360,AUDIO=\"a\",SUBTITLES=\"s\"\nv.m3u8\n";

fn names(selected: &[hs_m3u8_hls::SelectedRendition]) -> Vec<&str> {
    selected
        .iter()
        .map(|s| s.rendition.name.as_deref().unwrap())
        .collect()
}

#[test]
fn subtitle_group_and_rendition_flags_are_parsed() {
    let m = master(TRACKS);
    assert_eq!(m.variants[0].subtitles.as_deref(), Some("s"));
    let (en, forced) = (&m.renditions[0], &m.renditions[3]);
    assert!(en.autoselect && !en.forced);
    assert_eq!(en.channels.as_deref(), Some("2"));
    assert_eq!(forced.kind, RenditionKind::Subtitles);
    assert!(forced.forced && forced.default && !forced.autoselect);
}

/// 全部、逐个指定（按给出的顺序）、不要；默认不选字幕。
#[test]
fn several_audio_and_subtitle_renditions_are_selected() {
    let m = master(TRACKS);
    let default = select(&m, &Preference::default()).unwrap();
    assert_eq!(names(&default.audio), ["English"]);
    assert!(default.subtitles.is_empty() && !default.muxed_audio);

    let all = Preference {
        audio: Renditions::All,
        subtitles: Renditions::All,
        ..Preference::default()
    };
    let all = select(&m, &all).unwrap();
    assert_eq!(names(&all.audio), ["English", "Deutsch"]);
    assert_eq!(names(&all.subtitles), ["简体", "English (forced)"]);
    assert_eq!(all.subtitles[1].index, 1);

    let these = Preference {
        audio: Renditions::These(vec![
            RenditionChoice::Language("de".into()),
            RenditionChoice::Index(0),
        ]),
        subtitles: Renditions::Default,
        ..Preference::default()
    };
    let these = select(&m, &these).unwrap();
    assert_eq!(names(&these.audio), ["Deutsch", "English"]);
    assert_eq!(names(&these.subtitles), ["English (forced)"]);

    let none = Preference {
        audio: Renditions::None,
        ..Preference::default()
    };
    let none = select(&m, &none).unwrap();
    assert!(none.audio.is_empty() && !none.muxed_audio);
}

/// 两项选到同一条报错；字幕按下标只数字幕。
#[test]
fn a_rendition_chosen_twice_is_an_error() {
    let m = master(TRACKS);
    let twice = Preference {
        subtitles: Renditions::These(vec![
            RenditionChoice::Language("EN".into()),
            RenditionChoice::Index(1),
        ]),
        ..Preference::default()
    };
    assert_eq!(
        select(&m, &twice).unwrap_err(),
        SelectError::Duplicate {
            kind: RenditionKind::Subtitles,
            index: 1
        }
    );
}

/// 没写 URI 的字幕不合 RFC 8216，选到时报错；变体里没有音频组时默认用混着的音频，选 None 则不要。
#[test]
fn subtitles_without_uri_and_muxed_audio() {
    let m = master(
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"x\",DEFAULT=YES\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1000,SUBTITLES=\"s\"\nv.m3u8\n",
    );
    let preference = Preference {
        subtitles: Renditions::Default,
        ..Preference::default()
    };
    assert_eq!(
        select(&m, &preference).unwrap_err(),
        SelectError::SubtitlesWithoutUri { index: 0 }
    );
    assert!(select(&m, &Preference::default()).unwrap().muxed_audio);
    let none = Preference {
        audio: Renditions::None,
        ..Preference::default()
    };
    assert!(!select(&m, &none).unwrap().muxed_audio);
}

/// 变体引用的音频组在主播放列表里没有（来源写错了组名）：默认与全部用变体里混着的音频，不把音频丢掉；点名的照组名
/// 报找不到，不悄悄换成混着的。
#[test]
fn a_variant_referencing_a_missing_audio_group_keeps_its_muxed_audio() {
    let m = master("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"aud\"\nv.m3u8\n");
    for audio in [Renditions::Default, Renditions::All] {
        let preference = Preference {
            audio,
            ..Preference::default()
        };
        let selection = select(&m, &preference).unwrap();
        assert!(selection.muxed_audio && selection.audio.is_empty());
    }
    let named = |choice| Preference {
        audio: Renditions::These(vec![choice]),
        ..Preference::default()
    };
    assert_eq!(
        select(&m, &named(RenditionChoice::Language("en".into()))).unwrap_err(),
        SelectError::LanguageNotFound {
            kind: RenditionKind::Audio,
            group: "aud".into(),
            language: "en".into(),
            available: Vec::new(),
        }
    );
}

/// 按语言点名的字幕在变体没有字幕组时报找不到，不静默不选；空的逐个指定报错。
#[test]
fn named_subtitles_without_a_group_and_empty_choices_are_errors() {
    let m = master("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n");
    let zh = Preference {
        subtitles: Renditions::These(vec![RenditionChoice::Language("zh".into())]),
        ..Preference::default()
    };
    assert_eq!(
        select(&m, &zh).unwrap_err(),
        SelectError::NoGroup {
            kind: RenditionKind::Subtitles
        }
    );
    let empty = Preference {
        audio: Renditions::These(Vec::new()),
        ..Preference::default()
    };
    assert_eq!(
        select(&m, &empty).unwrap_err(),
        SelectError::NoChoices {
            kind: RenditionKind::Audio
        }
    );
}

/// 画质上限按短边比，都超过时取最低的一档；同一分辨率里按取向排，分辨率总在前。
#[test]
fn variants_are_preferred_within_a_height_limit() {
    let variants = [
        (
            "4k-hevc",
            "BANDWIDTH=9000,RESOLUTION=3840x2160,CODECS=\"hvc1.2.4.L150\",VIDEO-RANGE=PQ",
        ),
        (
            "hevc60",
            "BANDWIDTH=3000,RESOLUTION=1920x1080,CODECS=\"hvc1.1.6.L123\",FRAME-RATE=59.940",
        ),
        (
            "avc30",
            "BANDWIDTH=5000,RESOLUTION=1920x1080,CODECS=\"avc1.640028\",FRAME-RATE=29.970",
        ),
        (
            "thin30",
            "BANDWIDTH=1000,RESOLUTION=1920x1080,FRAME-RATE=30.000",
        ),
        (
            "portrait",
            "BANDWIDTH=2000,RESOLUTION=720x1280,CODECS=\"avc1.64001f\"",
        ),
        ("unknown", "BANDWIDTH=99000,CODECS=\"avc1.64001f\""),
    ];
    let playlist = |names: &[&str]| {
        let lines = variants.iter().filter(|(name, _)| names.contains(name));
        let lines =
            lines.map(|(name, attributes)| format!("#EXT-X-STREAM-INF:{attributes}\n{name}\n"));
        master(&format!("#EXTM3U\n{}", lines.collect::<String>()))
    };
    let sized = ["4k-hevc", "hevc60", "avc30", "portrait"];
    let all = ["4k-hevc", "hevc60", "avc30", "portrait", "unknown"];
    let (quality, compatibility) = (VariantOrder::Quality, VariantOrder::Compatibility);
    for (names, max_height, order, chosen) in [
        (&sized[..], None, compatibility, "4k-hevc"),
        (&sized, Some(1080), quality, "hevc60"),
        (&sized, Some(1080), compatibility, "avc30"),
        (&sized, Some(720), quality, "portrait"),
        (&sized, Some(360), quality, "portrait"),
        (&all, Some(1080), quality, "hevc60"),
        (&all, None, quality, "unknown"),
        (&["4k-hevc", "unknown"], Some(1080), quality, "4k-hevc"),
        (&["unknown"], Some(1080), quality, "unknown"),
        (&["avc30", "thin30"], None, quality, "avc30"),
    ] {
        let preference = Preference {
            variant: VariantChoice::Preferred(VariantPreference { max_height, order }),
            ..Preference::default()
        };
        let selection = select(&playlist(names), &preference).unwrap();
        let path = selection.variant.uri.path().to_owned();
        assert!(
            path.ends_with(chosen),
            "{names:?} {max_height:?} {order:?}：{path}"
        );
    }
}

/// 按语言选：都要的按出现顺序；只要第一种的优先取默认的；都没有时音频用默认的，字幕不选。
#[test]
fn renditions_are_chosen_by_language_preference() {
    let mut text = String::from("#EXTM3U\n");
    for (kind, group) in [("AUDIO", "a"), ("SUBTITLES", "s")] {
        for (name, language, default) in [
            ("en", "en", "YES"),
            ("comments", "ja", "NO"),
            ("ja", "ja-JP", "YES"),
            ("zh", "zh-Hans", "NO"),
        ] {
            text += &format!(
                "#EXT-X-MEDIA:TYPE={kind},GROUP-ID=\"{group}\",NAME=\"{name}\",LANGUAGE=\"{language}\",DEFAULT={default},URI=\"{name}\"\n"
            );
        }
    }
    text += "#EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\",SUBTITLES=\"s\"\nv\n";
    let m = master(&text);
    let languages = |l: &[&str]| Renditions::Languages(l.iter().map(|&l| l.to_owned()).collect());
    let first = |l: &[&str]| Renditions::FirstLanguage(l.iter().map(|&l| l.to_owned()).collect());
    for (choice, audio, subtitles) in [
        (
            languages(&["ZH", "ja"]),
            &["comments", "ja", "zh"][..],
            &["comments", "ja", "zh"][..],
        ),
        (first(&["fr", "ja", "en"]), &["ja"], &["ja"]),
        (first(&["fr"]), &["en"], &[]),
        (languages(&["fr"]), &["en"], &[]),
    ] {
        let preference = Preference {
            audio: choice.clone(),
            subtitles: choice.clone(),
            ..Preference::default()
        };
        let selection = select(&m, &preference).unwrap();
        let names = |selected: &[SelectedRendition]| -> Vec<String> {
            selected
                .iter()
                .map(|s| s.rendition.name.clone().unwrap())
                .collect()
        };
        assert_eq!(names(&selection.audio), audio, "{choice:?}");
        assert_eq!(names(&selection.subtitles), subtitles, "{choice:?}");
    }
}

/// 只要一条字幕时不取强制字幕，除非这种语言只有它。
#[test]
fn full_subtitles_are_preferred_to_forced_ones() {
    let m = master(
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"forced\",LANGUAGE=\"es\",DEFAULT=YES,FORCED=YES,URI=\"f\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"full\",LANGUAGE=\"es\",URI=\"s\"\n\
         #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"only\",LANGUAGE=\"fr\",FORCED=YES,URI=\"o\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES=\"s\"\nv\n",
    );
    for (language, index) in [("es", 1), ("fr", 2)] {
        let preference = Preference {
            subtitles: Renditions::FirstLanguage(vec![language.into()]),
            ..Preference::default()
        };
        let selection = select(&m, &preference).unwrap();
        assert_eq!(selection.subtitles[0].index, index, "{language}");
    }
}
