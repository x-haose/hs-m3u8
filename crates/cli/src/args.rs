use std::collections::BTreeMap;
use std::fs;

use serde_json::Value;

use crate::{Result, invalid, io_error};

type Options = BTreeMap<String, Vec<String>>;

pub struct Args {
    pub command: String,
    pub input: String,
    options: Options,
}

const ALL: &str = "probe download record export";
const SOURCE: &str = "probe download record";
const OUTPUT: &str = "download record export";
const JOB: &str = "download record";

// 取值为空的项是布尔开关，配置文件使用相同名称。
const OPTIONS: &[(&str, &str, &str, &str, &str)] = &[
    ("help", "", ALL, "-h 显示帮助", "-h Show help"),
    ("version", "", ALL, "显示版本", "Show version"),
    ("lang", "zh|en", ALL, "帮助语言", "Help language"),
    (
        "json",
        "",
        ALL,
        "每行一个 JSON 事件",
        "One JSON event per line",
    ),
    (
        "metadata",
        "FILE",
        ALL,
        "另存探测或成品 JSON，文件须不存在",
        "Save probe or result JSON to a new file",
    ),
    (
        "config",
        "FILE",
        ALL,
        "JSON 对象，显式参数优先",
        "JSON object, overridden by explicit options",
    ),
    (
        "args-file",
        "FILE",
        ALL,
        "原位展开 JSON 字符串数组，不可嵌套",
        "Expand an array of JSON strings in place, no nesting",
    ),
    (
        "base-url",
        "URL",
        SOURCE,
        "本地清单的原始 HTTP(S) 地址",
        "Original HTTP(S) URL of a local playlist",
    ),
    (
        "variant",
        "best|INDEX",
        SOURCE,
        "默认 best，编号从 0 开始",
        "Default best, zero-based index",
    ),
    (
        "max-height",
        "PX",
        SOURCE,
        "优先短边不超过指定像素",
        "Preferred short edge in pixels",
    ),
    (
        "compatible",
        "",
        SOURCE,
        "同分辨率优先 H.264、SDR",
        "Prefer H.264 and SDR at equal resolution",
    ),
    (
        "audio",
        "RULE",
        SOURCE,
        "默认音频，另支持 muxed:N 指定内封音轨",
        "Default audio, also muxed:N for in-band audio",
    ),
    (
        "subtitles",
        "RULE",
        SOURCE,
        "字幕，默认不选",
        "Subtitles, off by default",
    ),
    (
        "video-rule",
        "EXPR",
        SOURCE,
        "视频硬条件，如 'height<=720,codec=avc1'",
        "Video requirements, e.g. 'height<=720,codec=avc1'",
    ),
    (
        "audio-rule",
        "EXPR",
        SOURCE,
        "音轨条件，如 'lang=zh|en,?role=main,each=best'",
        "Audio, e.g. 'lang=zh|en,?role=main,each=best'",
    ),
    (
        "subtitle-rule",
        "EXPR",
        SOURCE,
        "字幕条件，如 'lang=zh,role=forced'",
        "Subtitles, e.g. 'lang=zh,role=forced'",
    ),
    (
        "period",
        "EXPR",
        SOURCE,
        "静态 DASH，如 'id!=ad' 或 'index=0'",
        "Static DASH, e.g. 'id!=ad' or 'index=0'",
    ),
    (
        "header",
        "NAME:VALUE",
        SOURCE,
        "-H 请求头，可重复",
        "-H Request header, repeatable",
    ),
    (
        "proxy",
        "system|direct|URL",
        SOURCE,
        "默认系统代理",
        "System by default",
    ),
    (
        "insecure",
        "",
        SOURCE,
        "跳过服务器证书验证",
        "Disable server certificate verification",
    ),
    (
        "attempts",
        "N",
        SOURCE,
        "每个请求最多尝试次数，默认 8",
        "Attempts per request (8)",
    ),
    (
        "retry-delay",
        "SEC",
        SOURCE,
        "首次重试延迟，默认 0.5 秒",
        "Initial retry delay (0.5 s)",
    ),
    (
        "max-retry-delay",
        "SEC",
        SOURCE,
        "退避上限，默认 15 秒",
        "Backoff cap (15 s)",
    ),
    (
        "connect-timeout",
        "SEC",
        SOURCE,
        "连接超时，默认 15 秒",
        "Connect timeout (15 s)",
    ),
    (
        "read-timeout",
        "SEC",
        SOURCE,
        "读空闲超时，默认 30 秒",
        "Read idle timeout (30 s)",
    ),
    (
        "timeout",
        "SEC",
        SOURCE,
        "单次请求超时，默认 600 秒",
        "Request timeout (600 s)",
    ),
    (
        "output",
        "FILE",
        OUTPUT,
        "-o 合并文件 .mp4 或 .mkv",
        "-o Merged .mp4 or .mkv file",
    ),
    (
        "template",
        "PATTERN",
        JOB,
        "按探测结果命名，可用 {resolution} 和 {language}",
        "Name from probe with {resolution} and {language}",
    ),
    (
        "hls",
        "DIR",
        OUTPUT,
        "导出本地 HLS，可与合并文件同时指定",
        "Local HLS, optionally alongside the merged file",
    ),
    (
        "work-dir",
        "DIR",
        JOB,
        "任务目录，重复命令续传或重试合并",
        "Reuse for resume or retrying a merge",
    ),
    (
        "keep-work-dir",
        "",
        OUTPUT,
        "成功后保留任务目录",
        "Keep work directory on success",
    ),
    (
        "overwrite",
        "",
        OUTPUT,
        "替换已有成品，默认不覆盖",
        "Replace existing output (off by default)",
    ),
    (
        "subtitle-files",
        "srt|vtt",
        OUTPUT,
        "导出独立字幕文件",
        "Save separate subtitle files",
    ),
    (
        "no-embed",
        "",
        OUTPUT,
        "不内封字幕",
        "Do not embed subtitles",
    ),
    (
        "interactive",
        "",
        JOB,
        "终端键盘选轨，q 取消，不能与选轨规则、模板或 --json 同用",
        "Terminal track picker, q to cancel. Excludes selection rules, templates and --json",
    ),
    (
        "concurrency",
        "N",
        JOB,
        "并发分片数，默认 16",
        "Concurrent segments (16)",
    ),
    (
        "speed-limit",
        "BPS",
        JOB,
        "字节/秒，默认不限，例如 1.5MiB/s",
        "Bytes/s, unlimited by default, e.g. 1.5MiB/s",
    ),
    (
        "clip",
        "START:END",
        JOB,
        "点播区间，单位秒，可省略终点",
        "VOD range in seconds, end optional",
    ),
    ("audio-only", "", JOB, "仅音频", "Audio only"),
    (
        "subtitles-only",
        "",
        JOB,
        "仅下字幕，不下音视频分片",
        "Subtitles only, skip audio/video segments",
    ),
    (
        "external-audio",
        "SPEC",
        JOB,
        "导入本地音轨 PATH[,lang=CODE][,name=TITLE][,default]，可重复",
        "Import local audio PATH[,lang=CODE][,name=TITLE][,default], repeatable",
    ),
    (
        "external-subtitle",
        "SPEC",
        JOB,
        "导入本地字幕 PATH[,lang=CODE][,name=TITLE][,default][,forced][,offset=MS]，可重复",
        "Import local subtitle PATH[,lang=CODE][,name=TITLE][,default][,forced][,offset=MS], repeatable",
    ),
    (
        "append",
        "",
        "download",
        "在已有任务目录上按轨增量补下",
        "Append new tracks to an existing work directory",
    ),
    (
        "base",
        "FILE",
        "download",
        "对已有成品文件按轨补下（视频请求为 0 字节）",
        "Supplement an existing media file (zero video bytes)",
    ),
    (
        "base-sha256",
        "HEX",
        "download",
        "核对 --base 成品的 64 位十六进制 SHA-256",
        "Expected 64-hex SHA-256 digest of --base file",
    ),
    (
        "drop-existing-subtitles",
        "",
        "download",
        "配合 --base 时不保留原成品内置字幕",
        "Drop existing embedded subtitles when using --base",
    ),
    (
        "reselect",
        "",
        JOB,
        "续传时重新选轨",
        "Reselect tracks on resume",
    ),
    ("key", "HEX", JOB, "16 字节 AES 密钥", "16-byte AES key"),
    (
        "iv",
        "HEX",
        JOB,
        "配合密钥的 16 字节向量",
        "16-byte IV with key",
    ),
    (
        "vod-only",
        "",
        "download",
        "拒绝直播，与直播参数互斥",
        "Reject live, excludes live options",
    ),
    (
        "max-duration",
        "SEC",
        JOB,
        "录制时长上限",
        "Maximum recording duration",
    ),
    (
        "from-end",
        "SEC",
        JOB,
        "距直播末尾的偏移，默认从窗口开头录",
        "Offset from live edge (default window start)",
    ),
    (
        "stall-timeout",
        "SEC",
        JOB,
        "直播停滞超时，默认 60 秒，至少三个目标时长",
        "Live stall timeout (60 s, at least three target durations)",
    ),
];

fn read(path: &str) -> Result<Value> {
    let bytes = fs::read(path).map_err(io_error("读取", path))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        invalid(format!(
            "{path}: JSON 格式错误 ({}:{})",
            e.line(),
            e.column()
        ))
    })
}

fn suggestion<'a>(word: &str, choices: impl Iterator<Item = &'a str>, prefix: &str) -> String {
    if word.len() > 40 || word.is_empty() {
        return String::new();
    }
    choices
        .map(|s| (strsim::osa_distance(word, s), s))
        .filter(|&(d, _)| d <= if word.len() >= 5 { 2 } else { 1 })
        .min()
        .map(|(_, s)| format!("，是否要用 {prefix}{s}？"))
        .unwrap_or_default()
}

fn spec(name: &str) -> Result<(&'static str, &'static str)> {
    OPTIONS
        .iter()
        .find(|o| o.0 == name)
        .map(|o| (o.1, o.2))
        .ok_or_else(|| {
            invalid(format!(
                "未知选项 --{name}{}",
                suggestion(name, OPTIONS.iter().map(|o| o.0), "--")
            ))
        })
}

fn config(path: &str, json: &mut bool) -> Result<Options> {
    let Value::Object(map) = read(path)? else {
        return Err(invalid("配置文件需要 JSON 对象"));
    };
    if map.get("json") == Some(&Value::Bool(true)) {
        *json = true;
    }
    let mut options = Options::new();
    for (name, value) in map {
        let (param, _) = spec(&name)?;
        let bad = || invalid(format!("配置项 {name} 无效"));
        if matches!(name.as_str(), "config" | "args-file" | "help" | "version") {
            return Err(bad());
        }
        let values = match value {
            Value::Bool(false) if param.is_empty() => continue,
            Value::Bool(true) if param.is_empty() => vec![],
            Value::String(s) if !param.is_empty() && !s.is_empty() => vec![s],
            Value::Number(n) if matches!(param, "N" | "BPS" | "SEC" | "PX" | "best|INDEX") => {
                vec![n.to_string()]
            }
            Value::Array(a)
                if matches!(
                    name.as_str(),
                    "header" | "external-audio" | "external-subtitle"
                ) && !a.is_empty() =>
            {
                a.iter()
                    .map(|v| v.as_str().map(String::from).ok_or_else(bad))
                    .collect::<Result<_>>()?
            }
            _ => return Err(bad()),
        };
        options.insert(name, values);
    }
    Ok(options)
}

fn expand(tokens: Vec<String>, json: &mut bool) -> Result<Vec<String>> {
    let mut iter = tokens.into_iter();
    let mut expanded = Vec::new();
    while let Some(token) = iter.next() {
        if token == "--" {
            expanded.push(token);
            expanded.extend(iter);
            break;
        }
        let path = if token == "--args-file" {
            iter.next()
                .ok_or_else(|| invalid("--args-file 缺少文件名"))?
        } else if let Some(path) = token.strip_prefix("--args-file=") {
            path.into()
        } else {
            expanded.push(token);
            continue;
        };
        let args: Vec<String> = serde_json::from_value(read(&path)?)
            .map_err(|_| invalid("参数文件需要 JSON 字符串数组"))?;
        *json |= args.iter().any(|a| a == "--json");
        if args
            .iter()
            .any(|a| a == "--args-file" || a.starts_with("--args-file="))
        {
            return Err(invalid("参数文件不可嵌套"));
        }
        expanded.extend(args);
    }
    Ok(expanded)
}

pub fn parse(json: &mut bool) -> Result<Args> {
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    if raw.is_empty() {
        return Ok(Args {
            command: String::new(),
            input: String::new(),
            options: Options::from([("help".into(), vec![])]),
        });
    }
    *json = raw.iter().any(|arg| arg == "--json");
    let tokens = raw
        .into_iter()
        .map(|v| v.into_string().map_err(|_| invalid("参数须为 UTF-8")))
        .collect::<Result<_>>()?;
    let mut tokens = expand(tokens, json)?.into_iter();
    let mut positional = Vec::new();
    let mut explicit = Options::new();
    while let Some(token) = tokens.next() {
        if token == "--" {
            positional.extend(tokens);
            break;
        }
        let (name, inline) = match token.as_str() {
            "-o" => ("output", None),
            "-H" => ("header", None),
            "-h" => ("help", None),
            t if t.starts_with("--") => t[2..]
                .split_once('=')
                .map_or((&t[2..], None), |(k, v)| (k, Some(v))),
            t if t.starts_with('-') => return Err(invalid(format!("未知选项 {t}"))),
            _ => {
                positional.push(token);
                continue;
            }
        };
        let (param, _) = spec(name)?;
        if !matches!(name, "header" | "external-audio" | "external-subtitle")
            && explicit.contains_key(name)
        {
            return Err(invalid(format!("重复选项 --{name}")));
        }
        let values = explicit.entry(name.into()).or_default();
        if !param.is_empty() {
            let value = inline
                .map(String::from)
                .or_else(|| tokens.next().filter(|s| !s.starts_with('-')))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid(format!("--{name} 需要 {param}")))?;
            values.push(value);
        } else if inline.is_some() {
            return Err(invalid(format!("--{name} 不接受值")));
        }
    }
    let mut options = match explicit.remove("config") {
        Some(v) => config(&v[0], json)?,
        None => Options::new(),
    };
    options.extend(explicit);
    *json = options.contains_key("json");
    let mut values = positional.into_iter();
    let mut command = values.next().unwrap_or_default();
    let mut input = values.next();
    if !command.is_empty()
        && !ALL
            .split_whitespace()
            .chain(["completions"])
            .any(|c| c == command)
    {
        let hint = suggestion(&command, ALL.split_whitespace().chain(["completions"]), "");
        if input.is_some() || (!hint.is_empty() && !std::path::Path::new(&command).is_file()) {
            return Err(invalid(format!("命令无效或来源多于一个{hint}")));
        }
        input = Some(std::mem::replace(&mut command, "download".into()));
    }
    if command.is_empty() && options.contains_key("base") {
        command = "download".into();
    }
    let input = input.unwrap_or_default();
    let args = Args {
        command,
        input,
        options,
    };
    if !matches!(args.get("lang"), None | Some("zh" | "en")) {
        return Err(invalid("--lang zh|en"));
    }
    if args.has("version") || (args.has("help") && args.command.is_empty()) {
        return Ok(args);
    }
    if args.command == "completions" {
        if values.next().is_some()
            || args
                .options
                .keys()
                .any(|s| !matches!(s.as_str(), "lang" | "help"))
            || (!args.has("help") && !matches!(args.input.as_str(), "bash" | "zsh" | "fish"))
        {
            return Err(invalid("hs-m3u8 completions bash|zsh|fish"));
        }
        return Ok(args);
    }
    if args.command.is_empty()
        || (!args.has("help")
            && args.input.is_empty()
            && !(args.command == "download" && args.has("base")))
        || values.next().is_some()
    {
        return Err(invalid(
            "用法 hs-m3u8 [probe|download|record] SOURCE 或 hs-m3u8 export WORKDIR -o FILE  (--help)",
        ));
    }
    for name in args.options.keys() {
        if !spec(name)?.1.split_whitespace().any(|s| s == args.command) {
            return Err(invalid(format!("{} 不接受 --{name}", args.command)));
        }
    }
    if args.has("interactive")
        && let Some(name) = [
            "json",
            "variant",
            "video-rule",
            "audio-rule",
            "subtitle-rule",
            "period",
            "max-height",
            "compatible",
            "audio",
            "subtitles",
            "template",
        ]
        .into_iter()
        .find(|name| args.has(name))
    {
        return Err(invalid(format!("--interactive 与 --{name} 互斥")));
    }
    if args.has("base") {
        if let Some(name) = [
            "template",
            "interactive",
            "append",
            "reselect",
            "audio-only",
            "subtitles-only",
            "vod-only",
            "hls",
            "max-duration",
            "from-end",
            "stall-timeout",
        ]
        .into_iter()
        .find(|name| args.has(name))
        {
            return Err(invalid(format!("--base 与 --{name} 互斥")));
        }
        if args.input.is_empty()
            && let Some(name) = [
                "audio",
                "subtitles",
                "variant",
                "video-rule",
                "audio-rule",
                "subtitle-rule",
                "period",
                "max-height",
                "compatible",
                "header",
                "base-url",
                "proxy",
                "key",
                "iv",
                "concurrency",
                "speed-limit",
                "attempts",
                "retry-delay",
                "timeout",
            ]
            .into_iter()
            .find(|name| args.has(name))
        {
            return Err(invalid(format!("未提供来源清单时不能使用 --{name}")));
        }
    }
    Ok(args)
}

impl Args {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.options.get(name)?.first().map(String::as_str)
    }
    pub fn has(&self, name: &str) -> bool {
        self.options.contains_key(name)
    }
    pub fn headers(&self) -> impl Iterator<Item = &String> {
        self.options.get("header").into_iter().flatten()
    }
    pub fn external_audio(&self) -> impl Iterator<Item = &String> {
        self.options.get("external-audio").into_iter().flatten()
    }
    pub fn external_subtitles(&self) -> impl Iterator<Item = &String> {
        self.options.get("external-subtitle").into_iter().flatten()
    }

    pub fn help(&self) -> String {
        let en = self.get("lang") == Some("en");
        let command = self.command.as_str();
        let example = match command {
            "probe" => "hs-m3u8 probe ./test.mpd --audio zh --json",
            "download" => "hs-m3u8 download ./list.m3u8 -o movie.mkv --speed-limit 2MiB/s",
            "record" => {
                "hs-m3u8 record ./live.m3u8 --max-duration 60 --work-dir capture --keep-work-dir"
            }
            "export" => "hs-m3u8 export capture -o replay.mp4",
            "completions" => {
                return "hs-m3u8 completions bash|zsh|fish\nhs-m3u8 completions bash > hs-m3u8.bash"
                    .into();
            }
            _ => "hs-m3u8 ./list.m3u8\nhs-m3u8 download --help\nhs-m3u8 probe --help --lang en",
        };
        let mut s = String::new();
        if command.is_empty() {
            s.push_str(if en {
                "Download HLS or DASH from an HTTP(S) URL or local manifest.\n"
            } else {
                "传入 HTTP(S) 地址或本地 HLS、DASH 清单即可下载。\n"
            });
            s.push_str("hs-m3u8 [download] SOURCE [-o FILE]\nhs-m3u8 probe SOURCE\nhs-m3u8 record SOURCE [-o FILE]\nhs-m3u8 export WORKDIR -o FILE\nhs-m3u8 completions bash|zsh|fish\n");
            s.push_str(if en {"\nDefault MP4 in this directory. No overwrite. Repeat to resume.\nAdd --interactive to choose tracks or --json for scripts.\n"} else {"\n默认在当前目录保存 MP4，不覆盖成品。中断后重复命令续传。\n键盘选轨加 --interactive，脚本用 --json。各命令加 --help 查看选项。\n"});
        } else {
            let input = if command == "export" {
                "WORKDIR (-o FILE | --hls DIR)"
            } else {
                "SOURCE"
            };
            s.push_str(&format!("hs-m3u8 {command} {input} [OPTIONS]\n"));
        }
        s.push_str(if en { "\nExamples\n" } else { "\n示例\n" });
        s.push_str(example);
        s.push('\n');
        if command == "download" || command == "record" {
            s.push_str(if en {
                "Default MP4 in the current directory. Repeat to resume. Ctrl+C cancels.\n"
            } else {
                "默认在当前目录生成 MP4。重复命令续传，Ctrl+C 取消。\n"
            });
            if command == "record" {
                s.push_str(if en {
                    "During live recording press Ctrl+C once to stop and save, twice to cancel.\n"
                } else {
                    "直播录制中按一次 Ctrl+C 停止并写出，再按取消。\n"
                });
            }
        }
        if command == "export" {
            s.push_str(if en {
                "Offline export of a saved live recording.\n"
            } else {
                "只离线写出已有的直播录制。\n"
            });
        }
        for (group, title) in [
            (
                SOURCE,
                if en {
                    "Input and tracks"
                } else {
                    "输入与选轨"
                },
            ),
            (
                JOB,
                if en {
                    "Download and recording"
                } else {
                    "下载与录制"
                },
            ),
            (OUTPUT, if en { "Output" } else { "输出" }),
            (ALL, if en { "General" } else { "通用" }),
        ] {
            if !group.split_whitespace().any(|c| c == command) {
                continue;
            }
            s.push_str(&format!("\n{title}\n"));
            for &(name, param, scope, zh, english) in OPTIONS {
                if scope == group || (group == JOB && scope == command) {
                    let option = format!("--{name} {param}");
                    s.push_str(&format!(
                        "  {option:26} {}\n",
                        if en { english } else { zh }
                    ));
                }
            }
            if group == SOURCE {
                s.push_str(if en {
                    "\nEXPR  Comma means AND, | lists alternatives. Prefix ? to prefer or ! to exclude.\nUse = != < <= > >=. No match exits 2. Use each=best|N|all per language, take=best|N|all overall.\nid index name lang codec role channels resolution width height fps bitrate (bit/s) duration (s)\nRoles  main dub commentary description forced. Use one syntax per audio or subtitle group.\n"
                }else{
                    "\nEXPR  逗号分隔条件，| 表示任选，前缀 ? 表示偏好，! 表示排除。硬条件无匹配时退出 2。\n可用 = != < <= > >=。每种语言加 each=best|N|all，总数用 take=best|N|all。\nid index name lang codec role channels resolution width height fps bitrate（bit/s）duration（秒）\n角色 main 主声、dub 配音、commentary 解说、description 口述影像、forced 强制字幕。\n同类音轨或字幕的 EXPR 与 RULE 互斥。\n"
                });
                s.push_str("\nRULE  default | none | all | index:0,2 | lang:en,zh | first:zh,en | require:en,zh\n");
                s.push_str(if en {
                    "zh,en = first:zh,en (one in preference order). lang selects all matches.\nNo match for first/lang uses default audio or no subtitles.\nrequire matches exact tags in a declared group. Without an audio group,\nin-band audio is checked at merge. Choose muxed:N by audio order from 0.\n--variant excludes --compatible and --max-height. The short-edge limit is\na preference. If all exceed it the smallest wins. Unknown sizes impose no cap.\n"
                } else {
                    "zh,en 等于 first:zh,en，按顺序取一条。lang 取所有匹配项。\nfirst 和 lang 未命中时音频取默认，字幕不选。require 在声明组内精确匹配语言。\n无音频组时内封音频到合并时才能核实，muxed:N 只数输入中的音频，从 0 起。\n--variant 与 --compatible、--max-height 互斥。短边上限是偏好，全部超过时取最小，均未声明时不限。\n"
                });
            }
            if group == JOB {
                s.push_str(if en {"K/M/G = decimal KB/MB/GB per second. 1MiB/s = 1048576 B/s. 8Mbps = 1MB/s.\n--template excludes -o. --audio-only excludes --hls and --audio none.\n"}else{"K/M/G 按十进制 KB/MB/GB 每秒计。1MiB/s = 1048576 B/s，8Mbps = 1MB/s。\n--template 与 -o 互斥。--audio-only 与 --hls、--audio none 互斥。\n"});
            }
        }
        s.push_str(if en {
            "\nExit codes  0 success, 1 failure, 2 invalid request, 3 retryable, 130 cancelled"
        } else {
            "\n退出码  0 成功，1 失败，2 请求无效，3 可重试，130 已取消"
        });
        s
    }

    pub fn completions(&self) -> String {
        let commands = format!("{ALL} completions");
        let mut words = commands.clone();
        words.push_str(" -h -H -o");
        for &(name, ..) in OPTIONS {
            words.push_str(&format!(" --{name}"));
        }
        match self.input.as_str() {
            "bash" => format!("complete -o default -W '{words}' hs-m3u8"),
            "zsh" => format!(
                r#"_hs_m3u8() {{
    local -a candidates
    candidates=({words})
    if [[ $words[2] == completions ]]; then candidates=(bash zsh fish); fi
    _alternative 'options:options:compadd -- $candidates' 'files:files:_files'
}}
compdef _hs_m3u8 hs-m3u8"#
            ),
            "fish" => {
                let mut s = format!(
                    "complete -c hs-m3u8 -n '__fish_use_subcommand' -a '{commands}'\ncomplete -c hs-m3u8 -n '__fish_seen_subcommand_from completions' -a 'bash zsh fish'"
                );
                for &(name, param, ..) in OPTIONS {
                    let suffix = if param.is_empty() { "" } else { " -r" };
                    s.push_str(&format!("\ncomplete -c hs-m3u8 -l {name}{suffix}"));
                }
                s
            }
            _ => unreachable!("解析时已限制补全支持的 Shell"),
        }
    }
}
