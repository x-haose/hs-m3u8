# hs-m3u8 CLI

解压后直接运行 `hs-m3u8`，Windows 使用 `hs-m3u8.exe` 并需要 x64 的 VCRUNTIME140.dll。程序静态链接 FFmpeg，运行时无需外部 FFmpeg 或 Python。Linux 需要系统 CA 证书包。

```sh
hs-m3u8 ./video/list.m3u8
hs-m3u8 ./video/test.mpd --interactive -o movie.mkv
hs-m3u8 download --help --lang en
```

直接给出 HTTP(S) 地址或本地清单即可下载。省略输出时，在当前目录按清单末段和 16 位十六进制摘要命名为 MP4。摘要区分路径、查询参数和本地入口的基准地址，查询串不写入文件名。重复命令可续传，已有成品默认不覆盖。地址签名更新时可显式指定原 `--work-dir`。同一来源的不同选轨或裁切任务请分别指定 `-o` 和不同主文件名。文件名若与命令同名，用 `./` 前缀。

## 终端与选轨

在标准输入、输出、错误均连接终端时，默认显示候选与实际选择，直接下载，不等待输入。星号标记清单中选中的条目，变体、音频、字幕分别从 0 编号。仅 `--interactive` 等待键盘输入，先选变体，再按组选择音频和字幕。回车接受提示的默认值，输入 `1,0` 可按顺序选多条，`q` 加回车或 Ctrl+C 取消。交互与显式选轨规则、模板及 `--json` 互斥。交互和模板先读取入口清单，下载时再按身份匹配。模板要求的分辨率、音轨语言或顺序发生变化时会报错。

终端进度的速率按本次收到的数据计算，包含重试。时长按第 0 轨已完成分片声明的时长累计。点播出现新增进度后按片数估算剩余时间，直播不估算。窄屏优先显示阶段和片数，`TERM=dumb` 逐行输出。完成后检查实际流、未使用的流、缺失序号和录制尾部提示。

## 常用命令

```sh
hs-m3u8 probe "https://example.org/video/master.m3u8" --json
hs-m3u8 download ./video/list.m3u8 -o movie.mp4 --speed-limit 2000000
hs-m3u8 download ./saved.m3u8 --base-url "https://example.org/video/list.m3u8" -o movie.mkv
hs-m3u8 download ./video/test.mpd --audio all --template '{resolution}-{language}.mkv' --metadata tracks.json
hs-m3u8 download ./video/multi.m3u8 --audio muxed:1 --clip 3:7 -o clip.mkv
hs-m3u8 record "https://example.org/live/index.m3u8" --work-dir capture --keep-work-dir -o live.mkv
hs-m3u8 export capture -o live.mp4
```

## 参数与补全

- `--speed-limit` 裸整数为字节/秒。K、M、G 采用十进制，KiB/s、MiB/s、GiB/s 采用二进制。1.5MiB/s 为 1572864 字节/秒，8Mbps 为 1000000 字节/秒。精度须能换算为整数个字节/秒。
- `--audio zh,en` 等价于 `--audio first:zh,en`，按顺序选一条。字幕也支持语言简写。
- 按当前 Shell 选择一行加载补全。Zsh 需要先初始化 compinit。

```sh
source <(hs-m3u8 completions bash)
source <(hs-m3u8 completions zsh)
hs-m3u8 completions fish | source
```

## 输入和选轨

- HTTP(S) 清单经网络获取。本地路径和 file URL 默认以所在目录为基准，只读该目录树内的普通文件，也可引用 HTTP(S) 地址。只处理可信目录下的文件。指定 `--base-url` 时填原始清单的完整 HTTP(S) 地址，仅入口读本地；后续相对引用按原地址解析。带 Cookie 或 Authorization 的本地入口必须指定此地址。直播刷新会重新读取入口。
- 默认与核心库一致，优先画质、默认音轨、无字幕，分片并发 16，单次请求最多尝试 8 次。编号从 0 开始。`--variant 1` 选择主清单内版本。`--max-height 1080` 按短边选，全部超过时取最小短边。`--compatible` 优先 H.264、SDR。这两项与指定版本互斥。
- `--audio` 和 `--subtitles` 接受 default、none、all、index:0,2、lang:en,zh、first:en,zh、require:en,zh。index 按主清单中同类声明的序号。lang 取匹配的全部，first 按偏好取一条，未命中时音频取默认、字幕不选。require 按顺序在清单组内精确匹配语言。没有音频组时核心仍使用内封音频，指定第几路内封音频用 `--audio muxed:1`。是否存在到合并时才能核实。
- 模板先探测并按轨道身份匹配，可能多请求一次清单。{resolution} 需要已声明的宽高，{language} 需要所选独立音频的语言，限英文字母、数字、连字符和下划线，多条以 + 相连。信息不全时报错。
- `--clip 3:7` 按秒裁切，`--clip 3:` 保留到末尾。只转封装，实际边界受关键帧和音频包限制。本地 HLS 保留整片，内封流筛选和精确裁切仅对合并文件生效。`--hls DIR` 可以单独用，也可同时指定合并文件。`--subtitle-files srt` 或 vtt 另存字幕。`--no-embed` 关闭字幕内封。

## 续传、停止和离线导出

重复原命令可续传。默认任务目录与主输出同级，文件去掉扩展名加 .hsdl，可用 `--work-dir DIR` 指定。保留来源、选轨、区间和任务目录，MP4 合并不支持时把同名输出改为 MKV 重试。核心可能重取分片核对身份。对已有录制改选轨内音频时要同时指定合并文件。成功后默认清理任务目录，后续还要导出时加 `--keep-work-dir`。覆盖已有成品需要显式指定 `--overwrite`。

download 和 record 都自动识别直播与点播。download 加 `--vod-only` 可拒绝直播。Ctrl+C 取消并保留已完成分片，record 直播录制中第一次 Ctrl+C 会停止刷新、完成已列出的分片并写出，第二次取消。`--max-duration 60` 将录制时长限制到约 60 秒。export 仅离线合并已有直播任务，无需来源地址。

## 批处理

`--config settings.json` 接收 JSON 对象。键为去掉前缀 -- 的长选项名，开关用布尔值，数值项可用数字，header 可用字符串数组。例如 `{"concurrency":6,"audio":"all","header":["Referer: https://example.org/"]}`。命令行显式值优先，header 整组替换。`--args-file args.json` 原位展开 JSON 字符串数组，如 `["download","./video/list.m3u8","-o","movie.mp4"]`，不能嵌套。路径均相对运行目录。

任一标准句柄未连接终端时，默认标准输出只写探测或成品 JSON，进度和错误写标准错误，显式交互会报错。`--json` 时标准输出为 UTF-8，每行一个 JSON 事件，type 为 probe、progress、result 或 error。时间单位为秒，速率为字节/秒，frame_rate_milli 为帧率乘 1000。进度是定时快照，以最后的终态事件和进程退出码为准。管道读端须持续消费输出。管道写满时 Ctrl+C 仍可停止下载，终态事件、元数据清理和进程退出需等待读端恢复或关闭。`--metadata FILE` 将成功的 probe 或 result 另存到新文件，父目录须存在且文件系统须支持硬链接。写入失败会报告错误，已生成的成品见 completed。

| 字段 | 含义 |
| --- | --- |
| master.selected / tracks | 清单选轨和分片信息，单层清单的 master 为空 |
| merged.streams / merged.unused | 成品实际包含的流与输入中未使用的流 |
| merged.clip / incomplete_range | 实际裁切范围 / 因截断失败时估计的缺失范围，无法确定时为 null |
| missed / live.unrecorded_tails | 已知缺片区间（含首尾序号）与未录到的尾部，历史缺口原因未保存时为 unknown |
| leftovers | 未能清理或还原的路径 |
| kind / retryable / retry_after | 错误类别、核心判定的可重试性与建议等待秒数 |

退出码 0 表示成功，仍应检查缺口和清理结果。1 表示其他失败，2 表示参数、选轨或输出要求无法满足，3 表示可重试，130 表示已取消。

## 从源码构建

在仓库根目录运行 `make ffmpeg` 和 `cargo build --locked --release -p hs-m3u8-cli`。使用预编译静态库时把 FFMPEG_DIR 指向相同目标的安装目录。打包需 Python 3.12 或更高版本和构建脚本指定的 FFmpeg 源码包，运行 `python3 scripts/package_cli.py aarch64-apple-darwin target/release/hs-m3u8`，按实际平台替换目标和二进制路径。产物、校验值和 FFmpeg 源码位于 target/dist。

## 自制样本与复现

源码仓库的 `tests/fixtures/media/benchmark` 含 12 秒、25 fps、300 帧原片。准备 FFmpeg、ffprobe、uv 和仓库指定的 Rust 工具链后，在仓库根目录运行下列命令。测试使用本机 HTTP 服务，离线生成故障响应。

```sh
make ffmpeg
make UV_PYTHON=3.13 VENV=target/venv313 cli_test
UV_PROJECT_ENVIRONMENT=target/venv313 uv run --no-sync pytest tests/python/test_streaming.py
```

2026-12-12 在 macOS ARM64 上使用 CLI 0.2.0 本地 release 和 [N_m3u8DL-RE v0.6.0-beta 官方 osx-arm64 包](https://github.com/nilaoda/N_m3u8DL-RE/releases/tag/v0.6.0-beta)，RE 构建 20260628，外部 FFmpeg 和 ffprobe 均为 8.0。使用 120×40 伪终端，分别在空目录中交替运行三轮。默认下载只传入回环地址，RE 另加 `--disable-update-check`。相同并发的 MKV 对照使用以下命令，`URL` 指向该样本目录下的清单。

```sh
hs-m3u8 "$URL" -o movie.mkv --audio all --concurrency 6 --attempts 2 --retry-delay 0
N_m3u8DL-RE "$URL" --disable-update-check --save-name movie -M format=mkv --thread-count 6 --download-retry-count 1 -sv best -sa all
```

按 `tests/python/test_streaming.py` 的 `test_streaming` 设置第三片首次响应，HTTP 返回 200，Content-Length 按实际发送字节数填写。用 FFmpeg 的 framemd5 核对顺序，并解码每路音频核对频率。

| 输入和操作 | hs-m3u8 | RE |
| --- | --- | --- |
| list.m3u8，默认 MP4 或指定 MKV | 原片 300 帧 | 原片 300 帧 |
| dash/test.mpd 和 multi.m3u8，双音轨 | 400 和 800 Hz 各 564 包 | 400 和 800 Hz 各 564 包 |
| list.m3u8，分别加 `--clip 3:7`、`--custom-range 00:00:03-00:00:07` | 帧 75–174 | 按整片取帧 100–199 |
| seg2.ts 首次只发 53029 或 53016 字节 | 仅重取第三片，恢复 300 帧 | 退出 0，275 帧 |
| seg2.ts 首次返回 `<html>login expired</html>` | 退出 1，无成品 | 退出 0，250 帧 |
| seg2.ts 持续只发 53016 字节 | 退出 3，报告约 5–6 秒缺失，保留五片 | 退出 0，275 帧 |

恢复另测单并发，第四片断开连接，随后恢复服务重跑原命令。分别用 `--concurrency 1 --attempts 1`、`--thread-count 1 --download-retry-count 0`。自动命名时 hs-m3u8 重启请求四片（含一次内容复核），RE 用时间戳新建任务请求六片。固定文件名时 RE 首次继续取后两片，重启仅补一片，hs-m3u8 首次在故障处停止，重启仍需四片。两者重启后均得到 300 帧。

这些结果只适用于指定样本和命令。未覆盖长时公网直播、原生 x86_64 机器和播放器人工验收。复杂选轨表达式、只下载字幕、导入外部轨道和在已有任务上补轨仍有限制。
