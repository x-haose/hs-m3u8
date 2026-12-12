use super::*;
use hs_m3u8_core::hls::Renditions;
use std::fs;

#[tokio::test]
async fn local_manifests_use_the_same_tracks_as_http() {
    for (name, counts) in [
        ("list.m3u8", vec![300, 564]),
        ("multi.m3u8", vec![300, 564, 564]),
        ("dash/test.mpd", vec![300, 564, 564]),
    ] {
        let dir = test_dir("local_tracks");
        let url = Url::from_file_path(fixtures().join("benchmark").join(name)).unwrap();
        let mut job = request(url, &dir);
        job.source.preference.audio = Renditions::All;
        let engine = engine();
        assert!(matches!(
            engine.probe(&job.source).await,
            Err(Error::InvalidInput(_))
        ));
        let probe = engine.probe_local(&job.source, None).await.unwrap();
        assert!(!probe.live);
        let output = engine.start_local(job, None).unwrap().wait().await.unwrap();
        let report = output.merged.unwrap().report;
        assert_eq!(
            report.streams.iter().map(|s| s.packets).collect::<Vec<_>>(),
            counts
        );
        assert!(report.unused.is_empty());
        assert!(output.missed.is_empty());
    }
}

#[tokio::test]
async fn local_range_and_directory_boundary() {
    let dir = test_dir("local_range");
    let root = dir.join("清 单");
    fs::create_dir(&root).unwrap();
    let path = root.join("input.m3u8");
    let bytes = fixture("benchmark/seg0.ts");
    let data = [b"skip".as_slice(), &bytes, b"trailer"].concat();
    fs::write(root.join("part.ts"), &data).unwrap();
    fs::write(dir.join("outside.ts"), data).unwrap();
    let job = request(Url::from_file_path(&path).unwrap(), &dir);
    let manifest = |name: &str, n: usize| {
        fs::write(&path,format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n#EXT-X-BYTERANGE:{n}@4\n{name}\n#EXT-X-ENDLIST\n")).unwrap();
    };
    for (name, n) in [("../outside.ts", bytes.len()), ("part.ts", bytes.len() + 8)] {
        manifest(name, n);
        let err = engine()
            .start_local(job.clone(), None)
            .unwrap()
            .wait()
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Segment { .. }), "{err}");
        assert!(!dir.join("out.mp4").exists());
    }
    manifest("part.ts", bytes.len());
    let output = engine()
        .start_local(job, None)
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.bytes, bytes.len() as u64);
}
