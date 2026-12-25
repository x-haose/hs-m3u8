<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/x-haose/hs-m3u8/main/assets/banner-dark.svg">
    <img src="https://raw.githubusercontent.com/x-haose/hs-m3u8/main/assets/banner-light.svg" alt="hs-m3u8" width="640">
  </picture>
</p>

<p align="center">
  下载 HLS（m3u8）与 DASH（mpd）视频流，存成一个能直接播放的文件。<br>
  Rust 引擎，Python 与 Rust 接口，FFmpeg 已内置。
</p>

<p align="center">
  <a href="https://pypi.org/project/hs-m3u8/"><img src="https://img.shields.io/pypi/v/hs-m3u8?label=PyPI&color=2C50B0" alt="PyPI 版本"></a>
  <a href="https://crates.io/crates/hs-m3u8-core"><img src="https://img.shields.io/crates/v/hs-m3u8-core?label=crates.io&color=C43E2B" alt="crates.io 版本"></a>
  <a href="https://pypi.org/project/hs-m3u8/"><img src="https://img.shields.io/badge/Python-3.12%2B-16958D" alt="Python 3.12 及以上"></a>
  <a href="https://github.com/x-haose/hs-m3u8/actions/workflows/rust.yml"><img src="https://github.com/x-haose/hs-m3u8/actions/workflows/rust.yml/badge.svg?branch=main" alt="检查"></a>
</p>

```bash
pip install hs-m3u8
```

```python
import asyncio

from hs_m3u8 import download

asyncio.run(download("https://example.com/master.m3u8", "downloads/video.mp4"))
```

给一个地址和一个保存路径，就下载最高清的一档，原样合并成 MP4，不重新编码。中断了再运行一次，只补没下完的部分。`.mpd` 地址用法相同。

独立命令行程序见 [CLI 使用说明](crates/cli/README.md)，支持本地清单、断点续传、录制和按行输出 JSON。

## 能做什么

| 功能 | 说明 |
|---|---|
| **点播** | 并发下载、解密、逐片校验，音画分离的自动合并 |
| **直播** | 边播边录，可以往回多录一段；窗口滑过或取不到的部分在结果里列明；中断后接着录 |
| **续传** | 续传时核对来源身份及相邻分片的时间戳 |
| **选轨** | 按清晰度上限、语言次序、编码兼容性挑；也能只要音频，或只要其中一段 |
| **字幕与多音轨** | 封进 MKV、MP4，或仅下字幕存为 SRT、WebVTT；支持导入本地外部音轨与 SRT / WebVTT / TTML 字幕 |
| **按轨补下** | 对已有成品（可带 SHA-256 核验与裁切范围）或保留的任务目录补下字幕与独立音轨，视频零重下 |
| **限速** | 单个任务与全部任务各有上限，运行中随时改 |
| **站点适配** | 用回调改写播放列表、请求、密钥与分片 |
| **输出** | MP4、MKV，或可以直接播放的本地 HLS 目录 |

## 常用写法

接口都是异步的，脚本里用 `asyncio.run`。所有类型都有标注与说明，`mypy --strict` 与 basedpyright 严格模式下可用。

### 先探测，再下载

```python
import asyncio

from hs_m3u8 import Engine, JobRequest, OutputOptions, Source, Target


async def main() -> None:
    engine = Engine()
    source = Source("https://example.com/master.m3u8")
    probe = await engine.probe(source)  # 可选的清晰度、音轨与字幕，时长，是否直播
    if probe.master is not None:
        print("将下载", probe.master.selected.variant.resolution)
    job = engine.start(JobRequest(source, OutputOptions(Target.Mp4("downloads/video.mp4"))))
    output = await job.wait()  # 等待期间用 job.progress() 看进度
    print("已保存到", output.mp4.path if output.mp4 else None)


asyncio.run(main())
```

### 选清晰度与语言，只要一段，限速

```python
from datetime import timedelta

from hs_m3u8 import (
    AudioChoice,
    Clip,
    JobRequest,
    OutputOptions,
    Preference,
    Source,
    Target,
    VariantChoice,
)

preference = Preference(
    variant=VariantChoice.Preferred(max_height=1080),
    audio=AudioChoice.PreferFirstLanguage(["zh", "en"]),  # 有中文要中文，没有要英文，都没有用默认的
)
request = JobRequest(
    Source("https://example.com/master.m3u8", preference=preference),
    OutputOptions(Target.Mp4("downloads/part.mp4")),
    clip=Clip(start=timedelta(minutes=5), end=timedelta(minutes=10)),
    speed_limit=2_000_000,  # 字节每秒
)
```

### 按硬条件选轨

```python
import asyncio

from hs_m3u8 import Engine, SelectError, SelectFailure, Source


async def inspect() -> None:
    source = Source(
        "https://example.com/film.mpd",
        video_rule="height<=1080,?codec=avc1",
        audio_rule="lang=zh|en,role!=commentary,?role=main,each=best",
        subtitle_rule="role=forced",
        period="id!=ad",
    )
    try:
        probe = await Engine().probe(source)
    except SelectError as error:
        if isinstance(error.reason, SelectFailure.Unmatched):
            print(error.reason.kind, error.reason.candidates)
        raise
    if probe.master is not None:
        print(probe.master.periods, probe.master.selected.audios)


asyncio.run(inspect())
```

把同一个 `source` 传给 `JobRequest` 即可下载。上例要求高度不超过 1080、至少一条中文或英文非解说音轨和强制字幕。每种命中语言各选一条，优先主声。没有 AVC 时允许其他视频编码。只希望优先中文可用 `audio_rule="?lang=zh"`，只有英文时仍可选中英文。只在静态 MPD 使用 `period`。HLS 没有独立声明的内封音频可按序号选，不能按未声明的语言筛选。

完整字段、单位、角色识别、续传和[自制样本对照](crates/cli/README.md#自制样本与复现)见 [CLI 选轨说明](crates/cli/README.md#硬条件与偏好)。[端到端测试](tests/python/test_advanced_selection.py)使用两条同语言音轨，验证成品主声 800 Hz、解说 400 Hz 及指定日语时的候选错误。

### 全部音轨与字幕，存成 MKV

```python
from hs_m3u8 import (
    AudioChoice,
    Container,
    OutputOptions,
    Preference,
    SubtitleChoice,
    SubtitleFileFormat,
    SubtitleOutput,
    Target,
)

# 交给 Source(..., preference=preference)
preference = Preference(audio=AudioChoice.All(), subtitles=SubtitleChoice.All())
options = OutputOptions(
    Target.File(path="downloads/video.mkv", container=Container.Matroska()),
    subtitles=SubtitleOutput(files=SubtitleFileFormat.Srt()),  # 字幕封进 MKV，并在旁边另存 SRT
)
```

同一个 TS 中有多路音频且清单没有音频声明时，默认取第一路。清单中没有 URI 的音频声明按语言匹配内嵌音频，语言缺失或重复时按组内无 URI 声明的顺序区分。`AudioChoice.Muxed(1)` 单选第二路，按输入顺序只数音频，从 0 起。序号越界时合并报 `SelectError`，原因是 `SelectFailure.AudioIndexOutOfRange`。`AudioChoice.Index(1)` 仍指清单中第二条音频声明。`All()` 选择音频组里的全部条目，每条输入中的音频也全部保留。选中独立音频且组中没有内嵌音频时，变体只提供画面。

合并结果的 `report.unused` 列出所取类型中未选中的输入流，`index` 是包含视频在内的输入流下标。目标容器不支持所选编码时，保留同一任务目录和选轨，换成支持该编码的容器重试即可复用分片。

### 仅下字幕、外部轨道与按轨补下

```python
import asyncio

from hs_m3u8 import (
    AudioChoice,
    Container,
    Engine,
    ExistingFile,
    ExternalSubtitle,
    JobRequest,
    OutputOptions,
    Preference,
    Source,
    SubtitleChoice,
    SubtitleFileFormat,
    SupplementRequest,
    Target,
    file_sha256,
)


async def supplement() -> None:
    engine = Engine()
    url = "https://example.com/master.m3u8"
    # 1. 仅下载字幕（不请求视频与音频分片）
    await engine.start(
        JobRequest(
            Source(url, preference=Preference(subtitles=SubtitleChoice.All())),
            OutputOptions(Target.Subtitles(path="downloads/subs.srt", format=SubtitleFileFormat.Srt())),
        )
    ).wait()

    # 2. 对已有成品补下字幕并混入本地 SRT（校验 SHA-256，不重下视频，失败不破坏原文件）
    digest = file_sha256("downloads/video.mkv")
    await engine.supplement_file(
        SupplementRequest(
            ExistingFile("downloads/video.mkv", expected_sha256=digest),
            OutputOptions(Target.File(path="downloads/video.mkv", container=Container.Matroska()), overwrite=True),
            source=Source(url, preference=Preference(audio=AudioChoice.Off(), subtitles=SubtitleChoice.All())),
            external_subtitles=(ExternalSubtitle("local/zh.srt", language="zh-Hans"),),
        )
    ).wait()


asyncio.run(supplement())
```

保留任务目录（`keep_work_dir=True`）时也可用 `JobRequest(..., append=True)` 按轨增量补下，已有视频与音轨直接复用本地分片。

### 录直播

```python
from datetime import timedelta

from hs_m3u8 import JobRequest, LiveOptions, OutputOptions, Source, Target

request = JobRequest(
    Source("https://example.com/live.m3u8"),
    OutputOptions(Target.Mp4("downloads/live.mp4")),
    # 从一分钟前开始，最多录两小时
    live=LiveOptions(max_duration=timedelta(hours=2), from_end=timedelta(minutes=1)),
)
```

`job.stop()` 停止录制并写出已录到的部分。续录和离线合并沿用任务目录中的轨内音频选择。续录时可用 `reselect=True` 改选同一输入里的音频，写出合并文件时会先用已录齐的分片组核对新选择。

### 站点要求请求头

```python
from hs_m3u8 import HttpOptions, Source

source = Source(
    "https://example.com/master.m3u8",
    http=HttpOptions(headers={"Referer": "https://example.com/"}),
)
```

签名、加过一层的密钥、伪装成图片的分片，用 `Hooks` 处理。

可以直接运行的完整示例在 [examples](https://github.com/x-haose/hs-m3u8/tree/main/examples)：[最简单的下载](https://github.com/x-haose/hs-m3u8/blob/main/examples/download.py)、[进度与失败分类](https://github.com/x-haose/hs-m3u8/blob/main/examples/progress.py)、[挑清晰度](https://github.com/x-haose/hs-m3u8/blob/main/examples/probe.py)、[录直播](https://github.com/x-haose/hs-m3u8/blob/main/examples/live.py)、[站点适配回调](https://github.com/x-haose/hs-m3u8/blob/main/examples/hooks.py)、[批量下载](https://github.com/x-haose/hs-m3u8/blob/main/examples/batch.py)。

## 支持范围

| | HLS | DASH |
|---|---|---|
| 点播与直播 | 支持 | 支持 |
| 分片格式 | TS、fMP4、打包音频 | fMP4 |
| 加密 | AES-128，可自带密钥 | 不支持 |
| 分段方式 | 字节范围、不连续段、EXT-X-GAP | SegmentTemplate、SegmentTimeline、SegmentList、SegmentBase，多个 Period |
| 字幕 | WebVTT、TTML，含 fMP4 里的 wvtt、stpp | 同左 |

| 编码 | fMP4 | TS 与打包音频 |
|---|---|---|
| 视频 | H.264、HEVC、AV1、VP9 | H.264、HEVC |
| 音频 | AAC、AC-3、E-AC-3、MP3、MP2、FLAC、Opus、ALAC | AAC、AC-3、E-AC-3、MP3、MP2 |

**不支持**：DRM（Widevine、PlayReady、FairPlay）、SAMPLE-AES、DASH 里的 WebM、图形字幕与隐藏字幕。选到下不了的会报错；DASH 里有别的格式可选时，WebM 的那几档不列出来。

<details>
<summary><b>编码与合并的限制</b></summary>

- 合并时只取第一路视频。音频按所选下载轨的顺序写出，同一输入内按流顺序排列。未声明默认音轨时将第一路设为默认。本地 HLS 原样保留所下载分片内的全部流。
- 放不进 MP4 的编码（如 Vorbis）可以存 MKV；两种都放不进的（如 TS 里的 Opus）可以只输出本地 HLS。
- MP3 采样率不低于 16 kHz；TS 与打包音频里的 E-AC-3 每帧 6 块、只有一个独立子流。
- MP4 里的 MP3、MP2 音轨，QuickTime Player、Safari 等基于 AVFoundation 的播放器认不出。
- 不支持用绝对位置寻址的 fMP4（tfhd 写了 base_data_offset）、只有关键帧的播放列表、增量更新（EXT-X-SKIP）与 TS 的 init 段。

</details>

<details>
<summary><b>校验查得出什么</b></summary>

解密失败、不是媒体数据的内容拒收。空的响应、样本数据超出分片、截在包或帧中间的，按没写完重新取；直播里仍没写完的记为缺失。截在 TS 包、带 ID3 时间戳的音频帧或两组 moof/mdat 之间时，若片内解码时间明显偏短、相邻分片起点与清单时长吻合，也会单独重取。点播重试耗尽抛出可重试的 `IncompleteError`，异常的 `segment` 给出轨道和序号，`job.incomplete_range()` 给出能推算出的缺失区间（按该轨清单从头计时，裁切前）。

进度按已落盘的分片计数，确认截断后扣除。直播在录制结束后补取，已滑出窗口或重试仍取不到的分片记为缺失。续录和离线写出时也核对已有分片，确认截断的旧片不合入输出，列在 `missed` 中。

此检查无法保证逐帧完整。缺少可比较的下一片（含片尾、声明的间断和缺口）、时间戳不足、短缺不超过 100 毫秒或 TS 片内间隔过大时，可能无法识别截断。单流 TS 还要求包的连续计数中断，fMP4 按第一条轨核对。

在仓库运行 `make py_test` 可离线对照自制的 300 帧原片。`tests/python/test_streaming.py` 覆盖普通 HLS、DASH 双音轨、TS 双音轨、3–7 秒裁切、TS 包内及包边界截断、返回 HTML 七组场景。有 FFmpeg 和 ffprobe 命令时还会逐帧比对画面，分别解码 MP4、MKV 的 400 Hz 和 800 Hz 音轨，核对顺序、语言及默认轨。

</details>

<details>
<summary><b>续传与任务目录</b></summary>

- 分片存在任务目录里，默认与输出同级、名为 `<主名>.hsdl`，成功后删除。中断后用同样的请求再次运行即续传；换清晰度另开任务目录。
- 重新探测后再选，偏好的写法变了而选的仍是同一内容时，用 `JobRequest(..., reselect=True)`，核对过确是同一内容才沿用。
- 放弃任务用 `Engine.discard(任务目录)`，它会收拾写到一半的输出；只写出已录到的直播用 `Engine.merge_recorded`。
- 1.0 起升级本库后，旧版本留下的任务目录照常续传、合并与放弃；反过来用旧版本打开新版本写的，抛 `WorkDirError`。

</details>

## 出错时

失败一律抛 `HsM3u8Error` 的子类，按该怎么办分类：

| 异常 | 怎么办 |
|---|---|
| `RequestError` | 改请求：参数不对、输出已存在、选轨与来源不符、换一种输出格式 |
| `SourceError` | 来源本身不行：加密、格式或内容不支持，重试没有用 |
| `error.retryable` 为真 | 网络或服务器的临时故障，稍后再运行一次即续传 |

## 安装

需要 CPython 3.12 及以上，自由线程版不支持。预编译的包覆盖：

| 系统 | 架构 |
|---|---|
| Linux（glibc 2.28 及以上） | x86_64、aarch64 |
| macOS 11 及以上 | Apple 芯片 |
| Windows | x86_64 |

其他平台[从源码安装](https://github.com/x-haose/hs-m3u8/blob/main/CONTRIBUTING.md#从源码安装)。从 0.1.x 升级见[迁移说明](https://github.com/x-haose/hs-m3u8/blob/main/MIGRATION.md)。

Rust 项目直接用引擎 [`hs-m3u8-core`](https://github.com/x-haose/hs-m3u8/blob/main/crates/core/README.md)；要图形界面用桌面下载器 [Solen](https://github.com/solen-app/solen)。

## 许可证

MIT。安装包里静态链接了 FFmpeg（LGPL 2.1 或更高版本）与若干 Rust 库，声明、许可证全文、FFmpeg 源码的取得方式与换用修改版的做法见 [`LICENSES/NOTICE.txt`](https://github.com/x-haose/hs-m3u8/blob/main/LICENSES/NOTICE.txt)。
