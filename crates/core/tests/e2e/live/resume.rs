//! 中断后续录：接着原会话或另起会话、补录、缺失的原因、跨会话的时长上限、选轨与来源的核对。

use std::time::Duration;

use hs_m3u8_core::hls::{RenditionChoice, Renditions, VariantChoice};
use hs_m3u8_core::{
    Error, JobType, LiveEnd, LiveOptions, LiveReport, MergeUnsupported, MissReason, Stage, Target,
    Unsupported, Url, WorkDirProblem,
};
use hs_m3u8_remux::{DiscontinuityGroup, Origin, StreamKind};

use super::{
    STALL, expected_split_long, interrupt, live_request, missed, outcome, playlist, playlist_in,
    put_long, put_split_master, report,
};
use crate::server::Server;
use crate::{
    all, assert_output, engine, expected, expected_long, fixture, mp4_target, run, test_dir, track,
};

/// 中断期间窗口滑过了已录的部分（与之前没有重叠）：另起一个会话，与之前的首尾相接。
/// 中断期间直播已结束（播放列表出现 ENDLIST），仍按直播收尾。
#[tokio::test(flavor = "multi_thread")]
async fn disjoint_window_starts_a_new_session() {
    let dir = test_dir("resume_new_session");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[2, 3], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[2, 2]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 2, vec![]));
}

/// 续录另起的会话换了分辨率（之前录的 160x90，之后 320x180）：录制中以合并时的第 0 组（之前运行录的）为准核对，进度
/// 里报出 ParamsChanged，组号与合并时的相同；录完合并 MP4 时以同一个原因失败。
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_is_checked_against_the_group_recorded_before() {
    let dir = test_dir("resume_mp4_check");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("seg2.ts", fixture("ts_a/seg0.ts"));
    server.put("seg3.ts", fixture("ts_a/seg1.ts"));
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[2, 3], false));
    let job = engine().start(req).unwrap();
    let mut progress = job.control().progress();
    let reason = tokio::time::timeout(
        Duration::from_secs(10),
        progress.wait_for(|p| p.merge_unsupported.is_some()),
    )
    .await
    .expect("录到新会话的第一组就应在进度里报出")
    .unwrap()
    .merge_unsupported
    .clone();
    server.put("live.m3u8", playlist(&[2, 3], true));
    let failed = job.wait().await;

    let changed = |reason: &MergeUnsupported| {
        matches!(
            reason,
            MergeUnsupported::ParamsChanged {
                at: Origin::Track { group: 1, track: 0 },
                kind: StreamKind::Video,
                ..
            }
        )
    };
    assert!(reason.as_ref().is_some_and(changed), "{reason:?}");
    assert!(
        matches!(&failed, Err(Error::Unsupported(Unsupported::Merge(reason))) if changed(reason)),
        "{failed:?}"
    );
}

/// 之前的运行录下的两组分辨率不同（160x90 与 320x180）：续录另起会话后，开始时在后台核对目录里已录齐的组，进度里
/// 照样报出 ParamsChanged（组号为合并时的）。
#[tokio::test(flavor = "multi_thread")]
async fn problems_recorded_before_are_reported_again_when_resuming() {
    let dir = test_dir("resume_known_problem");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("b0.ts", fixture("ts_a/seg0.ts"));
    server.put(
        "live.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:0.1\n#EXTINF:1,\nseg0.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\nb0.ts\n",
    );
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    let changed = |reason: &Option<MergeUnsupported>| {
        matches!(
            reason,
            Some(MergeUnsupported::ParamsChanged {
                at: Origin::Track { group: 1, track: 0 },
                kind: StreamKind::Video,
                ..
            })
        )
    };
    let job = engine().start(req.clone()).unwrap();
    let mut progress = job.control().progress();
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        progress.wait_for(|p| p.merge_unsupported.is_some()),
    )
    .await
    .expect("第一次运行应在进度里报出")
    .unwrap()
    .merge_unsupported
    .clone();
    assert!(changed(&first), "{first:?}");
    job.control().cancel();
    assert!(matches!(job.wait().await, Err(Error::Cancelled)));

    // 窗口已换成后两片，与之前录的没有重叠：另起会话
    let window = "#EXTM3U\n#EXT-X-TARGETDURATION:0.1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1,\nseg2.ts\n#EXTINF:1,\nseg3.ts\n";
    server.put("live.m3u8", window);
    let job = engine().start(req).unwrap();
    let mut progress = job.control().progress();
    let again = tokio::time::timeout(
        Duration::from_secs(10),
        progress.wait_for(|p| p.merge_unsupported.is_some()),
    )
    .await
    .expect("续录开始后应在进度里报出")
    .unwrap()
    .merge_unsupported
    .clone();
    server.put("live.m3u8", format!("{window}#EXT-X-ENDLIST\n"));
    let failed = job.wait().await;
    assert!(changed(&again), "{again:?}");
    assert!(
        matches!(&failed, Err(Error::Unsupported(Unsupported::Merge(reason))) if changed(&Some(reason.clone()))),
        "{failed:?}"
    );
}

/// 窗口仍含已录的分片：接着原会话录，重叠部分不重录，时间线连续成一组。
#[tokio::test(flavor = "multi_thread")]
async fn overlapping_window_continues_the_session() {
    let dir = test_dir("resume_overlap");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[1, 2, 3], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 1, vec![]));
    // 重叠中最新的 seg1 再下载一次，与已存的比对内容
    assert_eq!((server.hits("seg0.ts"), server.hits("seg1.ts")), (1, 2));
}

/// EVENT 型（从头列出全部分片）：续录不把之前录过的再录一遍。
#[tokio::test(flavor = "multi_thread")]
async fn event_playlist_records_each_segment_once() {
    let dir = test_dir("resume_event");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[0, 1, 2, 3], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 1, vec![]));
}

/// 上次中断时没录到的分片还在窗口里：续录补上，成片里没有缺口。
#[tokio::test(flavor = "multi_thread")]
async fn segments_missing_from_the_session_are_refilled() {
    let dir = test_dir("resume_refill");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 3]);
    server.put("live.m3u8", playlist(&[0, 1, 2, 3], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 3 && p.segments.failed == 1).await;

    put_long(&server, "", &[2]);
    server.put("live.m3u8", playlist(&[0, 1, 2, 3], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 1, vec![]));
    assert_eq!(server.hits("seg0.ts"), 1);
}

/// 之前的运行里缺的分片已不在窗口中：报告为原因不明（原因随那次运行一起丢了）。
#[tokio::test(flavor = "multi_thread")]
async fn holes_from_an_earlier_run_are_unknown() {
    let dir = test_dir("resume_holes");
    let server = Server::start().await;
    put_long(&server, "", &[0, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1, 2, 3], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 3 && p.segments.failed == 1).await;

    server.put("live.m3u8", playlist(&[3], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 2, 3], &[3]));
    let missed = vec![missed(1, 1, MissReason::Unknown)];
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 1, missed));
}

/// max_duration 计入之前各会话录到的时长：中断前录了 1 秒，续录只再录 1 秒。
#[tokio::test(flavor = "multi_thread")]
async fn max_duration_counts_earlier_sessions() {
    let dir = test_dir("resume_max");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0], false));
    let mut req = live_request(server.url("live.m3u8"), &dir, STALL);
    req.live = Some(LiveOptions {
        max_duration: Some(Duration::from_secs(2)),
        stall_timeout: STALL,
        ..LiveOptions::default()
    });
    interrupt(&req, |p| p.segments.done == 1).await;

    server.put("live.m3u8", playlist(&[1, 2, 3], false));
    let job = engine().start(req).unwrap();
    let progress = job.control().progress();
    let output = job.wait().await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1], &[1, 1]));
    assert_eq!(
        outcome(&output),
        report(LiveEnd::DurationReached, 2, vec![])
    );
    // 已录时长含之前的会话
    assert_eq!(progress.borrow().duration, Duration::from_secs(2));
    assert_eq!(server.hits("seg2.ts"), 0);
}

/// 中断期间主播放列表多了一个更高的变体：续录按记录找回原来那个变体，不改录新变体。
#[tokio::test(flavor = "multi_thread")]
async fn continue_finds_the_recorded_variant() {
    let dir = test_dir("resume_variant");
    let server = Server::start().await;
    for i in 0..2 {
        server.put(
            &format!("lo/seg{i}.ts"),
            fixture(&format!("ts_long/seg{i}.ts")),
        );
        server.put(
            &format!("hi/seg{i}.ts"),
            fixture(&format!("ts_a/seg{i}.ts")),
        );
    }
    let media = |dir: &str, end: bool| playlist_in(&format!("{dir}/"), &[0, 1], end);
    server.put("lo.m3u8", media("lo", false));
    server.put("hi.m3u8", media("hi", true));
    let lo = "#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=160x90\nlo.m3u8\n";
    server.put("master.m3u8", format!("#EXTM3U\n{lo}"));
    let req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put(
        "master.m3u8",
        format!("#EXTM3U\n{lo}#EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=320x180\nhi.m3u8\n"),
    );
    server.put("lo.m3u8", media("lo", true));
    let output = run(req.clone()).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1], &[2]));
    assert_eq!(server.hits("hi.m3u8"), 0);

    // 记录的变体不在了：明确失败，不改录别的变体
    std::fs::remove_file(&req.output.target.file().unwrap().path).unwrap();
    server.put("master.m3u8", format!("#EXTM3U\n{lo}"));
    server.put("lo.m3u8", media("lo", false));
    interrupt(&req, |p| p.segments.done == 2).await;
    server.put(
        "master.m3u8",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=320x180\nhi.m3u8\n",
    );
    let err = run(req).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::SelectionGone,
                ..
            }
        ),
        "{err}"
    );
}

/// 记录的变体码率变了，重新选轨按这次的偏好选：选出的变体接不上已录的（同名分片内容不同）时报 SourceUnverified；选出的
/// 接得上时续录并改记。
#[tokio::test(flavor = "multi_thread")]
async fn reselecting_continues_only_when_the_window_matches() {
    let dir = test_dir("live_reselect");
    let server = Server::start().await;
    for i in 0..2 {
        server.put(
            &format!("lo/seg{i}.ts"),
            fixture(&format!("ts_long/seg{i}.ts")),
        );
        server.put(
            &format!("hi/seg{i}.ts"),
            fixture(&format!("ts_a/seg{i}.ts")),
        );
    }
    let media = |dir: &str, end: bool| playlist_in(&format!("{dir}/"), &[0, 1], end);
    server.put("lo.m3u8", media("lo", false));
    server.put("hi.m3u8", media("hi", true));
    let master = |name: &str, bandwidth: u32| {
        format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},RESOLUTION=160x90\n{name}.m3u8\n")
    };
    server.put("master.m3u8", master("lo", 1));
    let mut req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;
    req.reselect = true;

    server.put("master.m3u8", master("hi", 2));
    let err = run(req.clone()).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::SourceUnverified,
                ..
            }
        ),
        "{err}"
    );

    server.put("master.m3u8", master("lo", 3));
    server.put("lo.m3u8", media("lo", true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1], &[2]));
}

/// 音频已录满后中断，重新选轨改选另一条音频（分片名不同，没有可核对的重叠）：视频接得上也不能替音频作证，已录满的
/// 音频核对不了即报 SourceUnverified，job.json 不变，不会把两条音频记成同一条。
#[tokio::test(flavor = "multi_thread")]
async fn reselecting_a_full_track_needs_its_own_proof() {
    let dir = test_dir("live_reselect_full");
    let server = Server::start().await;
    put_long(&server, "v/", &[0, 1, 2, 3]);
    put_long(&server, "a/", &[0, 1]);
    for i in 0..2 {
        server.put(
            &format!("f/fr-seg{i}.ts"),
            fixture(&format!("ts_a/seg{i}.ts")),
        );
    }
    server.put(
        "master.m3u8",
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"fr\",LANGUAGE=\"fr\",URI=\"audio_fr.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=320x180,AUDIO=\"aud\"\nvideo.m3u8\n",
    );
    server.put("video.m3u8", playlist_in("v/", &[0], false));
    server.put("audio.m3u8", playlist_in("a/", &[0, 1], false));
    server.put("audio_fr.m3u8", playlist_in("f/fr-", &[0, 1], false));
    let mut req = live_request(server.url("master.m3u8"), &dir, STALL);
    req.live = Some(LiveOptions {
        max_duration: Some(Duration::from_secs(2)),
        stall_timeout: STALL,
        ..LiveOptions::default()
    });
    interrupt(&req, |p| p.segments.done == 3).await;
    let job_json = dir.join("out.hsdl/job.json");
    let recorded = std::fs::read(&job_json).unwrap();

    server.put("video.m3u8", playlist_in("v/", &[0, 1, 2, 3], false));
    req.reselect = true;
    req.source.preference.audio = Renditions::These(vec![RenditionChoice::Language("fr".into())]);
    let err = run(req).await.unwrap_err();

    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::SourceUnverified,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(std::fs::read(&job_json).unwrap(), recorded);
    assert_eq!(server.hits("v/seg1.ts"), 0);
}

/// 来源把记录的稳定 ID 给了另一档（分辨率不同、分片接不上）：续录报 SelectionGone；照说明重新选轨，选出的身份相同而
/// 分辨率不同，不算同一条，按轨核对接不上即报 SourceUnverified，job.json 不变，不把两档录进同一条轨。
#[tokio::test(flavor = "multi_thread")]
async fn a_stable_id_given_to_another_rendition_needs_proof() {
    let dir = test_dir("live_reselect_rendition");
    let server = Server::start().await;
    put_long(&server, "lo/", &[0, 1]);
    for i in 0..2 {
        server.put(
            &format!("hi/hd-seg{i}.ts"),
            fixture(&format!("ts_a/seg{i}.ts")),
        );
    }
    let master = |name: &str, resolution: &str| {
        format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION={resolution},STABLE-VARIANT-ID=\"v\"\n\
             {name}.m3u8\n"
        )
    };
    server.put("master.m3u8", master("lo", "160x90"));
    server.put("lo.m3u8", playlist_in("lo/", &[0, 1], false));
    server.put("hi.m3u8", playlist_in("hi/hd-", &[0, 1], true));
    let mut req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;
    let job_json = dir.join("out.hsdl/job.json");
    let recorded = std::fs::read(&job_json).unwrap();

    server.put("master.m3u8", master("hi", "1280x720"));
    let gone = run(req.clone()).await.unwrap_err();
    assert!(
        matches!(
            gone,
            Error::WorkDir {
                problem: WorkDirProblem::SelectionGone,
                ..
            }
        ),
        "{gone}"
    );
    req.reselect = true;
    let err = run(req).await.unwrap_err();

    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::SourceUnverified,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(std::fs::read(&job_json).unwrap(), recorded);
    assert_eq!(server.hits("hi/hd-seg0.ts"), 0);
}

/// 只是换了偏好的写法，选出的还是记录的那条（身份相同）：不重新选轨报 PreferenceChanged；重新选轨不必核对内容，窗口
/// 已滑过、没有可核对的重叠也照常续录（另起会话），与地址、选轨都没变时相同。
#[tokio::test(flavor = "multi_thread")]
async fn reselecting_the_same_tracks_needs_no_verification() {
    let dir = test_dir("live_reselect_same");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    server.put(
        "master.m3u8",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=160x90\nlive.m3u8\n",
    );
    let mut req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;
    server.put("live.m3u8", playlist(&[2, 3], true));
    req.source.preference.variant = VariantChoice::Index(0);
    let changed = run(req.clone()).await.unwrap_err();
    assert!(
        matches!(
            changed,
            Error::WorkDir {
                problem: WorkDirProblem::PreferenceChanged,
                ..
            }
        ),
        "{changed}"
    );

    req.reselect = true;
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[2, 2]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 2, vec![]));
}

/// 地址只有查询串（令牌）变了：窗口与已录的接得上才续录；接不上时无法确认是同一个直播，明确失败。
#[tokio::test(flavor = "multi_thread")]
async fn new_token_continues_only_when_the_window_overlaps() {
    let dir = test_dir("resume_token");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let with_token = |token: u32| {
        live_request(
            Url::parse(&format!("{}?token={token}", server.url("live.m3u8"))).unwrap(),
            &dir,
            STALL,
        )
    };
    interrupt(&with_token(1), |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[3], false));
    let err = run(with_token(2)).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::SourceUnverified,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(server.hits("seg3.ts"), 0);

    server.put("live.m3u8", playlist(&[1, 2, 3], true));
    let output = run(with_token(3)).await.unwrap();
    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
}

/// 地址的路径变了（路径里的令牌）：同只换查询串，窗口与已录的接得上即续录。
#[tokio::test(flavor = "multi_thread")]
async fn a_new_path_continues_when_the_window_overlaps() {
    let dir = test_dir("live_new_path");
    let server = Server::start().await;
    put_long(&server, "tok1/", &[0, 1]);
    put_long(&server, "tok2/", &[0, 1, 2, 3]);
    server.put("tok1/live.m3u8", playlist(&[0, 1], false));
    interrupt(
        &live_request(server.url("tok1/live.m3u8"), &dir, STALL),
        |p| p.segments.done == 2,
    )
    .await;

    server.put("tok2/live.m3u8", playlist(&[1, 2, 3], true));
    let req = live_request(server.url("tok2/live.m3u8"), &dir, STALL);
    let output = run(req).await.unwrap();
    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
}

/// 目录里是直播录制、中断期间直播结束了，续传的请求却没开启直播：按点播运行，报类型不符，目录保留。
#[tokio::test(flavor = "multi_thread")]
async fn a_live_directory_without_live_options_is_a_kind_mismatch() {
    let dir = test_dir("resume_without_live_options");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put("live.m3u8", playlist(&[0, 1], true));
    let mut vod = req;
    vod.live = None;
    let err = run(vod).await.unwrap_err();

    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::KindMismatch {
                    recorded: JobType::Live,
                    current: JobType::Vod
                },
                ..
            }
        ),
        "{err}"
    );
    assert!(dir.join("out.hsdl/job.json").exists());
}

/// 只合并：不联网（服务已停），把中断前录到的合并成输出，没有录制结束原因；进度给出已录的分片数与时长。
#[tokio::test(flavor = "multi_thread")]
async fn merge_recorded_merges_without_the_network() {
    let dir = test_dir("resume_merge");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1, 2], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 3).await;
    server.stop().await;

    let job = engine().merge_recorded(req.output.clone()).unwrap();
    let progress = job.control().progress();
    let output = job.wait().await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2], &[3]));
    let last = progress.borrow().clone();
    assert_eq!(
        (last.stage, last.segments.done, last.duration),
        (Stage::Done, 3, Duration::from_secs(3))
    );
    let want = LiveReport {
        end: None,
        session_count: 1,
        new_sessions: vec![],
        unrecorded_tails: vec![],
    };
    assert_eq!(outcome(&output), (Some(want), vec![]));
}

/// 任务目录里的分片被改成认不出的内容（下载时都核对过）：合并 MP4 与写本地 HLS 都报任务目录损坏。改的是组里的第二个
/// 分片：本地 HLS 按第一个分片定扩展名，其余的同样要核对。
#[tokio::test(flavor = "multi_thread")]
async fn a_tampered_segment_is_a_corrupt_work_dir_for_every_target() {
    let dir = test_dir("resume_tampered");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;
    let work_dir = req.output.resolved_work_dir().unwrap();
    let segment = std::fs::read_dir(work_dir.join("tracks/0"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "seg"))
        .max()
        .unwrap();
    assert!(
        segment
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("0-fresh-1-")
    );
    std::fs::write(&segment, b"<html>not a segment</html>").unwrap();

    for target in [
        mp4_target(dir.join("tampered.mp4")),
        Target::Hls(dir.join("tampered-hls")),
    ] {
        let mut output = req.output.clone();
        output.target = target.clone();
        output.work_dir = Some(work_dir.clone());
        let failed = engine().merge_recorded(output).unwrap().wait().await;
        assert!(
            matches!(
                &failed,
                Err(Error::WorkDir {
                    problem: WorkDirProblem::Corrupt(_),
                    ..
                })
            ),
            "{target:?}：{failed:?}"
        );
    }
}

/// 只合并时目录里是点播任务：明确报不是直播录制，不当作「没有录到」。
#[tokio::test(flavor = "multi_thread")]
async fn merge_recorded_rejects_a_vod_directory() {
    let dir = test_dir("resume_merge_vod");
    let server = Server::start().await;
    server.put("seg0.ts", fixture("ts_long/seg0.ts"));
    server.put(
        "vod.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n",
    );
    let req = live_request(server.url("vod.m3u8"), &dir, STALL);
    assert!(run(req.clone()).await.is_err());

    let err = engine()
        .merge_recorded(req.output)
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::NotLiveRecording,
                ..
            }
        ),
        "{err}"
    );
}

/// 来源是主播放列表时，选轨偏好变了即是另一个任务：有已录内容时拒绝，不混进同一个目录。来源是媒体播放列表时偏好不
/// 起作用，变了照常续录。
#[tokio::test(flavor = "multi_thread")]
async fn changed_preference_is_rejected_for_master_playlists_only() {
    let dir = test_dir("resume_preference");
    let server = Server::start().await;
    put_split_master(&server);
    put_long(&server, "v/", &[0, 1]);
    put_long(&server, "a/", &[0, 1]);
    server.put("video.m3u8", playlist_in("v/", &[0, 1], false));
    server.put("audio.m3u8", playlist_in("a/", &[0, 1], false));
    let req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 4).await;

    let mut other = req;
    other.source.preference.audio = Renditions::These(vec![RenditionChoice::Language("en".into())]);
    let err = run(other).await.unwrap_err();
    assert!(
        matches!(
            err,
            Error::WorkDir {
                problem: WorkDirProblem::PreferenceChanged,
                ..
            }
        ),
        "{err}"
    );

    let media_dir = test_dir("resume_preference_media");
    put_long(&server, "", &[0, 1]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &media_dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;
    server.put("live.m3u8", playlist(&[0, 1], true));
    let mut other = req;
    other.source.preference.audio = Renditions::These(vec![RenditionChoice::Language("en".into())]);
    let output = run(other).await.unwrap();
    assert_output(&output, &expected_long(&media_dir, &[0, 1], &[2]));
}

/// 中断期间编码器重启，序号与文件名都从 0 重来、内容换了：与已录的「同序号、同文件名」，但重新下载核对内容不同，
/// 另起会话录新内容，不跳过、也不混进旧的组。
#[tokio::test(flavor = "multi_thread")]
async fn encoder_restart_with_reused_names_starts_a_new_session() {
    let dir = test_dir("resume_restart");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1, 2, 3], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 4).await;

    // 重启后的新节目：seg0、seg1 是另两段内容
    server.put("seg0.ts", fixture("ts_long/seg2.ts"));
    server.put("seg1.ts", fixture("ts_long/seg3.ts"));
    server.put("live.m3u8", playlist(&[0, 1], true));
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3, 2, 3], &[4, 2]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 2, vec![]));
}

/// 视频与独立音频：第二次运行视频接得上、音频接不上，另起会话、视频跳过已录的序号；第三次运行两轨都接得上会话 1，
/// 补录只补会话 1 起点之后的缺口，不把第二次跳过的序号当成没录完再录一遍。
#[tokio::test(flavor = "multi_thread")]
async fn skipped_segments_are_not_refilled_later() {
    let dir = test_dir("resume_after_then_continue");
    let server = Server::start().await;
    put_split_master(&server);
    put_long(&server, "v/", &[0, 1, 2, 3]);
    put_long(&server, "a/", &[0]);
    // 运行 1：窗口 [0,1]，音频 seg1 取不到
    server.put("video.m3u8", playlist_in("v/", &[0, 1], false));
    server.put("audio.m3u8", playlist_in("a/", &[0, 1], false));
    let req = live_request(server.url("master.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 3 && p.segments.failed == 1).await;

    // 运行 2：窗口 [1,2]；视频与会话 0 重叠，音频没有 → 会话 1，视频只录 2，音频录 1、2
    put_long(&server, "a/", &[1, 2, 3]);
    server.put("video.m3u8", playlist_in("v/", &[1, 2], false));
    server.put("audio.m3u8", playlist_in("a/", &[1, 2], false));
    interrupt(&req, |p| p.segments.done == 6).await;

    // 运行 3：窗口 [1,2,3] 并结束；两轨都接得上会话 1
    server.put("video.m3u8", playlist_in("v/", &[1, 2, 3], true));
    server.put("audio.m3u8", playlist_in("a/", &[1, 2, 3], true));
    let output = run(req).await.unwrap();

    let want = expected_split_long(&dir, &[(&[0, 1], &[0]), (&[2, 3], &[1, 2, 3])]);
    assert_output(&output, &want);
    assert_eq!(output.segments, 8);
}

/// 续录时第一份播放列表恰好没有分片（服务器正在重写）：等到有分片的再判定，不另起会话重录。
#[tokio::test(flavor = "multi_thread")]
async fn empty_first_playlist_does_not_decide_the_session() {
    let dir = test_dir("resume_empty_first");
    let server = Server::start().await;
    put_long(&server, "", &[0, 1, 2, 3]);
    server.put("live.m3u8", playlist(&[0, 1], false));
    let req = live_request(server.url("live.m3u8"), &dir, STALL);
    interrupt(&req, |p| p.segments.done == 2).await;

    server.put_sequence(
        "live.m3u8",
        vec![playlist(&[], false), playlist(&[1, 2, 3], true)],
    );
    let output = run(req).await.unwrap();

    assert_output(&output, &expected_long(&dir, &[0, 1, 2, 3], &[4]));
    assert_eq!(outcome(&output), report(LiveEnd::EndList, 1, vec![]));
}

/// 上次只落盘了 init 段、一个分片都没录到：换了令牌照常录，不要求「接得上」。
#[tokio::test(flavor = "multi_thread")]
async fn init_only_directory_accepts_a_new_token() {
    let dir = test_dir("resume_init_only");
    let server = Server::start().await;
    for name in ["init.mp4", "seg0.m4s", "seg1.m4s"] {
        server.put(
            &format!("video/{name}"),
            fixture(&format!("fmp4_a/video/{name}")),
        );
    }
    let media = |end: bool| {
        let mut text = String::from(
            "#EXTM3U\n#EXT-X-TARGETDURATION:0.1\n#EXT-X-MAP:URI=\"video/init.mp4\"\n\
             #EXTINF:1,\nvideo/seg0.m4s\n#EXTINF:1,\nvideo/seg1.m4s\n",
        );
        if end {
            text += "#EXT-X-ENDLIST\n";
        }
        text
    };
    server.put("live.m3u8", media(false));
    let with_token = |token: u32| {
        live_request(
            Url::parse(&format!("{}?token={token}", server.url("live.m3u8"))).unwrap(),
            &dir,
            STALL,
        )
    };
    let gate = server.gate("video/seg0.m4s");
    let job = engine().start(with_token(1)).unwrap();
    // init 段先于分片落盘；分片的请求到达时 init 段已在目录里
    gate.arrived.notified().await;
    job.control().cancel();
    assert!(matches!(job.wait().await, Err(Error::Cancelled)));
    server.ungate("video/seg0.m4s");

    server.put("live.m3u8", media(true));
    let output = run(with_token(2)).await.unwrap();

    let tracks = vec![track(
        "fmp4_a/video",
        Some("init.mp4"),
        &["seg0.m4s", "seg1.m4s"],
    )];
    let want = expected(&dir, &[all()], &[DiscontinuityGroup { tracks }]);
    assert_output(&output, &want);
}
