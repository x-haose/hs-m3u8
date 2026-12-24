//! 同一组文件、同一故障分别交给 Rust 入口与独立进程。按音视频包数、裁切点和错误位置核对。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{StatusCode, Uri};
use hs_m3u8_core as h;
use serde_json::Value;

fn samples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media/benchmark")
}

async fn serve(sample: &str) -> (h::Url, tokio::task::JoinHandle<()>) {
    let mut entries = HashMap::new();
    for dir in [samples(), samples().join("dash")] {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let name = path
                    .strip_prefix(samples())
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                entries.insert(name, fs::read(path).unwrap());
            }
        }
    }
    let third = &entries["seg2.ts"];
    let fault = match sample {
        "short" => Some(third[..53029].to_vec()),
        "aligned" => Some(third[..53016].to_vec()),
        "html" => Some(b"<html>login expired</html>".to_vec()),
        _ => None,
    };
    let first = Arc::new(Mutex::new(fault));
    let entries = Arc::new(entries);
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let name = uri.path().trim_start_matches('/');
        let body = if name == "seg2.ts" {
            first.lock().unwrap().take()
        } else {
            None
        };
        let response = body
            .or_else(|| entries.get(name).cloned())
            .ok_or(StatusCode::NOT_FOUND);
        async move { response }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manifest = match sample {
        "dual" => "multi.m3u8",
        "dash" => "dash/test.mpd",
        _ => "list.m3u8",
    };
    let url = format!("http://{}/{manifest}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, serving)
}

async fn rust(sample: &str, path: PathBuf) -> Result<h::Output, h::Error> {
    let (url, server) = serve(sample).await;
    let mut source = h::Source::new(url);
    source.http.proxy = h::Proxy::Direct;
    source.http.retry.attempts = 2.try_into().unwrap();
    source.http.retry.base_delay = Duration::ZERO;
    source.preference.audio = h::hls::Renditions::All;
    let target = h::Target::File(h::MergedFile {
        path,
        container: h::remux::Container::Matroska,
    });
    let mut req = h::JobRequest::new(source, h::OutputOptions::new(target));
    if sample == "clip" {
        req.clip = Some(h::Clip {
            start: Duration::from_secs(3),
            end: Some(Duration::from_secs(7)),
        });
    }
    let result = h::Engine::new(h::Engine::DEFAULT_MAX_REQUESTS)
        .start(req)
        .unwrap()
        .wait()
        .await;
    server.abort();
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_as_core() {
    for sample in ["normal", "dash", "dual", "clip", "short", "aligned", "html"] {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("cli")
            .join(sample);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        let reference = rust(sample, dir.join("rust.mkv")).await;
        let (url, server) = serve(sample).await;
        let path = dir.join("cli.mkv");
        let mut command = Command::new(env!("CARGO_BIN_EXE_hs-m3u8"));
        command
            .args([
                "--json",
                "download",
                url.as_str(),
                "--audio",
                "all",
                "--attempts",
                "2",
                "--retry-delay",
                "0",
                "--proxy",
                "direct",
                "-o",
            ])
            .arg(&path);
        if sample == "clip" {
            command.args(["--clip", "3:7"]);
        }
        let output = command.output().unwrap();
        server.abort();
        let events: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let (last, progress) = events.split_last().unwrap();
        assert!(progress.iter().all(|e| e["type"] == "progress"));
        if sample == "html" {
            let Err(h::Error::Segment {
                track,
                sequence,
                cause,
                ..
            }) = reference
            else {
                panic!("{reference:?}")
            };
            assert!(matches!(*cause, h::Error::Integrity { .. }));
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(last["kind"], "integrity");
            assert_eq!(last["track"], track);
            assert_eq!(last["sequence"], sequence);
            assert!(!path.exists());
            continue;
        }
        assert!(output.status.success(), "{sample}: {last}");
        let reference = reference.unwrap();
        let report = reference.merged.unwrap().report;
        assert_eq!(last["type"], "result");
        assert_eq!(last["segments"], reference.segments);
        assert_eq!(last["bytes"], reference.bytes);
        assert!(last["missed"].as_array().unwrap().is_empty());
        let merged = &last["merged"];
        assert_eq!(
            merged["unused"].as_array().unwrap().len(),
            report.unused.len()
        );
        let streams = merged["streams"].as_array().unwrap();
        assert_eq!(streams.len(), report.streams.len());
        for (stream, s) in streams.iter().zip(&report.streams) {
            assert_eq!(stream["packets"], s.packets);
            assert_eq!(stream["codec"], s.shape.codec());
        }
        if let Some(c) = report.clip {
            assert_eq!(merged["clip"]["start"], c.start.as_secs_f64());
            assert_eq!(merged["clip"]["end"], c.end.unwrap().as_secs_f64());
        } else {
            assert!(merged["clip"].is_null());
        }
    }
}
