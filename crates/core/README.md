# hs-m3u8-core

HLS（m3u8）与 DASH（mpd）下载引擎：选轨、并发下载、AES-128 解密与校验、断点续传、直播录制，输出 MP4、Matroska 或可直接播放的本地 HLS 目录。[hs-m3u8](https://github.com/x-haose/hs-m3u8) 的 Python 包与桌面下载器 [Solen](https://github.com/solen-app/solen) 都用它。接口未定型，0.x 的次版本之间会有不兼容的改动。

## 用法

```bash
cargo add hs-m3u8-core
cargo add tokio --features macros,rt-multi-thread
```

```rust no_run
use std::num::NonZeroUsize;

use hs_m3u8_core::hls::Renditions;
use hs_m3u8_core::remux::Container;
use hs_m3u8_core::{Engine, JobRequest, MergedFile, OutputOptions, Source, Target, Url};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::new(NonZeroUsize::new(32).unwrap());
    let url = Url::parse("https://example.com/master.m3u8")?;
    // 最高清的变体，所选变体的音频组与字幕组里的全部，封进一个 MKV
    let mut source = Source::new(url);
    source.preference.audio = Renditions::All;
    source.preference.subtitles = Renditions::All;
    let output = OutputOptions::new(Target::File(MergedFile {
        path: "downloads/video.mkv".into(),
        container: Container::Matroska,
    }));
    let job = engine.start(JobRequest::new(source, output))?;
    let output = job.wait().await?;
    if let Some(merged) = output.merged {
        println!("已保存到 {}", merged.path.display());
    }
    Ok(())
}
```

音频组里的条目可用 `Renditions::These` 指定。没有音频声明时默认取变体内第一路音频。有声明时按清单选轨，未写 URI 的条目按语言匹配变体内音频，语言缺失或重复时按同组无 URI 声明的序号区分。`Renditions::Muxed(1)` 只取第二路（按输入顺序只数音频，从 0 起）。`Renditions::All` 保留所选各输入中的全部音频。`merged.report.unused` 列出所取类型中未选中的输入流，流下标包括视频。仅保存本地 HLS 时，所下载的分片原样保留。

## FFmpeg

FFmpeg 静态链接：在 aarch64-apple-darwin、x86_64 与 aarch64 的 unknown-linux-gnu、x86_64-pc-windows-msvc 四个目标上，构建时从 hs-m3u8 仓库的 GitHub Release 下载预编译的 FFmpeg 并按写死的 SHA-256 校验，不用装别的。

- 下载的文件缓存在用户缓存目录的 `hs-m3u8-ffmpeg` 下（macOS 的 `~/Library/Caches`、Linux 的 `$XDG_CACHE_HOME` 或 `~/.cache`、Windows 的 `%LOCALAPPDATA%`），`HS_M3U8_FFMPEG_CACHE_DIR` 可以换；`HS_M3U8_FFMPEG_MIRROR` 换掉地址里的 `https://github.com/x-haose/hs-m3u8/releases/download`（哈希照样校验）；代理读 `HTTPS_PROXY`、`ALL_PROXY` 等环境变量，支持 http 与 socks5。
- 离线构建：cargo 不把 `--offline` 告诉构建脚本，要另设环境变量 `CARGO_NET_OFFLINE=true`，缓存里没有时直接失败。
- 自己编译：用 [Release ffmpeg-9.1-1](https://github.com/x-haose/hs-m3u8/releases/tag/ffmpeg-9.1-1) 里的 `build.sh` 编译 FFmpeg，把 `FFMPEG_DIR` 设为它的安装目录，就不再下载。`FFMPEG_DIR` 里 FFmpeg 的版本须与绑定的一致，不一致时编译失败。
- 其他目标：既没有预编译的 FFmpeg，也没有预生成的绑定，要设 `FFMPEG_DIR`，并开 `bindgen` 特性在构建时生成绑定，要装 libclang。

## 许可证

MIT。静态链接的 FFmpeg 按 LGPL 2.1 或更高版本授权，分发链接了它的程序时要遵守；预编译库对应的源码、编译脚本与 configure 命令行在 [Release ffmpeg-9.1-1](https://github.com/x-haose/hs-m3u8/releases/tag/ffmpeg-9.1-1) 里。
