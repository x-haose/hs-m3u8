//! core 的端到端测试：测试内起本地 HTTP 服务提供 HLS（分片取自 tests/fixtures/media），跑完整任务。
//! 输出与直接用 remux 合并同一批样本文件的结果逐字节比较，解密、顺序或分组的任何错误都会暴露。

mod call;
mod dash;
mod discard;
mod file;
mod http;
mod live;
mod local;
mod merge;
mod output;
mod rules;
mod samples;
mod server;
mod speed;
mod supplement;
mod vod;

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeEncrypt, KeyIvInit};
use hs_m3u8_core::{
    Engine, Error, JobRequest, MergedFile, Output, OutputOptions, RetryPolicy, Source, Target, Url,
};
use hs_m3u8_remux::{
    Container, Control, DiscontinuityGroup, Label, Segment, Streams, SubtitleMode, Track,
    TrackSegments,
};
use tokio::io::{AsyncRead, AsyncReadExt};

/// 读完一个 HTTP 请求的请求头（读到空行为止，请求体可能一同读到），返回读到的字节；连接在此之前关闭或出错时返回 None。
async fn read_request_head(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    Some(head)
}

// ---------- 样本 ----------

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/media")
}

/// AES-128-CBC 加密，PKCS#7 填充（HLS 的 METHOD=AES-128）。
fn encrypt(plain: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let mut buf = plain.to_vec();
    buf.resize(plain.len() + 16, 0);
    let len = cbc::Encryptor::<aes::Aes128>::new(key.into(), iv.into())
        .encrypt_padded::<Pkcs7>(&mut buf, plain.len())
        .unwrap()
        .len();
    buf.truncate(len);
    buf
}

/// 写进 EXT-X-KEY 的 IV 属性用的十六进制，不带 `0x`。
fn hex(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(fixtures().join(path)).unwrap()
}

/// 样本目录中的一条轨：`init` 为 init 段文件名，`segments` 为分片文件名。用于算期望输出：输出只取决于分片的内容，声明的
/// 时长取 0（不核对时间戳推进）。
fn track(dir: &str, init: Option<&str>, segments: &[&str]) -> TrackSegments {
    let dir = fixtures().join(dir);
    TrackSegments {
        init: init.map(|i| dir.join(i)),
        segments: segments
            .iter()
            .map(|s| Segment {
                path: dir.join(s),
                duration_us: 0,
            })
            .collect(),
        gaps: Vec::new(),
    }
}

/// 直接合并样本文件得到的期望输出（MP4）。
fn expected(dir: &Path, tracks: &[Track], groups: &[DiscontinuityGroup]) -> Vec<u8> {
    let path = dir.join("expected.mp4");
    hs_m3u8_remux::remux(
        tracks,
        groups,
        &path,
        Container::Mp4,
        SubtitleMode::Embed,
        &Control::default(),
    )
    .unwrap();
    std::fs::read(path).unwrap()
}

/// 来源本身是媒体播放列表时的唯一一条轨：全取，不带标注。
fn all() -> Track {
    Track {
        streams: Streams::All,
        label: Label::default(),
    }
}

/// 音视频分离时的视频轨（所选变体），不带标注。
fn video() -> Track {
    Track {
        streams: Streams::Video,
        label: Label::default(),
    }
}

/// 独立的音频轨，标注为来源写的 NAME、LANGUAGE 与 DEFAULT。
fn audio(name: &str, language: Option<&str>, default: bool) -> Track {
    Track {
        streams: Streams::Audio,
        label: Label {
            language: language.map(str::to_owned),
            name: Some(name.to_owned()),
            default,
            forced: false,
        },
    }
}

/// 输出为 MP4 文件 `path`。
fn mp4_target(path: impl Into<PathBuf>) -> Target {
    Target::File(MergedFile {
        path: path.into(),
        container: Container::Mp4,
    })
}

/// MP4 文件 `mp4` 与本地 HLS 目录 `hls` 都要。
fn both_targets(mp4: impl Into<PathBuf>, hls: impl Into<PathBuf>) -> Target {
    Target::Both {
        file: MergedFile {
            path: mp4.into(),
            container: Container::Mp4,
        },
        hls: hls.into(),
    }
}

/// ts_long 中的分片 `indices` 按 `groups` 切成不连续段组直接合并的期望输出；`groups` 为各组的分片数。
fn expected_long(dir: &Path, indices: &[u64], groups: &[usize]) -> Vec<u8> {
    let names: Vec<String> = indices.iter().map(|i| format!("seg{i}.ts")).collect();
    let mut rest: &[String] = &names;
    let groups: Vec<DiscontinuityGroup> = groups
        .iter()
        .map(|&n| {
            let (group, tail) = rest.split_at(n);
            rest = tail;
            let group: Vec<&str> = group.iter().map(String::as_str).collect();
            DiscontinuityGroup {
                tracks: vec![track("ts_long", None, &group)],
            }
        })
        .collect();
    assert!(rest.is_empty(), "groups 之和应等于分片数");
    expected(dir, &[all()], &groups)
}

/// macOS 在 exFAT 等卷上生成的 AppleDouble 文件 `._<名字>` 的内容：开头为魔数与版本号。
fn apple_double() -> Vec<u8> {
    [[0, 5, 0x16, 7, 0, 2, 0, 0].as_slice(), b"Mac OS X        "].concat()
}

/// 每个测试独立的空目录。
fn test_dir(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e")
        .join(test);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 以 root 运行：权限位不起作用，造不出没有权限的情形。
#[cfg(unix)]
fn is_root(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    std::fs::metadata(dir).unwrap().uid() == 0
}

/// 结束时（含断言失败）恢复目录权限，免得下次删不掉测试目录。
#[cfg(unix)]
struct Writable(PathBuf);

#[cfg(unix)]
impl Drop for Writable {
    fn drop(&mut self) {
        make_writable(&self.0);
    }
}

#[cfg(unix)]
fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let writable = std::fs::Permissions::from_mode(0o755);
    if std::fs::set_permissions(dir, writable).is_err() {
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

// ---------- 任务 ----------

fn request(url: Url, dir: &Path) -> JobRequest {
    let output = OutputOptions::new(mp4_target(dir.join("out.mp4")));
    let mut request = JobRequest::new(Source::new(url), output);
    request.source.http.retry = RetryPolicy {
        attempts: NonZeroU32::new(3).unwrap(),
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(1),
    };
    request.concurrency = NonZeroUsize::new(1).unwrap();
    request
}

/// 手写 outputs.json 用的格式版本：1.0 写的版本，此后的版本照样要读得了。
const RELEASED_OUTPUTS_FORMAT_VERSION: u64 = 13;

fn engine() -> Engine {
    Engine::new(NonZeroUsize::new(8).unwrap())
}

async fn run(request: JobRequest) -> Result<Output, Error> {
    engine().start(request)?.wait().await
}

/// 成功的任务：MP4 与期望逐字节相同，任务目录已删除。
fn assert_output(output: &Output, expected: &[u8]) {
    let mp4 = &output.merged.as_ref().expect("应输出 MP4").path;
    assert_eq!(std::fs::read(mp4).unwrap(), expected);
    assert_eq!(output.leftovers, []);
    assert!(!mp4.with_extension("hsdl").exists());
}
