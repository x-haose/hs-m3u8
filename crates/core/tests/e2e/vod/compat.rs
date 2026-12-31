//! 真实流媒体兼容性：图片伪装头包裹的 TS 分片（含断点续传核对），以及点播中混入短异构贴片广告组时的自动剔除与防误删边界。

use hs_m3u8_core::{Error, MergeUnsupported, MissReason, Unsupported};
use hs_m3u8_remux::DiscontinuityGroup;

use super::{TS_A, expected_ts_a};
use crate::server::Server;
use crate::{all, assert_output, engine, expected, fixture, request, run, test_dir, track};

/// 在合法 TS 数据前拼接指定长度的 Windows BMP 伪装头（首两字节为 `BM`）。
fn wrap_with_bmp_header(header_len: usize, ts: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; header_len];
    out[0] = b'B';
    out[1] = b'M';
    let total_len = (header_len + ts.len()) as u32;
    out[2..6].copy_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(ts);
    out
}

/// 分片前带有 848 字节 BMP 伪装头时：下载自动剥离伪装头并以纯 TS 落盘；中断后触发续传内容核对时同样剥离再比对，
/// 最终合并出的 MP4 与未加壳原片逐字节相同。
#[tokio::test(flavor = "multi_thread")]
async fn camouflaged_bmp_ts_downloads_and_resumes_cleanly() {
    let dir = test_dir("camo_bmp_ts_resume");
    let server = Server::start().await;
    let raw0 = fixture("ts_a/seg0.ts");
    let raw1 = fixture("ts_a/seg1.ts");
    server.put("seg0.ts", wrap_with_bmp_header(848, &raw0));
    server.put(
        "index.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n",
    );

    // 首轮缺 seg1.ts 失败，但 seg0.ts 应已完成剥离并落盘为纯 TS 长度
    let req = request(server.url("index.m3u8"), &dir);
    assert!(run(req.clone()).await.is_err());
    let seg_files: Vec<_> = std::fs::read_dir(dir.join("out.hsdl/tracks/0"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "seg"))
        .collect();
    assert_eq!(seg_files.len(), 1);
    assert_eq!(
        std::fs::metadata(&seg_files[0]).unwrap().len(),
        raw0.len() as u64
    );

    // 补齐 seg1.ts（同样带伪装头）并换查询串触发 recheck 内容核对，应无误续传并产出与原片完全一致的 MP4
    server.put("seg1.ts", wrap_with_bmp_header(848, &raw1));
    let mut resume_url = server.url("index.m3u8");
    resume_url.set_query(Some("token=retry2"));
    let output = run(request(resume_url, &dir)).await.unwrap();
    assert_output(&output, &expected_ts_a(&dir));
    assert_eq!(server.hits("seg0.ts"), 2);
    assert_eq!(server.hits("seg1.ts"), 2);
    let _ = TS_A;
}

/// 播放列表中夹杂 2 段短异构贴片广告组（320x180，各 1 片 1s，共占 20%），其余 2 组为占 80% 时长的 160x90 主正片：
/// 自动剔除短广告组，将剔除分片记入 missed(Unmergeable)，刷新进度总数与点播清单，合并输出与纯正片逐字节一致的 MP4。
#[tokio::test(flavor = "multi_thread")]
async fn short_heterogeneous_ad_groups_are_dropped_and_dominant_feature_merges() {
    let dir = test_dir("vod_drop_short_ad_groups");
    let server = Server::start().await;
    let ad = fixture("ts_a/seg0.ts"); // 320x180

    server.put("ad0.ts", ad.clone());
    server.put("ad1.ts", ad);
    for g in 0..2 {
        for i in 0..4 {
            server.put(
                &format!("f{g}_{i}.ts"),
                fixture(&format!("ts_long/seg{i}.ts")), // 160x90，4 片时间戳连续递增
            );
        }
    }

    // 组 0：1s 广告；组 1：4s 正片；组 2：1s 广告；组 3：4s 正片
    let playlist = "\
#EXTM3U
#EXT-X-TARGETDURATION:2
#EXTINF:1.0,
ad0.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
f0_0.ts
#EXTINF:1.0,
f0_1.ts
#EXTINF:1.0,
f0_2.ts
#EXTINF:1.0,
f0_3.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
ad1.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
f1_0.ts
#EXTINF:1.0,
f1_1.ts
#EXTINF:1.0,
f1_2.ts
#EXTINF:1.0,
f1_3.ts
#EXT-X-ENDLIST
";
    server.put("index.m3u8", playlist);

    let job = engine()
        .start(request(server.url("index.m3u8"), &dir))
        .unwrap();
    let control = job.control();
    let progress = control.progress();
    let output = job.wait().await.unwrap();

    // 合并产物与仅含两组正片（4 片 + 4 片）的期望结果逐字节一致
    let group_feat = || DiscontinuityGroup {
        tracks: vec![track(
            "ts_long",
            None,
            &["seg0.ts", "seg1.ts", "seg2.ts", "seg3.ts"],
        )],
    };
    let want = expected(&dir, &[all()], &[group_feat(), group_feat()]);
    assert_output(&output, &want);

    // 2 片广告应记入 missed，原因为 Unmergeable
    assert_eq!(output.missed.len(), 2);
    assert!(
        output
            .missed
            .iter()
            .all(|m| matches!(m.reason, MissReason::Unmergeable)),
        "{:?}",
        output.missed
    );

    // 进度计数与点播清单均只包含 8 片主正片，且广告首片之外未多下其他广告分片
    let snap = progress.borrow().clone();
    assert_eq!(snap.segments.total, 8);
    assert_eq!(snap.segments.done, 8);
    let manifest = control.vod_manifest().expect("点播清单应已就绪");
    assert_eq!(manifest.tracks[0].segments.len(), 8);
}

/// 两组分辨率不同且时长各占 50%（非短插播广告）时，绝不静默丢弃任意一组，仍严格报出 `ParamsChanged`。
#[tokio::test(flavor = "multi_thread")]
async fn equal_length_heterogeneous_groups_still_report_params_changed() {
    let dir = test_dir("vod_keep_equal_heterogeneous_error");
    let server = Server::start().await;
    server.put("a0.ts", fixture("ts_long/seg0.ts"));
    server.put("a1.ts", fixture("ts_long/seg1.ts"));
    server.put("b0.ts", fixture("ts_a/seg0.ts"));
    server.put("b1.ts", fixture("ts_a/seg1.ts"));
    server.put(
        "index.m3u8",
        "\
#EXTM3U
#EXT-X-TARGETDURATION:2
#EXTINF:1.0,
a0.ts
#EXTINF:1.0,
a1.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
b0.ts
#EXTINF:1.0,
b1.ts
#EXT-X-ENDLIST
",
    );

    let err = run(request(server.url("index.m3u8"), &dir))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Unsupported(Unsupported::Merge(MergeUnsupported::ParamsChanged { .. }))
        ),
        "{err:?}"
    );
}

/// 异构段落时长超过 35s（如 90s 番剧片头/片尾 OP/ED，即便总正片占比超过 80%）时，绝不当作贴片广告静默删除，
/// 严格报出 `ParamsChanged` 并保留已下分片供用户处理。
#[tokio::test(flavor = "multi_thread")]
async fn long_90s_op_ed_heterogeneous_group_is_never_silently_dropped() {
    let dir = test_dir("vod_preserve_90s_op_ed");
    let server = Server::start().await;
    server.put("op.ts", fixture("ts_a/seg0.ts"));
    for i in 0..4 {
        server.put(
            &format!("main_{i}.ts"),
            fixture(&format!("ts_long/seg{i}.ts")),
        );
    }
    // OP 声明 90s（<= 旧阈值 120s 且 < 20% 总长 690s），正片共 600s
    let playlist = "\
#EXTM3U
#EXT-X-TARGETDURATION:150
#EXTINF:90.0,
op.ts
#EXT-X-DISCONTINUITY
#EXTINF:150.0,
main_0.ts
#EXTINF:150.0,
main_1.ts
#EXTINF:150.0,
main_2.ts
#EXTINF:150.0,
main_3.ts
#EXT-X-ENDLIST
";
    server.put("index.m3u8", playlist);

    let err = run(request(server.url("index.m3u8"), &dir))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Unsupported(Unsupported::Merge(MergeUnsupported::ParamsChanged { .. }))
        ),
        "{err:?}"
    );
}

/// 恰好 188 字节的 `GIF89a` 伪装头（首字节 `'G' == 0x47`，第 188 字节恰好为真 TS 首包 `0x47`）仍能准确剥离并无损合并；
/// 而 `< 376` 字节的纯 GIF 图（如 Nginx 43 字节 `empty_gif`）绝不被误认作裸 TS 落盘。
#[tokio::test(flavor = "multi_thread")]
async fn gif_188_camouflaged_ts_strips_cleanly_while_tiny_empty_gif_is_rejected() {
    let dir = test_dir("camo_gif_188_and_empty_gif");
    let server = Server::start().await;
    let mut gif_188 = vec![0u8; 188];
    gif_188[..6].copy_from_slice(b"GIF89a");

    let wrap_gif = |ts: &[u8]| [gif_188.as_slice(), ts].concat();
    server.put("seg0.ts", wrap_gif(&fixture("ts_a/seg0.ts")));
    server.put("seg1.ts", wrap_gif(&fixture("ts_a/seg1.ts")));
    server.put(
        "ok.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nseg0.ts\n#EXTINF:1,\nseg1.ts\n#EXT-X-ENDLIST\n",
    );
    let output = run(request(server.url("ok.m3u8"), &dir)).await.unwrap();
    assert_output(&output, &expected_ts_a(&dir));

    let bad_dir = test_dir("camo_reject_43b_empty_gif");
    let mut empty_gif = vec![0u8; 43];
    empty_gif[..6].copy_from_slice(b"GIF89a");
    server.put("empty.ts", empty_gif);
    server.put(
        "bad.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nempty.ts\n#EXT-X-ENDLIST\n",
    );
    let err = run(request(server.url("bad.m3u8"), &bad_dir))
        .await
        .unwrap_err();
    let err_text = err.to_string();
    assert!(
        err_text.contains("47 49 46 38 39 61"),
        "43 字节 GIF 须作为未识别分片拒绝，实际错误：{err:?}"
    );
}

/// 当后续大组首片无关键帧（`NoKeyframe`，`judgeable` 返回 `Ok(None)`）无法仅凭首片判定兼容性时，
/// 严禁将其误归入组 0 贴片广告类并误删组 1 正片片头，而应中止删组并在最终合并核验时报出 `ParamsChanged`。
#[tokio::test(flavor = "multi_thread")]
async fn unjudgeable_no_keyframe_head_group_never_deletes_feature_intro() {
    let dir = test_dir("vod_unjudgeable_head_group_no_delete");
    let server = Server::start().await;
    // 组 0：10s 320x180 广告；组 1：30s 160x90 正片片头；组 2：300s 160x90 正片主体（首片无关键帧）
    server.put("ad.ts", fixture("ts_a/seg0.ts"));
    server.put("intro.ts", fixture("ts_long_gop/seg0.ts"));
    server.put("body_no_kf.ts", fixture("ts_long_gop/seg1.ts"));
    server.put("body_kf.ts", fixture("ts_long_gop/seg0.ts"));
    server.put(
        "index.m3u8",
        "\
#EXTM3U
#EXT-X-TARGETDURATION:150
#EXTINF:10.0,
ad.ts
#EXT-X-DISCONTINUITY
#EXTINF:30.0,
intro.ts
#EXT-X-DISCONTINUITY
#EXTINF:150.0,
body_no_kf.ts
#EXTINF:150.0,
body_kf.ts
#EXT-X-ENDLIST
",
    );

    let err = run(request(server.url("index.m3u8"), &dir))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Unsupported(Unsupported::Merge(
                MergeUnsupported::ParamsChanged { .. } | MergeUnsupported::LayoutChanged { .. }
            ))
        ),
        "{err:?}"
    );
    // 组 1 正片片头必须被完整下载而非被当作广告跳过
    assert_eq!(server.hits("intro.ts"), 1);
}
