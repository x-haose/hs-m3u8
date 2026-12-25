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
- `--subtitles-only`（或 `-o out.srt` / `-o out.vtt`）仅下载字幕，不请求视频和音频分片，支持 `--clip`。
- `--external-audio PATH[,lang=...,name=...,default]` 与 `--external-subtitle PATH[,lang=...,name=...,default,forced,offset=MS]` 可在下载或补轨时混入本地音轨及 WebVTT / SRT / TTML 字幕，有 `--clip` 时与主视频共享同一裁切起点。
- `--base FILE [--base-sha256 HEX] [--drop-existing-subtitles]` 对已有成品补下远端字幕、独立音轨或混入外部轨道，绝不请求视频播放列表与视频分片；摘要不符退出 2（`base_file_mismatch`），失败不破坏原文件。保留任务目录时可用 `--append` 复用已落盘轨道增量补下。

## 硬条件与偏好

先用 `hs-m3u8 probe URL --json` 看各组声明。规则同样适用于 probe、download 和 record。含比较符、问号或竖线的参数要加引号。

```sh
hs-m3u8 "$URL" --video-rule 'height<=1080,?codec=avc1' --audio-rule 'lang=zh,role=main' -o film.mkv
hs-m3u8 "$URL" --audio-rule 'role!=commentary,?role=main,each=best' --subtitle-rule 'role=forced' -o signs.mkv
hs-m3u8 "$MPD" --period 'id=film,duration>=10' --audio-rule 'lang=zh|en,each=2' -o feature.mkv
```

- 逗号连接的硬条件须同时成立。缺少宽高时 `height<=720` 不命中。所有候选超限就失败。`--max-height 720` 仍按短边偏好回退。
- `role!=commentary` 与 `!role=commentary` 均排除解说，`!height>720` 排除已知高度超过 720 的变体。排除只作用于命中项。要确保已声明为主声，用 `role=main`。
- `?` 开头的偏好按书写顺序比较，全部落空仍从可用候选中选。先比视频偏好，再比音频和字幕偏好，最后用画质偏好。音轨与字幕同分时优先主声、默认、非强制、较高码率和较多声道，最后按原序。指定音频或字幕规则需要相应的轨道声明。与同类旧选项 `--audio` 或 `--subtitles` 互斥。
- `lang=zh|en` 匹配任一语言，不要求两种都存在。`each=best`、`each=2`、`each=all` 分别取每种命中语言的最佳一条、至多两条、全部。语言别名合并，地区和文字子标签分别分组，未声明语言的同组。`take=best`、`take=2`、`take=all` 对整个组应用相同的数量规则。省略数量时只选一条。多选只用于音频和字幕，包含同一内容的不同码率声明。

| 字段 | 匹配方式 |
| --- | --- |
| id、index | ID 区分大小写，取 HLS 稳定 ID 或 DASH 列出的 Representation ID。index 为同类声明从 0 开始的序号 |
| lang、name、codec、role | 可用竖线列出多个值。语言支持主标签和别名，例如 zh 命中 zho、zh-Hans。名称按完整文本匹配，英文忽略大小写。编码可写 avc1 或 avc1.64000c |
| channels | 音频声道数，6/JOC 按 6 算 |
| width、height、resolution、fps | 视频原始宽高、精确宽高对如 1920x1080、帧每秒（至多三位小数） |
| bitrate、duration | bit/s、分片声明时长之和（秒，至多六位小数）。HLS 时长筛选会读取可行候选的子清单，直播未结束时总时长未知 |
| --period | 只用于静态 DASH。可按 id、index、duration 过滤，保留所有匹配段的原顺序。序号按原 MPD 从 0 起，时长按该段的声明或时间边界计算 |

数值可用 `<`、`<=`、`=`、`>=`、`>` 或 `!=`，index 与 resolution 仅支持相等与排除。角色为 main 主声、dub 配音、commentary 解说、description 口述影像、forced 强制字幕。按 DASH Role、HLS CHARACTERISTICS 和 FORCED 标志识别，缺少可识别角色时还匹配完整音轨名称，如 Main、Commentary、解说。仅名称含有相关字样不能证明是强制字幕。HLS 音频组中有多种编码而无法区分时，按编码的必选条件不能命中。规则作用于清单声明，单个独立音频输入内仍取第一路。内封音频按声明筛选需要合并文件，本地 HLS 原样保存分片。

静态 DASH 在保留的最长 Period 选轨，其他段在满足硬条件的候选中寻找对应轨道。音轨及字幕须保持同一语言标签和角色，找不到对应轨道时报错。纯音频 MPD 使用音频规则时只下载所选音轨，输出合并文件。动态 MPD 不接受高级规则。未命中时退出 2，`--json` 终态错误的 `selection.candidates` 列出候选及原因。续传使用原规则，按原身份复核硬条件，不因新增候选而自动换轨。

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

这些结果只适用于指定样本和命令。未覆盖长时公网直播、原生 x86_64 机器和播放器人工验收。

### 高级选轨对照

2026-12-13 使用上述 macOS 环境和同一官方 RE，hs-m3u8 为 0.3.0 release。取相同并发的 MKV 命令，保留输出、并发与重试参数，将选轨参数换为下表各项，交替三轮。RE 的 ID 过滤按 GroupId 匹配，role 的帮助限定为 DASH。

```sh
make UV_PYTHON=3.13 VENV=target/venv313 cli_test
UV_PROJECT_ENVIRONMENT=target/venv313 uv run --no-sync pytest tests/python/test_advanced_selection.py
cargo test -p hs-m3u8-core --test e2e rules::
```

| 样本、操作 | hs-m3u8 | RE |
| --- | --- | --- |
| 将 dash/test.mpd 两条音频都标为 zho，分别声明 commentary 和 main | `--audio-rule 'lang=zh,role=main'` 得 800 Hz，改为 commentary 得 400 Hz | `-sv best -sa 'lang=zho:role=main:for=best'` 及 commentary 结果相同 |
| 原 MPD 缺日语 | `--audio-rule lang=ja` 列出英中候选，退出 2，无成品 | `-sv best -sa 'lang=ja:for=best'` 退出 0，只有视频 |
| 将 list.m3u8、multi.m3u8 列为 320×180、500000 和 600000 bit/s 两档 | 分别用 `--video-rule 'height<=90'`、`--video-rule 'bitrate<=400000'`，退出 2，列出各档与未满足条件 | 分别用 `-sv 'res=^.*x([0-9]|[1-8][0-9]|90)$:for=best'`、`-sv bwMax=400:for=best`，退出 1，无成品 |
| HLS 同语言普通字幕与 FORCED=YES 的 Signs，字幕内容为第 3 至 4 秒的 Signs | `--subtitle-rule role=forced` 与 `--subtitle-rule name=Signs` 都保留文字和 forced 标记 | `-ss role=ForcedSubtitle:for=best` 未选入，改用 `-ss name=Signs:for=best` 有文字，forced 为 0 |
| 原 MPD 复制为两个 12 秒 Period，ID 为 ad、film，第一段媒体路径加 ad- 前缀 | `--period id=film --audio-rule lang=zh` 只请求第二段，300 帧和 800 Hz | `-sv period=film:for=best -sa period=film:lang=zho:for=best` 无匹配，退出 1 |

这些结果只覆盖指定样本和命令。RE 的正则表达式与按 URL 筛选仍有差距；仅下字幕、导入外部轨道与按轨补下已在当前开发版补齐并经 `tests/python/cli_cases.py` 端到端实测。
