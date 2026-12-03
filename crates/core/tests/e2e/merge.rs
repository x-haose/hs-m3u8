//! 合并完整文件的异步入口：结果与直接用 remux 合并逐字节相同（MP4 输出；Matroska 每次写随机的 UID），令牌取消后以
//! 取消结束。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hs_m3u8_core::remux::{Container, FileInput, Streams, WriteProgress};
use hs_m3u8_core::{CancellationToken, Clip, Error};
use hs_m3u8_remux::Control;

use crate::{fixtures, test_dir};

fn inputs() -> Vec<FileInput> {
    let files = fixtures().join("files");
    vec![
        FileInput {
            path: files.join("video_vp9.webm"),
            streams: Streams::Video,
        },
        FileInput {
            path: files.join("audio_opus.webm"),
            streams: Streams::Audio,
        },
    ]
}

#[tokio::test]
async fn merges_like_remux_and_stops_when_cancelled() {
    let dir = test_dir("merge_files");
    let expected = dir.join("expected.mp4");
    hs_m3u8_remux::merge_files(&inputs(), &expected, Container::Mp4, &Control::default()).unwrap();

    let output = dir.join("out.mp4");
    let written = Arc::new(AtomicU64::new(0));
    let counted = written.clone();
    let progress = WriteProgress::new(move |bytes| {
        counted.fetch_add(bytes, Ordering::Relaxed);
    });
    let report = hs_m3u8_core::merge_files(
        inputs(),
        output.clone(),
        Container::Mp4,
        None,
        CancellationToken::new(),
        progress,
    )
    .await
    .unwrap();
    assert_eq!(report.streams.len(), 2);
    assert_eq!(
        std::fs::read(&output).unwrap(),
        std::fs::read(&expected).unwrap()
    );
    let total: u64 = inputs()
        .iter()
        .map(|i| std::fs::metadata(&i.path).unwrap().len())
        .sum();
    assert_eq!(written.load(Ordering::Relaxed), total);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = hs_m3u8_core::merge_files(
        inputs(),
        dir.join("cancelled.mp4"),
        Container::Mp4,
        None,
        cancel,
        WriteProgress::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err:?}");
}

/// 只要一段：与 HLS 的相同规则，终点不晚于起点与起点在内容之外各有自己的错误。
#[tokio::test]
async fn only_a_clip_is_merged() {
    let dir = test_dir("merge_clip");
    let merge = async |start: u64, end: Option<u64>| {
        hs_m3u8_core::merge_files(
            inputs(),
            dir.join("out.mp4"),
            Container::Mp4,
            Some(Clip {
                start: Duration::from_millis(start),
                end: end.map(Duration::from_millis),
            }),
            CancellationToken::new(),
            WriteProgress::default(),
        )
        .await
    };
    let report = merge(500, Some(1000)).await.unwrap();
    let clip = report.clip.unwrap();
    assert!(clip.start <= Duration::from_millis(550), "{clip:?}");
    assert!(clip.end.unwrap() < Duration::from_millis(1300), "{clip:?}");
    let err = merge(60_000, None).await.unwrap_err();
    assert!(matches!(err, Error::ClipBeyondEnd { .. }), "{err:?}");
    let err = merge(1000, Some(1000)).await.unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
}
