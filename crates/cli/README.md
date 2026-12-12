# hs-m3u8 CLI

解压后直接运行 hs-m3u8（Windows 为 hs-m3u8.exe）。程序静态链接 FFmpeg，不调用外部 FFmpeg 或 Python。默认帮助为中文，英文帮助用 `hs-m3u8 --help --lang en`。没有交互提示。

```sh
hs-m3u8 probe "https://example.org/video/master.m3u8" --json
hs-m3u8 download ./video/list.m3u8 -o movie.mp4 --speed-limit 2000000
hs-m3u8 download ./saved.m3u8 --base-url "https://example.org/video/list.m3u8" -o movie.mkv
hs-m3u8 download ./video/test.mpd --audio all --template '{resolution}-{language}.mkv' --metadata tracks.json
hs-m3u8 download ./video/multi.m3u8 --audio muxed:1 --clip 3:7 -o clip.mkv
hs-m3u8 record "https://example.org/live/index.m3u8" --work-dir capture --keep-work-dir -o live.mkv
hs-m3u8 export capture -o live.mp4
```

## 输入和选轨

- HTTP(S) 清单经网络获取。本地路径和 file URL 默认以所在目录为基准，只读该目录树内的普通文件，也可引用 HTTP(S) 地址。只处理可信目录下的文件。指定 `--base-url` 时填原始清单的完整 HTTP(S) 地址，仅入口读本地；后续相对引用按原地址解析。带 Cookie 或 Authorization 的本地入口必须指定此地址。直播刷新会重新读取入口。Linux 运行环境须安装系统 CA 证书包（如 Debian 的 ca-certificates）。
- 默认与核心库一致，优先画质、默认音轨、无字幕，分片并发 16，单次请求最多尝试 8 次。编号从 0 开始。`--variant 1` 选择主清单内版本。`--max-height 1080` 按短边选，全部超过时取最小短边。`--compatible` 优先 H.264、SDR。这两项与指定版本互斥。
- `--audio` 和 `--subtitles` 接受 default、none、all、index:0,2、lang:en,zh、first:en,zh、require:en,zh。index 按主清单中同类声明的序号。lang 取匹配的全部，first 按偏好取一条，未命中时音频取默认、字幕不选。require 按顺序在清单组内精确匹配语言。没有音频组时核心仍使用内封音频，指定第几路内封音频用 `--audio muxed:1`。是否存在到合并时才能核实。
- 模板先探测并按轨道身份匹配，可能多请求一次清单。{resolution} 需要已声明的宽高，{language} 需要所选独立音频的语言，限英文字母、数字、连字符和下划线，多条以 + 相连。信息不全时报错。
- `--clip 3:7` 按秒裁切，`--clip 3:` 保留到末尾。只转封装，实际边界受关键帧和音频包限制。`--hls DIR` 可以单独用，也可同时指定合并文件。`--subtitle-files srt` 或 vtt 另存字幕。`--no-embed` 关闭字幕内封。

## 续传、停止和离线导出

重复原命令可续传。默认任务目录与主输出同级，文件去掉扩展名加 .hsdl，可用 `--work-dir DIR` 指定。保留来源、选轨、区间和任务目录，MP4 合并不支持时把同名输出改为 MKV 重试。核心可能重取分片核对身份。对已有录制改选轨内音频时要同时指定合并文件。成功后默认清理任务目录，后续还要导出时加 `--keep-work-dir`。覆盖已有成品需要显式指定 `--overwrite`。

download 和 record 都自动识别直播与点播。download 加 `--vod-only` 可拒绝直播。Ctrl+C 取消并保留已完成分片，record 直播录制中第一次 Ctrl+C 会停止刷新、完成已列出的分片并写出，第二次取消。`--max-duration 60` 将录制时长限制到约 60 秒。export 仅离线合并已有直播任务，无需来源地址。

## 批处理

`--config settings.json` 接收 JSON 对象。键为去掉前缀 -- 的长选项名，开关用布尔值，数值项可用数字，header 可用字符串数组。例如 `{"concurrency":6,"audio":"all","header":["Referer: https://example.org/"]}`。命令行显式值优先，header 整组替换。`--args-file args.json` 原位展开 JSON 字符串数组，如 `["download","./video/list.m3u8","-o","movie.mp4"]`，不能嵌套。路径均相对运行目录。

默认标准输出只写探测或成品 JSON，进度和错误写标准错误。`--json` 时标准输出为 UTF-8，每行一个 JSON 事件，type 为 probe、progress、result 或 error。时间单位为秒，速率为字节/秒，frame_rate_milli 为帧率乘 1000。进度是定时快照，以最后的终态事件和进程退出码为准。`--metadata FILE` 将成功的 probe 或 result 另存到新文件，父目录须存在且文件系统须支持硬链接。写入失败会报告错误，已生成的成品见 completed。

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
