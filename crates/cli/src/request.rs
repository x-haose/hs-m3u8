use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use h::hls::{RenditionChoice, Renditions, VariantChoice, VariantOrder, VariantPreference};
use h::{Engine, JobRequest, MergedFile, OutputOptions, Source, Target, Url};
use hs_m3u8_core as h;
use sha2::{Digest, Sha256};

use crate::args::Args;
use crate::{Result, invalid, io_error};

pub enum Task {
    Probe(Box<h::Probe>),
    Download(Box<JobRequest>, Option<Url>),
    Export(Box<OutputOptions>),
}

fn parse<T: FromStr>(name: &str, s: &str) -> Result<T> {
    s.parse().map_err(|_| invalid(format!("--{name} 的值无效")))
}

fn seconds(s: &str) -> Result<Duration> {
    let bad = || invalid("秒数应为非负有限数，最大 4294967295");
    let d = Duration::try_from_secs_f64(s.parse().map_err(|_| bad())?).map_err(|_| bad())?;
    if d > Duration::from_secs(u32::MAX.into()) {
        return Err(bad());
    }
    Ok(d)
}

fn speed(s: &str) -> Result<NonZeroU64> {
    let bad = || invalid("--speed-limit 须为正整数 B/s 或带单位的速率，例如 500K、1.5MiB/s、8Mbps");
    if let Ok(n) = s.parse::<NonZeroU64>() {
        return Ok(n);
    }
    let at = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .ok_or_else(bad)?;
    let (number, unit) = s.split_at(at);
    let (whole, frac) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty()
        || number.ends_with('.')
        || !frac.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 9
    {
        return Err(bad());
    }
    let scale: u128 = match unit {
        "B" | "B/s" | "Bps" => 1,
        "K" | "k" | "KB" | "kB" | "KB/s" | "kB/s" | "KBps" => 1000,
        "M" | "MB" | "MB/s" | "MBps" => 1_000_000,
        "G" | "GB" | "GB/s" | "GBps" => 1_000_000_000,
        "KiB" | "KiB/s" => 1024,
        "MiB" | "MiB/s" => 1024 * 1024,
        "GiB" | "GiB/s" => 1024 * 1024 * 1024,
        "kbps" | "Kbps" | "kb/s" | "Kb/s" => 125,
        "Mbps" | "Mb/s" => 125_000,
        "Gbps" | "Gb/s" => 125_000_000,
        _ => return Err(bad()),
    };
    let n = format!("{whole}{frac}")
        .parse::<u128>()
        .map_err(|_| bad())?
        .checked_mul(scale)
        .ok_or_else(bad)?;
    let divisor = 10u128.pow(frac.len() as u32);
    if !n.is_multiple_of(divisor) {
        return Err(bad());
    }
    NonZeroU64::new((n / divisor).try_into().map_err(|_| bad())?).ok_or_else(bad)
}

// 只把路径末段中适合跨平台显示的字符写入文件名。摘要区分不同目录、查询参数和本地清单的远程基准。
fn automatic(url: &Url, base: Option<&Url>) -> String {
    let tail = url
        .path_segments()
        .and_then(|mut parts| parts.next_back())
        .unwrap_or_default();
    let decoded = percent_encoding::percent_decode_str(tail).decode_utf8_lossy();
    let stem = decoded
        .rsplit_once('.')
        .map_or(decoded.as_ref(), |(name, _)| name);
    let clean: String = stem
        .chars()
        .take(28)
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim_matches(['-', '_']);
    let name = if clean.is_empty() { "video" } else { clean };
    let mut hash = Sha256::new();
    for u in std::iter::once(url).chain(base) {
        if u.scheme() == "file"
            && let Ok(path) = u.to_file_path()
        {
            hash.update(path.as_os_str().as_encoded_bytes());
        } else {
            let mut u = u.clone();
            u.set_fragment(None);
            hash.update(u.as_str().as_bytes());
        }
        hash.update([0]);
    }
    let digest = hash.finalize();
    let id = u64::from_be_bytes(digest[..8].try_into().expect("SHA-256 摘要有 32 字节"));
    format!("{name}-{id:016x}.mp4")
}

fn renditions(s: &str) -> Result<Renditions> {
    match s {
        "default" => return Ok(Renditions::Default),
        "all" => return Ok(Renditions::All),
        "none" => return Ok(Renditions::None),
        _ => (),
    }
    let bad = || invalid("音轨或字幕规则无效，可用 zh、first:zh,en、index:0,2、all 或 none");
    let (kind, values) = match s.split_once(':') {
        Some(pair) => pair,
        None => {
            for tag in s.split(',') {
                let mut parts = tag.split(['-', '_']);
                let primary = parts.next().expect("split 至少一段");
                if !(2..=3).contains(&primary.len())
                    || !primary.bytes().all(|b| b.is_ascii_alphabetic())
                    || parts.any(|p| {
                        !(1..=8).contains(&p.len()) || !p.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
                {
                    return Err(bad());
                }
            }
            ("first", s)
        }
    };
    let parts: Vec<String> = values.split(',').map(String::from).collect();
    if parts.iter().any(|s| s.trim().is_empty()) {
        return Err(bad());
    }
    Ok(match kind {
        "lang" => Renditions::Languages(parts),
        "first" => Renditions::FirstLanguage(parts),
        "require" => Renditions::These(parts.into_iter().map(RenditionChoice::Language).collect()),
        "index" => Renditions::These(
            parts
                .iter()
                .map(|s| s.parse().map(RenditionChoice::Index).map_err(|_| bad()))
                .collect::<Result<_>>()?,
        ),
        "muxed" => Renditions::Muxed(values.parse().map_err(|_| bad())?),
        _ => return Err(bad()),
    })
}

fn hex(s: &str) -> Result<[u8; 16]> {
    let bad = || invalid("密钥和 IV 须各为 32 个十六进制字符");
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut bytes = [0; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(bytes)
}

fn file(name: &str) -> Result<MergedFile> {
    let path = PathBuf::from(name);
    let container = match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp4") => h::remux::Container::Mp4,
        Some("mkv") => h::remux::Container::Matroska,
        _ => return Err(invalid("合并文件后缀应为 .mp4 或 .mkv")),
    };
    Ok(MergedFile { path, container })
}

fn expand(pattern: &str, selected: &h::Selected, source: &mut Source) -> Result<String> {
    let mut name = pattern.to_owned();
    source.preference.variant = selected.variant.choice();
    if name.contains("{resolution}") {
        let r = selected
            .variant
            .resolution
            .ok_or_else(|| invalid("清单未声明分辨率"))?;
        name = name.replace("{resolution}", &format!("{}x{}", r.width, r.height));
    }
    if name.contains("{language}") {
        if selected.audio.is_empty() || selected.muxed_audio {
            return Err(invalid("语言模板需要独立音轨及其语言声明"));
        }
        let languages = selected
            .audio
            .iter()
            .map(|a| {
                a.language
                    .as_deref()
                    .filter(|s| {
                        !s.is_empty()
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    })
                    .ok_or_else(|| invalid("音轨语言缺失或不适合作为文件名"))
            })
            .collect::<Result<Vec<_>>>()?;
        name = name.replace("{language}", &languages.join("+"));
        // All 也控制每个独立输入内部的取流方式，逐项指定会只取每个输入的第一路。
        if source.rules.audio.is_none() && source.preference.audio != Renditions::All {
            source.preference.audio =
                Renditions::These(selected.audio.iter().map(h::AudioInfo::choice).collect());
        }
    }
    if name.contains(['{', '}']) {
        return Err(invalid("未知的命名模板变量"));
    }
    Ok(name)
}

impl Args {
    fn set<T: FromStr>(&self, name: &str, field: &mut T) -> Result<()> {
        if let Some(value) = self.get(name) {
            *field = parse(name, value)?;
        }
        Ok(())
    }
    fn time(&self, name: &str, field: &mut Duration) -> Result<()> {
        if let Some(value) = self.get(name) {
            *field = seconds(value)?;
        }
        Ok(())
    }
    fn source(&self) -> Result<Source> {
        let url = if self.input.contains("://") && !Path::new(&self.input).is_absolute() {
            Url::parse(&self.input).map_err(|_| invalid("清单地址无效"))?
        } else {
            let path = std::path::absolute(&self.input).map_err(io_error("定位", &self.input))?;
            Url::from_file_path(path).map_err(|_| invalid("本地清单路径无效"))?
        };
        let mut s = Source::new(url);
        let http = &mut s.http;
        for header in self.headers() {
            let (k, v) = header
                .split_once(':')
                .ok_or_else(|| invalid("--header NAME:VALUE"))?;
            http.headers.push((k.trim().into(), v.trim().into()));
        }
        if let Some(proxy) = self.get("proxy") {
            http.proxy = match proxy {
                "direct" => h::Proxy::Direct,
                "system" => h::Proxy::System,
                s => h::Proxy::Url(parse("proxy", s)?),
            };
        }
        http.insecure = self.has("insecure");
        self.set("attempts", &mut http.retry.attempts)?;
        self.time("retry-delay", &mut http.retry.base_delay)?;
        self.time("max-retry-delay", &mut http.retry.max_delay)?;
        self.time("connect-timeout", &mut http.timeouts.connect)?;
        self.time("read-timeout", &mut http.timeouts.read_idle)?;
        self.time("timeout", &mut http.timeouts.request)?;
        for (legacy, rule) in [("audio", "audio-rule"), ("subtitles", "subtitle-rule")] {
            if self.has(legacy) && self.has(rule) {
                return Err(invalid(format!("--{legacy} 与 --{rule} 互斥")));
            }
        }
        s.rules = h::TrackRules::parse(
            self.get("video-rule"),
            self.get("audio-rule"),
            self.get("subtitle-rule"),
            self.get("period"),
        )?;
        let pref = &mut s.preference;
        if self.has("compatible") || self.has("max-height") {
            if self.has("variant") {
                return Err(invalid("--variant 与 --max-height 或 --compatible 冲突"));
            }
            let max_height = self
                .get("max-height")
                .map(|v| parse("max-height", v))
                .transpose()?;
            let order = if self.has("compatible") {
                VariantOrder::Compatibility
            } else {
                VariantOrder::Quality
            };
            pref.variant = VariantChoice::Preferred(VariantPreference { max_height, order });
        } else if let Some(v) = self.get("variant")
            && v != "best"
        {
            pref.variant = VariantChoice::Index(parse("variant", v)?);
        }
        if let Some(v) = self.get("audio") {
            pref.audio = renditions(v)?;
        }
        if let Some(v) = self.get("subtitles") {
            pref.subtitles = renditions(v)?;
        }
        Ok(s)
    }

    fn output(&self, name: Option<&str>) -> Result<OutputOptions> {
        let target = match (
            name.map(file).transpose()?,
            self.get("hls").map(PathBuf::from),
        ) {
            (Some(file), Some(hls)) => Target::Both { file, hls },
            (Some(file), None) => Target::File(file),
            (None, Some(hls)) => Target::Hls(hls),
            (None, None) => return Err(invalid("缺少 -o FILE 或 --hls DIR")),
        };
        let mut output = OutputOptions::new(target);
        output.work_dir = if self.command == "export" {
            Some(self.input.clone().into())
        } else {
            self.get("work-dir").map(PathBuf::from)
        };
        output.keep_work_dir = self.has("keep-work-dir");
        output.overwrite = self.has("overwrite");
        if self.has("no-embed") {
            output.subtitles.embed = false;
        }
        if let Some(fmt) = self.get("subtitle-files") {
            output.subtitles.files = Some(match fmt {
                "srt" => h::SubtitleFileFormat::Srt,
                "vtt" => h::SubtitleFileFormat::WebVtt,
                _ => return Err(invalid("--subtitle-files srt|vtt")),
            });
        }
        Ok(output)
    }

    fn job(&self, s: Source, out: OutputOptions) -> Result<JobRequest> {
        let mut req = JobRequest::new(s, out);
        self.set("concurrency", &mut req.concurrency)?;
        req.speed_limit = self.get("speed-limit").map(speed).transpose()?;
        req.audio_only = self.has("audio-only");
        req.reselect = self.has("reselect");
        if let Some(k) = self.get("key") {
            req.key = Some(h::KeyOverride {
                key: hex(k)?,
                iv: self.get("iv").map(hex).transpose()?,
            });
        } else if self.has("iv") {
            return Err(invalid("--iv 需要 --key"));
        }
        if let Some(clip) = self.get("clip") {
            let (start, end) = clip
                .split_once(':')
                .ok_or_else(|| invalid("--clip START:END"))?;
            req.clip = Some(h::Clip {
                start: seconds(start)?,
                end: if end.is_empty() {
                    None
                } else {
                    Some(seconds(end)?)
                },
            });
        }
        if self.has("vod-only") {
            if ["max-duration", "stall-timeout", "from-end"]
                .iter()
                .any(|name| self.has(name))
            {
                return Err(invalid("--vod-only 与直播参数冲突"));
            }
            req.live = None;
        } else if let Some(opts) = &mut req.live {
            opts.max_duration = self.get("max-duration").map(seconds).transpose()?;
            if let Some(offset) = self.get("from-end") {
                opts.start = h::LiveStart::FromEnd(seconds(offset)?);
            }
            self.time("stall-timeout", &mut opts.stall_timeout)?;
        }
        Ok(req)
    }

    pub async fn prepare(&self, engine: &Engine) -> Result<Task> {
        let mut name = self.get("output");
        if self.command == "export" {
            return Ok(Task::Export(Box::new(self.output(name)?)));
        }
        let mut s = self.source()?;
        let local = s.url.scheme() == "file";
        let base = self
            .get("base-url")
            .map(|v| parse("base-url", v))
            .transpose()?;
        if !local && base.is_some() {
            return Err(invalid("--base-url 仅适用于本地清单"));
        }
        if self.command == "probe" {
            let probe = if local {
                engine.probe_local(&s, base).await?
            } else {
                engine.probe(&s).await?
            };
            return Ok(Task::Probe(Box::new(probe)));
        }
        let expanded;
        let mut expected_audio = None;
        let mut expected_resolution = None;
        if self.has("template") || self.has("interactive") {
            if self.has("template") && name.is_some() {
                return Err(invalid("--template 与 -o 冲突"));
            }
            let tracks = if s.rules.needs_duration() {
                if local {
                    engine.probe_local(&s, base.clone()).await?.master
                } else {
                    engine.probe(&s).await?.master
                }
            } else if local {
                engine.list_tracks_local(&s, base.clone()).await?
            } else {
                engine.list_tracks(&s).await?
            };
            if let Some(pattern) = self.get("template") {
                let master = tracks.ok_or_else(|| invalid("命名模板需要主清单中的轨道信息"))?;
                expanded = expand(pattern, &master.selected, &mut s)?;
                name = Some(&expanded);
                if pattern.contains("{resolution}") {
                    expected_resolution = master.selected.variant.resolution;
                }
                if pattern.contains("{language}") {
                    expected_audio = Some(master.selected.audio);
                }
            } else {
                s.preference = crate::tracks::choose(
                    tracks.as_ref(),
                    self.has("audio-only"),
                    name.is_none() && self.has("hls"),
                )
                .await?;
            }
        }
        let generated;
        if name.is_none() && !self.has("hls") {
            generated = automatic(&s.url, base.as_ref());
            name = Some(&generated);
        }
        let mut req = self.job(s, self.output(name)?)?;
        req.expected_audio = expected_audio;
        req.expected_resolution = expected_resolution;
        Ok(Task::Download(Box::new(req), base))
    }
}

#[cfg(test)]
mod tests {
    use super::speed;

    #[test]
    fn exact_whole_bytes_per_second() {
        for (s, n) in [
            ("1.5MiB/s", 1572864),
            ("2M", 2000000),
            ("8Mbps", 1000000),
            ("0.001KB", 1),
            ("18446744073709551615", u64::MAX),
        ] {
            assert_eq!(speed(s).unwrap().get(), n);
        }
        for s in [
            "0",
            "1.2",
            "1.1B/s",
            "0.001KiB",
            "KiB",
            "-1M",
            "2MBits",
            "1e3",
            "18446744073709551616B",
            "999999999999999999999999999999999G",
        ] {
            assert!(speed(s).is_err(), "{s}");
        }
    }
}
