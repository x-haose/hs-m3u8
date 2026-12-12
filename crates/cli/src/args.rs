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
        "视频版本，编号从 0 开始",
        "Variant, zero-based index",
    ),
    (
        "max-height",
        "PX",
        SOURCE,
        "优先选择不超过此高度的版本",
        "Prefer variants up to this height",
    ),
    (
        "compatible",
        "",
        SOURCE,
        "优先选择兼容性较好的编码",
        "Prefer compatible codecs",
    ),
    (
        "audio",
        "RULE",
        SOURCE,
        "音频，另支持 muxed:N 指定内封音轨",
        "Audio, also muxed:N for in-band audio",
    ),
    (
        "subtitles",
        "RULE",
        SOURCE,
        "字幕，默认不选",
        "Subtitles, off by default",
    ),
    (
        "header",
        "NAME:VALUE",
        SOURCE,
        "-H 请求头，可重复",
        "-H Request header, repeatable",
    ),
    ("proxy", "system|direct|URL", SOURCE, "代理", "Proxy"),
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
        "每个请求最多尝试次数",
        "Attempts per request",
    ),
    (
        "retry-delay",
        "SEC",
        SOURCE,
        "首次重试延迟",
        "Initial retry delay",
    ),
    (
        "max-retry-delay",
        "SEC",
        SOURCE,
        "最大重试延迟",
        "Maximum retry delay",
    ),
    (
        "connect-timeout",
        "SEC",
        SOURCE,
        "连接超时",
        "Connect timeout",
    ),
    (
        "read-timeout",
        "SEC",
        SOURCE,
        "读空闲超时",
        "Read idle timeout",
    ),
    ("timeout", "SEC", SOURCE, "单次请求超时", "Request timeout"),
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
        "替换已有成品",
        "Replace existing output",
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
    ("concurrency", "N", JOB, "并发分片数", "Concurrent segments"),
    (
        "speed-limit",
        "BPS",
        JOB,
        "限速，字节/秒",
        "Bytes per second",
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
        "拒绝直播",
        "Reject live playlists",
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
        "距直播窗口末尾的开始偏移",
        "Start this far before the live edge",
    ),
    (
        "stall-timeout",
        "SEC",
        JOB,
        "直播停滞超时",
        "Live stall timeout",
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

fn spec(name: &str) -> Result<(&'static str, &'static str)> {
    OPTIONS
        .iter()
        .find(|o| o.0 == name)
        .map(|o| (o.1, o.2))
        .ok_or_else(|| invalid(format!("未知选项 --{name}")))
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
            Value::Array(a) if name == "header" && !a.is_empty() => a
                .iter()
                .map(|v| v.as_str().map(String::from).ok_or_else(bad))
                .collect::<Result<_>>()?,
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
        if name != "header" && explicit.contains_key(name) {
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
    let mut values = positional.into_iter();
    let command = values.next().unwrap_or_default();
    let input = values.next().unwrap_or_default();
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
    if !ALL.split_whitespace().any(|c| c == args.command)
        || (!args.has("help") && args.input.is_empty())
        || values.next().is_some()
    {
        return Err(invalid(
            "hs-m3u8 probe|download|record SOURCE / export WORKDIR  (--help)",
        ));
    }
    for name in args.options.keys() {
        if !spec(name)?.1.split_whitespace().any(|s| s == args.command) {
            return Err(invalid(format!("{} 不接受 --{name}", args.command)));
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

    pub fn help(&self) -> String {
        let en = self.get("lang") == Some("en");
        let mut s = String::from(
            "hs-m3u8 probe SOURCE\nhs-m3u8 download SOURCE -o FILE\nhs-m3u8 record SOURCE -o FILE\nhs-m3u8 export WORKDIR -o FILE\n\n",
        );
        s.push_str(if en {"SOURCE = HTTP(S) URL or local HLS/DASH manifest. Retry with the same work directory.\nCtrl+C cancels. During live recording with record it stops and saves. Export works offline for recordings.\n"} else {"SOURCE 为 HTTP(S) 地址或本地 HLS/DASH 清单，重试时复用任务目录。\nCtrl+C 取消任务，record 录制中按一次停止并写出。export 离线导出已有录制。\n"});
        s.push_str("RULE = default | none | all | index:0,2 | lang:en,zh | first:en,zh | require:en,zh\n\n");
        for &(name, param, scope, zh, english) in OPTIONS {
            if self.command.is_empty() || scope.split_whitespace().any(|c| c == self.command) {
                let option = format!("--{name} {param}");
                s.push_str(&format!(
                    "  {option:30} {}\n",
                    if en { english } else { zh }
                ));
            }
        }
        s.push_str(if en {
            "\nExit codes  0 success, 1 failure, 2 invalid request, 3 retryable, 130 cancelled"
        } else {
            "\n退出码  0 成功，1 失败，2 请求无效，3 可重试，130 已取消"
        });
        s
    }
}
