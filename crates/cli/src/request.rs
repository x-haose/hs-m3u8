use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use h::hls::{RenditionChoice, Renditions, VariantChoice, VariantOrder, VariantPreference};
use h::{Engine, JobRequest, MergedFile, OutputOptions, Source, Target, Url};
use hs_m3u8_core as h;

use crate::args::Args;
use crate::{Result, invalid, io_error};

pub enum Task {
    Probe(Box<h::Probe>),
    Job(h::Job),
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

fn renditions(s: &str) -> Result<Renditions> {
    match s {
        "default" => return Ok(Renditions::Default),
        "all" => return Ok(Renditions::All),
        "none" => return Ok(Renditions::None),
        _ => (),
    }
    let bad = || invalid("音轨或字幕选择规则无效");
    let (kind, values) = s.split_once(':').ok_or_else(bad)?;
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
        source.preference.audio =
            Renditions::These(selected.audio.iter().map(h::AudioInfo::choice).collect());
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
        if let Some(path) = self.get("metadata") {
            let path = std::path::absolute(path).map_err(io_error("定位", path))?;
            if path.starts_with(output.resolved_work_dir()?)
                || [
                    output.target.file().map(|f| f.path.as_path()),
                    output.target.hls(),
                ]
                .into_iter()
                .flatten()
                .map(|p| std::path::absolute(p).map_err(io_error("定位", p)))
                .collect::<Result<Vec<_>>>()?
                .iter()
                .any(|p| path.starts_with(p))
            {
                return Err(invalid("元数据路径与任务目录或输出冲突"));
            }
        }
        Ok(output)
    }

    fn job(&self, s: Source, out: OutputOptions) -> Result<JobRequest> {
        let mut req = JobRequest::new(s, out);
        self.set("concurrency", &mut req.concurrency)?;
        req.speed_limit = self
            .get("speed-limit")
            .map(|v| parse("speed-limit", v))
            .transpose()?;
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
            return engine.merge_recorded(self.output(name)?).map(Task::Job);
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
        let expanded;
        if self.command == "probe" || self.has("template") {
            if name.is_some() {
                return Err(invalid("--template 与 -o 冲突"));
            }
            let probe = if local {
                engine.probe_local(&s, base.clone()).await?
            } else {
                engine.probe(&s).await?
            };
            let Some(pattern) = self.get("template") else {
                return Ok(Task::Probe(Box::new(probe)));
            };
            let master = probe
                .master
                .ok_or_else(|| invalid("命名模板需要主清单中的轨道信息"))?;
            expanded = expand(pattern, &master.selected, &mut s)?;
            name = Some(&expanded);
        }
        let req = self.job(s, self.output(name)?)?;
        if local {
            engine.start_local(req, base)
        } else {
            engine.start(req)
        }
        .map(Task::Job)
    }
}
