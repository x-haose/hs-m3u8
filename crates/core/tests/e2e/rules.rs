use crate::{engine, fixture, request, run, server::Server, test_dir};
use hs_m3u8_core::{
    Compare, Condition, Error, Source, TrackRule, TrackRules, WorkDirProblem,
    hls::{SelectError, VariantChoice, VariantPreference},
};

const HLS: &str = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Commentary",DEFAULT=YES,LANGUAGE="zh",URI="c"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Main",CHANNELS="2",LANGUAGE="zho",URI="m"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Dub",LANGUAGE="en",URI="d"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="AD",LANGUAGE="eng",CHARACTERISTICS="public.accessibility.describes-video",URI="ad"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",LANGUAGE="zh",NAME="Full",URI="full"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",LANGUAGE="zh",NAME="Signs",FORCED=YES,URI="signs"
#EXT-X-STREAM-INF:STABLE-VARIANT-ID="small",BANDWIDTH=500,RESOLUTION=1920x1080,FRAME-RATE=29.97,CODECS="avc1.64000c,mp4a.40.2",AUDIO="a",SUBTITLES="s"
small
#EXT-X-STREAM-INF:BANDWIDTH=900,RESOLUTION=3840x2160
large
"#;

#[tokio::test]
async fn hard_cap_does_not_use_the_legacy_fallback() {
    let server = Server::start().await;
    server.put("index", HLS);
    let engine = engine();
    let mut s = Source::new(server.url("index"));
    s.preference.variant = VariantChoice::Preferred(VariantPreference {
        max_height: Some(720),
        ..Default::default()
    });
    assert_eq!(
        engine
            .list_tracks(&s)
            .await
            .unwrap()
            .unwrap()
            .selected
            .variant
            .index,
        0
    );
    s.rules.video = Some(TrackRule {
        require: vec![Condition::Height(Compare::Le, 720)],
        ..Default::default()
    });
    let Err(Error::Select(SelectError::Unmatched { candidates, .. })) = engine.probe(&s).await
    else {
        panic!("不应超过硬上限")
    };
    assert_eq!(candidates.len(), 2);
    assert!(candidates[0].contains("1920x1080") && candidates[1].contains("height<=720"));
    s.rules = TrackRules::parse(None, Some("lang=fr"), None, None).unwrap();
    let err = engine.probe(&s).await.unwrap_err();
    assert!(err.to_string().contains("lang=fr") && err.to_string().contains("Commentary"));
    assert_eq!(server.hits("large") + server.hits("small"), 0);
}

#[tokio::test]
async fn groups_roles_aliases_and_language_quotas() {
    let server = Server::start().await;
    server.put("index", HLS);
    let engine = engine();
    let mut s = Source::new(server.url("index"));
    for (rule, expected) in [
        ("lang=zh,role=main,channels>=2,codec=mp4a", vec![1]),
        ("role=description|dub,take=all", vec![2, 3]),
        ("?lang=ja,role!=commentary,each=best", vec![1, 2]),
        ("each=2", vec![1, 0, 2, 3]),
        ("lang=zh|en,each=all,!name=AD", vec![1, 0, 2]),
        ("?role=commentary,take=2", vec![0, 1]),
        ("?lang=fr,?role=dub", vec![2]),
    ] {
        s.rules = TrackRules::parse(
            Some("width<=1920,resolution=1920x1080,bitrate<600,fps>=29.970,codec=avc1,id=small"),
            Some(rule),
            Some("role=forced"),
            None,
        )
        .unwrap();
        let picked = engine.list_tracks(&s).await.unwrap().unwrap().selected;
        assert_eq!(
            picked.audio.iter().map(|a| a.index).collect::<Vec<_>>(),
            expected,
            "{rule}"
        );
        assert_eq!(picked.subtitles[0].index, 1);
    }
    s.rules = TrackRules::parse(None, Some("role=main"), Some("role=forced"), None).unwrap();
    for path in ["small", "m", "full"] {
        server.put(path, "#EXTM3U\n#EXTINF:1,\ns.ts\n#EXT-X-ENDLIST\n");
    }
    assert!(matches!(engine.probe(&s).await, Err(Error::Http { .. })));
    server.put("signs", "#EXTM3U\n#EXTINF:1,\ns.sup\n#EXT-X-ENDLIST\n");
    assert!(matches!(engine.probe(&s).await, Err(Error::Unsupported(_))));
    server.put("signs", "#EXTM3U\n#EXTINF:1,\ns.vtt\n#EXT-X-ENDLIST\n");
    assert_eq!(
        engine
            .probe(&s)
            .await
            .unwrap()
            .master
            .unwrap()
            .selected
            .variant
            .index,
        0
    );
    assert_eq!(server.hits("large"), 0);
}

#[tokio::test]
async fn period_filter_applies_to_media_and_rejects_over_limit_parts() {
    let server = Server::start().await;
    let period = |id: &str, height: u32, len: u32| {
        format!(
            r#"<Period id="{id}" duration="PT{len}S">
        <AdaptationSet mimeType="video/mp4"><Representation id="v" width="1280" height="{height}" bandwidth="400">
        <SegmentTemplate media="{id}-$Number$.m4s" duration="1"/></Representation></AdaptationSet></Period>"#
        )
    };
    server.put(
        "test.mpd",
        format!(
            "<MPD>{}{}</MPD>",
            period("ad", 1080, 1),
            period("film", 720, 2)
        ),
    );
    let mut s = Source::new(server.url("test.mpd"));
    let engine = engine();
    s.rules.video = Some("height<=720".parse().unwrap());
    assert!(
        engine
            .probe(&s)
            .await
            .unwrap_err()
            .to_string()
            .contains("Period #0")
    );
    for rule in ["id=film", "id!=ad", "index=1", "duration>1"] {
        s.rules.period = Some(rule.parse().unwrap());
        s.rules.video = Some("duration=2,height<=720".parse().unwrap());
        assert_eq!(engine.probe(&s).await.unwrap().tracks[0].segments, 2);
    }
    s.rules.period = Some("id=missing".parse().unwrap());
    assert!(
        engine
            .probe(&s)
            .await
            .unwrap_err()
            .to_string()
            .contains("film")
    );
}

#[tokio::test]
async fn resume_checks_the_recorded_track_without_reordering() {
    let dir = test_dir("resume_advanced");
    let server = Server::start().await;
    let master =
        |bw| format!("#EXTM3U\n#EXT-X-STREAM-INF:STABLE-VARIANT-ID=\"v\",BANDWIDTH={bw}\nv\n");
    server.put("index", master(100));
    server.put(
        "v",
        "#EXTM3U\n#EXTINF:1,\n0.ts\n#EXTINF:1,\n1.ts\n#EXT-X-ENDLIST\n",
    );
    server.put("0.ts", fixture("ts_long/seg0.ts"));
    let mut req = request(server.url("index"), &dir);

    req.source.rules.video = Some("duration>=1.5,bitrate<=200".parse().unwrap());
    assert!(matches!(run(req.clone()).await, Err(Error::Segment { .. })));
    assert_eq!(server.hits("v"), 1);
    let job = dir.join("out.hsdl/job.json");
    let saved = std::fs::read(&job).unwrap();
    let mut changed = req.clone();
    changed.source.rules.video = Some("bitrate<300".parse().unwrap());
    assert!(matches!(
        run(changed).await,
        Err(Error::WorkDir {
            problem: WorkDirProblem::PreferenceChanged,
            ..
        })
    ));
    assert_eq!(server.hits("index"), 1);
    server.put("index", master(250));
    assert!(matches!(run(req.clone()).await, Err(Error::Select(_))));
    assert_eq!(std::fs::read(&job).unwrap(), saved);
    server.put(
        "index",
        master(100) + "#EXT-X-STREAM-INF:BANDWIDTH=190\nbetter\n",
    );
    server.put("1.ts", fixture("ts_long/seg1.ts"));
    run(req).await.unwrap();
    assert_eq!(server.hits("better"), 0);
}

#[tokio::test]
async fn duration_reads_only_viable_candidates() {
    let server = Server::start().await;
    server.put("master", HLS);
    for name in ["small", "c"] {
        server.put(name, "#EXTM3U\n#EXTINF:2,\ns.ts\n#EXT-X-ENDLIST\n");
    }
    let mut s = Source::new(server.url("master"));
    s.preference.variant = VariantChoice::Index(0);
    s.rules.video = Some("duration>1".parse().unwrap());
    engine().probe(&s).await.unwrap();
    assert_eq!(server.hits("large"), 0);
    s.preference.variant = VariantChoice::Best;
    s.rules.audio = Some("lang=ja".parse().unwrap());
    assert!(matches!(engine().probe(&s).await, Err(Error::Select(_))));
    assert_eq!((server.hits("small"), server.hits("large")), (1, 0));

    server.put("index.mpd",r#"<MPD><Period duration="PT10S"><AdaptationSet mimeType="video/mp4">
      <Representation id="short" bandwidth="600"><SegmentTemplate media="high-$Number$.m4s" duration="2" endNumber="2"/></Representation>
      <Representation id="full" bandwidth="500"><SegmentTemplate media="low-$Number$.m4s" duration="2" endNumber="5"/></Representation>
    </AdaptationSet></Period></MPD>"#);
    let mut s = Source::new(server.url("index.mpd"));
    s.rules.video = Some("duration>=8".parse().unwrap());
    let probe = engine().probe(&s).await.unwrap();
    assert_eq!(probe.master.unwrap().selected.variant.index, 1);
    assert_eq!(probe.tracks[0].segments, 5);
}

#[tokio::test]
async fn period_and_bitrate_filter_before_matching_segments() {
    let server = Server::start().await;
    server.put("index.mpd",r#"<MPD>
    <Period id="ad" duration="PT1S"><AdaptationSet mimeType="video/webm"><Representation id="ad" bandwidth="100"/></AdaptationSet></Period>
    <Period id="film" duration="PT4S"><AdaptationSet mimeType="video/mp4">
      <Representation id="v" bandwidth="400"><SegmentTemplate media="film-$Number$.m4s" duration="2"/></Representation>
    </AdaptationSet></Period>
    <Period id="last" duration="PT2S"><AdaptationSet mimeType="video/mp4">
      <Representation id="hi" bandwidth="450"><SegmentTemplate media="hi-$Number$.m4s" duration="1"/></Representation>
      <Representation id="lo" bandwidth="200"><SegmentTemplate media="lo-$Number$.m4s" duration="2"/></Representation>
    </AdaptationSet></Period></MPD>"#);
    let mut s = Source::new(server.url("index.mpd"));
    assert!(matches!(
        engine().probe(&s).await,
        Err(Error::Unsupported(_))
    ));
    s.rules = TrackRules::parse(Some("bitrate<=400"), None, None, Some("id!=ad")).unwrap();
    let probe = engine().probe(&s).await.unwrap();
    assert_eq!(probe.master.unwrap().periods[0].index, 1);
    assert_eq!(probe.tracks[0].segments, 3);
}

#[tokio::test]
async fn separate_languages_cannot_change_mid_track() {
    let server = Server::start().await;
    let mpd = |lang: &str| {
        format!(
            r#"<MPD>
    <Period duration="PT4S">
      <AdaptationSet mimeType="video/mp4"><Representation id="v"><SegmentTemplate media="v-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="en"><Representation id="a" bandwidth="128"><SegmentTemplate media="a-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="zh"><Representation id="b" bandwidth="128"><SegmentTemplate media="b-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
    </Period>
    <Period duration="PT2S">
      <AdaptationSet mimeType="video/mp4"><Representation id="v"><SegmentTemplate media="v-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="eng"><Representation id="a" bandwidth="128"><SegmentTemplate media="a-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
      <AdaptationSet mimeType="audio/mp4" lang="{lang}"><Representation id="c" bandwidth="64"><SegmentTemplate media="c-$Number$.m4s" duration="2"/></Representation></AdaptationSet>
    </Period></MPD>"#
        )
    };
    let mut s = Source::new(server.url("index.mpd"));
    server.put("index.mpd", mpd("en"));
    s.rules.audio = Some("lang=en|zh,each=best".parse().unwrap());
    let error = engine().probe(&s).await.unwrap_err().to_string();
    assert!(
        error.contains("Period #1") && error.contains("zh") && error.contains("en"),
        "{error}"
    );
    s.rules.audio = Some("duration>0,?lang=zh".parse().unwrap());
    let picked = engine().probe(&s).await.unwrap().master.unwrap().selected;
    assert_eq!(picked.audio[0].language.as_deref(), Some("en"));
    server.put("index.mpd", mpd("zho"));
    s.rules.audio = Some("lang=en|zh,each=best".parse().unwrap());
    assert_eq!(engine().probe(&s).await.unwrap().tracks.len(), 3);
}

#[test]
fn invalid_rules_do_not_become_preferences() {
    for text in [
        "",
        "lang=zh|",
        "role=unknown",
        "?lang!=zh",
        "id>v",
        "each=0",
        "each=1,take=2",
        "duration=1.0000001",
        "fps=NaN",
        "height==720",
        "bitrate>18446744073709551616",
    ] {
        assert!(text.parse::<TrackRule>().is_err(), "{text}");
    }
    assert!(TrackRules::parse(Some("each=all"), None, None, None).is_err());
    assert!(TrackRules::parse(None, Some("height=720"), None, None).is_err());
    assert!(TrackRules::parse(None, None, None, Some("?id=1")).is_err());
}

/// 纯音频 DASH 下，通过 `VariantInfo::choice()`（`VariantChoice::Matching`）固定低码率变体并与
/// `TrackRules::audio` 组合时，应与 `VariantChoice::Index` 同样选中该变体而不是误报不符。
#[tokio::test(flavor = "multi_thread")]
async fn audio_only_dash_matching_variant_combines_with_audio_rule() {
    let server = Server::start().await;
    for name in ["init.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"] {
        server.put(name, fixture(&format!("fmp4_a/audio/{name}")));
    }
    let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT3.0S">
  <Period id="0" start="PT0S">
    <AdaptationSet contentType="audio" lang="en">
      <Representation id="a0" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="64000">
        <SegmentTemplate initialization="init.mp4" media="seg$Number$.m4s" startNumber="0">
          <SegmentTimeline><S t="0" d="1" r="2" /></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" lang="ja">
      <Representation id="a1" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="128000">
        <SegmentTemplate initialization="init.mp4" media="seg$Number$.m4s" startNumber="0">
          <SegmentTimeline><S t="0" d="1" r="2" /></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    server.put("audio.mpd", mpd);

    let url = server.url("audio.mpd");
    let mut inspect = Source::new(url.clone());
    inspect.rules = TrackRules::parse(None, Some("lang=en|ja"), None, None).unwrap();
    let master = engine()
        .list_tracks(&inspect)
        .await
        .unwrap()
        .expect("DASH 应返回主清单");
    assert_eq!(master.variants.len(), 2);

    let mut source = Source::new(url);
    source.preference.variant = master.variants[0].choice();
    source.rules = TrackRules::parse(None, Some("lang=en|ja,duration>=1"), None, None).unwrap();
    let probed = engine().probe(&source).await.unwrap();
    let selected = probed.master.expect("应返回选轨结果").selected;
    assert_eq!(selected.variant.index, 0);
    assert_eq!(selected.audio.len(), 1);
    assert_eq!(selected.audio[0].language.as_deref(), Some("en"));

    // 同一纯音频 DASH 选出多条音轨且含 duration 规则时，中断后按记录续传仍须核对所有已选音轨的时长
    use hs_m3u8_core::{JobRequest, MergedFile, OutputOptions, Target, remux::Container};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    let dir = test_dir("audio_only_dash_multi_duration_resume");
    let out = dir.join("multi.mkv");
    let mut resume_source = Source::new(server.url("audio.mpd"));
    resume_source.rules =
        TrackRules::parse(None, Some("lang=en|ja,each=best,duration>=1"), None, None).unwrap();
    let gate = server.gate("seg2.m4s");
    let mk_req = || {
        let mut req = JobRequest::new(
            resume_source.clone(),
            OutputOptions::new(Target::File(MergedFile {
                path: out.clone(),
                container: Container::Matroska,
            })),
        );
        req.concurrency = NonZeroUsize::new(1).unwrap();
        req
    };
    let job = engine().start(mk_req()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), gate.arrived.notified())
        .await
        .expect("等待 seg2.m4s 门控超时");
    job.control().cancel();
    server.ungate("seg2.m4s");
    assert!(matches!(job.wait().await, Err(Error::Cancelled)));

    let output = engine().start(mk_req()).unwrap().wait().await.unwrap();
    let merged = output.merged.expect("续传后应合并双音轨 MKV");
    assert_eq!(merged.report.streams.len(), 2);
    server.stop().await;
}
