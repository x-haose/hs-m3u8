//! 主播放列表：变体（EXT-X-STREAM-INF）与 rendition（EXT-X-MEDIA）。

use url::Url;

use crate::line::{Attributes, LineKind, lines};
use crate::{Malformed, SyntaxError, parse_u64, resolve};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterPlaylist {
    /// 按出现顺序
    pub variants: Vec<Variant>,
    pub renditions: Vec<Rendition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variant {
    /// DASH 的 Label 与 Role
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub uri: Url,
    /// BANDWIDTH，bit/s；规范要求必填，缺失时为 None
    pub bandwidth: Option<u64>,
    pub resolution: Option<Resolution>,
    /// CODECS 拆开后的各项，如 `avc1.640028`、`mp4a.40.2`
    pub codecs: Vec<String>,
    /// FRAME-RATE，千分之一帧每秒（如 29970）；没写或写得不是数时为 None
    pub frame_rate: Option<u32>,
    /// VIDEO-RANGE 原样，如 `SDR`、`HLG`、`PQ`；没写时为 None，即 SDR
    pub video_range: Option<String>,
    /// AUDIO 属性：引用的音频 rendition 组
    pub audio: Option<String>,
    /// SUBTITLES 属性：引用的字幕 rendition 组
    pub subtitles: Option<String>,
    /// STABLE-VARIANT-ID：跨两次拉取主播放列表标识同一条流，稳定 ID 相同的流内容相同；原样保留，不核对规范限定的字符集
    pub stable_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendition {
    /// DASH 的编码，或 HLS 引用组的变体中能唯一确定的编码
    pub codecs: Vec<String>,
    /// DASH Role 或 HLS CHARACTERISTICS。强制字幕另见 forced
    pub roles: Vec<String>,
    pub kind: RenditionKind,
    pub group: String,
    /// NAME；规范要求必填，缺失时为 None
    pub name: Option<String>,
    pub language: Option<String>,
    pub default: bool,
    /// AUTOSELECT=YES：没有明确选择时播放器可按系统语言自动选它
    pub autoselect: bool,
    /// FORCED=YES：只含画面里外语对白等必须显示的内容的字幕（只对 SUBTITLES 有意义）
    pub forced: bool,
    /// CHANNELS 原样，如 `2`、`6`、`16/JOC`（只对 AUDIO 有意义）
    pub channels: Option<String>,
    /// 码率，bit/s；HLS 不写，为 None（DASH 的写）
    pub bandwidth: Option<u64>,
    /// 同一组里有内容相同而码率更高的一条（DASH 的一条音频常有几种码率）：按语言或自动选择时不考虑，
    /// 按下标或身份指定才选得到。HLS 没有这种关系，为 false
    pub alternate: bool,
    /// None 表示该 rendition 的媒体混在变体流里
    pub uri: Option<Url>,
    /// STABLE-RENDITION-ID，含义同 [`Variant::stable_id`]
    pub stable_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenditionKind {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

pub(crate) fn parse(text: &str, url: &Url) -> Result<MasterPlaylist, Malformed> {
    let mut playlist = MasterPlaylist {
        variants: Vec::new(),
        renditions: Vec::new(),
    };
    // 已读到 EXT-X-STREAM-INF、等待其 URI 行：(行号, 属性)
    let mut pending: Option<(usize, StreamInf)> = None;

    for line in lines(text).skip(1) {
        let at = |kind| Malformed::Syntax {
            line: line.number,
            kind,
        };
        match line.kind {
            LineKind::Tag { name, value } => match name.as_str() {
                "EXT-X-STREAM-INF" => {
                    if let Some((line, _)) = pending {
                        return Err(stream_inf_without_uri(line));
                    }
                    let value = value.ok_or(at(SyntaxError::MissingValue {
                        tag: "EXT-X-STREAM-INF",
                    }))?;
                    pending = Some((line.number, parse_stream_inf(value).map_err(at)?));
                }
                "EXT-X-MEDIA" => {
                    let value =
                        value.ok_or(at(SyntaxError::MissingValue { tag: "EXT-X-MEDIA" }))?;
                    playlist
                        .renditions
                        .push(parse_media(value, url).map_err(at)?);
                }
                _ => {}
            },
            LineKind::Uri(uri) => {
                let (_, info) = pending.take().ok_or(at(SyntaxError::UriWithoutInfo {
                    expected: "EXT-X-STREAM-INF",
                }))?;
                playlist.variants.push(Variant {
                    name: None,
                    roles: vec![],
                    uri: resolve(url, uri).map_err(at)?,
                    bandwidth: info.bandwidth,
                    resolution: info.resolution,
                    codecs: info.codecs,
                    frame_rate: info.frame_rate,
                    video_range: info.video_range,
                    audio: info.audio,
                    subtitles: info.subtitles,
                    stable_id: info.stable_id,
                });
            }
        }
    }
    if let Some((line, _)) = pending {
        return Err(stream_inf_without_uri(line));
    }
    // CODECS 列出整组的编码，不能把不同语言或不同声道的编码都算到同一条上。
    let mut groups = std::collections::HashMap::new();
    for v in &playlist.variants {
        for codec in &v.codecs {
            let (kind, group) = match crate::CodecKind::of(codec) {
                crate::CodecKind::Video => continue,
                crate::CodecKind::Audio => (RenditionKind::Audio, &v.audio),
                crate::CodecKind::Subtitles => (RenditionKind::Subtitles, &v.subtitles),
            };
            if let Some(group) = group {
                let known = groups.entry((kind, group)).or_insert(Some(codec));
                if known.is_some_and(|c| !c.eq_ignore_ascii_case(codec)) {
                    *known = None;
                }
            }
        }
    }
    for r in &mut playlist.renditions {
        if let Some(&Some(codec)) = groups.get(&(r.kind, &r.group)) {
            r.codecs.push(codec.clone());
        }
    }
    Ok(playlist)
}

fn stream_inf_without_uri(line: usize) -> Malformed {
    Malformed::Syntax {
        line,
        kind: SyntaxError::InfoWithoutUri {
            tag: "EXT-X-STREAM-INF",
        },
    }
}

/// EXT-X-STREAM-INF 的属性，字段含义同 [`Variant`]。
struct StreamInf {
    bandwidth: Option<u64>,
    resolution: Option<Resolution>,
    codecs: Vec<String>,
    frame_rate: Option<u32>,
    video_range: Option<String>,
    audio: Option<String>,
    subtitles: Option<String>,
    stable_id: Option<String>,
}

fn parse_stream_inf(value: &str) -> Result<StreamInf, SyntaxError> {
    let attrs = Attributes::parse(value)?;
    let resolution = attrs.get("RESOLUTION").map(parse_resolution).transpose()?;
    Ok(StreamInf {
        bandwidth: attrs
            .get("BANDWIDTH")
            .map(|b| parse_u64("BANDWIDTH", b))
            .transpose()?,
        resolution,
        codecs: attrs
            .get("CODECS")
            .map(|c| {
                c.split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        frame_rate: attrs
            .get("FRAME-RATE")
            .and_then(|rate| rate.trim().parse::<f64>().ok())
            .filter(|rate| (0.0..=1_000_000.0).contains(rate))
            .map(|rate| (rate * 1000.0).round() as u32),
        video_range: attrs.get("VIDEO-RANGE").map(str::to_owned),
        audio: attrs.get("AUDIO").map(str::to_owned),
        subtitles: attrs.get("SUBTITLES").map(str::to_owned),
        stable_id: attrs.get("STABLE-VARIANT-ID").map(str::to_owned),
    })
}

fn parse_media(value: &str, url: &Url) -> Result<Rendition, SyntaxError> {
    let attrs = Attributes::parse(value)?;
    let kind = attrs.require("EXT-X-MEDIA", "TYPE")?;
    let kind = match kind.to_ascii_uppercase().as_str() {
        "AUDIO" => RenditionKind::Audio,
        "VIDEO" => RenditionKind::Video,
        "SUBTITLES" => RenditionKind::Subtitles,
        "CLOSED-CAPTIONS" => RenditionKind::ClosedCaptions,
        _ => return Err(SyntaxError::RenditionType(kind.to_owned())),
    };
    let yes = |name| {
        attrs
            .get(name)
            .is_some_and(|v| v.eq_ignore_ascii_case("YES"))
    };
    Ok(Rendition {
        codecs: vec![],
        roles: attrs
            .get("CHARACTERISTICS")
            .into_iter()
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect(),
        kind,
        group: attrs.require("EXT-X-MEDIA", "GROUP-ID")?.to_owned(),
        name: attrs.get("NAME").map(str::to_owned),
        language: attrs.get("LANGUAGE").map(str::to_owned),
        default: yes("DEFAULT"),
        autoselect: yes("AUTOSELECT"),
        forced: yes("FORCED"),
        channels: attrs.get("CHANNELS").map(str::to_owned),
        bandwidth: None,
        alternate: false,
        uri: attrs.get("URI").map(|u| resolve(url, u)).transpose()?,
        stable_id: attrs.get("STABLE-RENDITION-ID").map(str::to_owned),
    })
}

/// `<宽>x<高>`，`x` 大小写不限。
fn parse_resolution(value: &str) -> Result<Resolution, SyntaxError> {
    let bad = || SyntaxError::Resolution(value.to_owned());
    let (width, height) = value.split_once(['x', 'X']).ok_or_else(bad)?;
    Ok(Resolution {
        width: width.trim().parse().map_err(|_| bad())?,
        height: height.trim().parse().map_err(|_| bad())?,
    })
}
