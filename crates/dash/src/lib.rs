//! MPEG-DASH 清单（MPD，ISO/IEC 23009-1）解析，纯计算，不做网络与文件 IO。
//!
//! 把 MPD 换成 HLS 播放列表的模型（[`hs_m3u8_hls`]）：视频 Representation 为变体，音频与字幕 Representation 为 rendition，
//! 每个 Period 为一个不连续段（时间线相接的并作一段）。轨的地址是 MPD 的地址加上片段 `#<Representation 的 id>`：发请求时片段不发出去，再拉一次 MPD
//! 仍按它找到同一条轨。
//!
//! 用法：[`parse`] 得到 [`Presentation`]，从 [`Presentation::master`] 选轨，再用 [`Presentation::media`] 取那条轨的分片；
//! 分片的位置写在媒体文件里的（SegmentBase），先按 [`Presentation::indexed`] 读出索引（[`read_index`]）。

mod index;
mod mpd;
mod segments;

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use hs_m3u8_hls::{
    CodecKind, MasterPlaylist, MediaPlaylist, Rendition, RenditionKind, Segment, Url, Variant,
    codec_family,
};

pub use index::{Index, IndexError, Indexed, read_index};

use mpd::{Kind, Period, Representation};
use segments::Addressing;

/// 音频与字幕 rendition 所在的组。
const AUDIO_GROUP: &str = "audio";
const SUBTITLE_GROUP: &str = "subtitles";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("第 {line} 行：{what}")]
    Malformed { line: u32, what: String },
    /// 内容到一半就没了（多为服务器还没写完）
    #[error("清单没有写完")]
    Truncated,
    #[error("第 {line} 行：{what}")]
    Unsupported { line: u32, what: Feature },
}

/// 用到了不支持的特性。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Feature {
    /// 选到的轨有 ContentProtection；`scheme` 为第一个具体 DRM 系统的标识，只写了通用加密的为它
    #[error("DRM 加密（{scheme}）")]
    Drm { scheme: String },
    /// xlink:href：内容在另一个文件里
    #[error("清单的一部分在另一个文件里（xlink:href）")]
    RemoteElement,
    /// 没有一条轨的格式下得了（如全是 WebM）；值为清单里有的格式
    #[error("没有支持的媒体格式（{}）", .0.join("、"))]
    MediaTypes(Vec<String>),
}

/// 内容开头（去掉 UTF-8 的 BOM）像 MPD：是 XML，根元素在开头这部分里就看得到时是 MPD。
pub fn looks_like_mpd(head: &[u8]) -> bool {
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let mut text = &*String::from_utf8_lossy(head);
    loop {
        text = text.trim_start();
        // 声明、处理指令与注释之后才是根元素
        let end = match text {
            t if t.starts_with("<?") => "?>",
            t if t.starts_with("<!--") => "-->",
            _ => break,
        };
        match text.split_once(end) {
            Some((_, rest)) => text = rest,
            None => return false,
        }
    }
    let name = text.strip_prefix('<').unwrap_or_default();
    let name = name
        .split(|c: char| c.is_whitespace() || c == '>')
        .next()
        .unwrap_or_default();
    name.rsplit(':').next() == Some("MPD")
}

/// 一份 MPD。
#[derive(Debug, Clone)]
pub struct Presentation {
    /// 可选的轨，按最长的 Period 列
    pub master: MasterPlaylist,
    /// `type="dynamic"`：直播
    pub live: bool,
    max_segment_us: Option<u64>,
    /// 有内容的各 Period，按播放顺序
    periods: Vec<Period>,
    /// 最长的 Period 的下标
    main: usize,
    /// 再拉一次清单用的地址
    url: Url,
}

/// 解析 MPD。`url` 为它的最终地址（跟随重定向之后），相对地址按它解析；`now` 为服务器的当前时刻，按时钟推算分片的直播用它
/// 定下哪些取得到。
pub fn parse(text: &str, url: &Url, now: SystemTime) -> Result<Presentation, Error> {
    let mpd = mpd::parse(text, url, now)?;
    // 没写时长的是直播里还没结束的那个
    let length = |i: usize| mpd.periods[i].duration_us.unwrap_or(u64::MAX);
    let main = (0..mpd.periods.len())
        .max_by_key(|&i| (length(i), std::cmp::Reverse(i)))
        .ok_or_else(|| Error::Malformed {
            line: 1,
            what: "没有 Period".to_owned(),
        })?;
    let master = master(&mpd.periods[main], &mpd.url);
    if master.variants.is_empty() {
        return Err(Error::Unsupported {
            line: 1,
            what: Feature::MediaTypes(mpd.skipped_types),
        });
    }
    Ok(Presentation {
        master,
        live: mpd.live,
        max_segment_us: mpd.max_segment_us,
        periods: mpd.periods,
        main,
        url: mpd.url,
    })
}

impl Presentation {
    /// 轨 `track`（[`Presentation::master`] 里的地址，只看片段）的各 Period 里，分片的位置写在文件里的那些文件：取它们的
    /// 分片前先读出索引。
    pub fn indexed(&self, track: &Url) -> Result<HashSet<Url>, Error> {
        Ok(self
            .parts(track)?
            .into_iter()
            .filter_map(|(_, r)| match &r.addressing {
                Addressing::Indexed { file, .. } => Some(file.clone()),
                _ => None,
            })
            .collect())
    }

    /// 轨 `track` 的分片；`indexes` 为 [`Presentation::indexed`] 列出的各文件的索引。DASH 的编号不贯穿各 Period，`$Time$`
    /// 寻址的没有编号，所以序号取分片在呈现时间线上的起点（毫秒）：再拉一次清单时同一个分片的相同，但不连续。轨不在清单里
    /// 时：点播报错；直播里没有分片（如清单里暂时只剩广告）。
    pub fn media(
        &self,
        track: &Url,
        indexes: &HashMap<Url, Index>,
    ) -> Result<MediaPlaylist, Error> {
        let mut segments = Vec::new();
        for (period, representation) in self.parts(track)? {
            segments::list(representation, period, indexes, &mut segments)?;
        }
        Ok(MediaPlaylist {
            target_duration_us: self.max_segment_us,
            media_sequence: segments.first().map_or(0, |s: &Segment| s.sequence),
            ended: !self.live,
            playlist_type: None,
            segments,
        })
    }

    /// 轨 `track` 在各 Period 里对应的 Representation。没有同类内容的 Period 不在其中；字幕另要语言相同。
    fn parts(&self, track: &Url) -> Result<Vec<(&Period, &Representation)>, Error> {
        let named = |r: &&Representation| {
            track.fragment().is_some() && address(&self.url, r).fragment() == track.fragment()
        };
        let main = &self.periods[self.main];
        let wanted = std::iter::once(main)
            .chain(&self.periods)
            .find_map(|period| period.representations.iter().find(named));
        let wanted = match wanted {
            Some(wanted) => wanted,
            None if self.live => return Ok(Vec::new()),
            None => {
                return Err(Error::Malformed {
                    line: 1,
                    what: "清单里没有这条轨".to_owned(),
                });
            }
        };
        let mut parts = Vec::new();
        for period in &self.periods {
            let own = period
                .representations
                .iter()
                .find(|r| std::ptr::eq(*r, wanted));
            let Some(found) = own.or_else(|| counterpart(period, wanted)) else {
                continue;
            };
            if let Some((line, scheme)) = &found.protection {
                return Err(Error::Unsupported {
                    line: *line,
                    what: Feature::Drm {
                        scheme: scheme.clone(),
                    },
                });
            }
            parts.push((period, found));
        }
        Ok(parts)
    }
}

/// `period` 里与 `wanted`（别的 Period 里的）最接近的同类 Representation：依次看语言、编码种类、分辨率、声道、id 是否相同，
/// 再看码率差多少。各 Period 的 id 可以不同（如插播的广告另行编码）。
fn counterpart<'a>(period: &'a Period, wanted: &Representation) -> Option<&'a Representation> {
    let family = |r: &Representation| r.codecs.first().map(|c| codec_family(c));
    period
        .representations
        .iter()
        .filter(|r| r.kind == wanted.kind)
        .filter(|r| r.kind != Kind::Subtitles || r.language == wanted.language)
        .min_by_key(|r| {
            (
                r.language != wanted.language,
                family(r) != family(wanted),
                r.resolution != wanted.resolution,
                r.channels != wanted.channels,
                r.id != wanted.id,
                r.bandwidth
                    .unwrap_or(0)
                    .abs_diff(wanted.bandwidth.unwrap_or(0)),
            )
        })
}

/// 轨的地址。
fn address(url: &Url, representation: &Representation) -> Url {
    let mut url = url.clone();
    url.set_fragment(Some(&representation.id));
    url
}

/// 由 `period` 列出可选的轨。没有视频时各音频为变体。
///
/// 简化：只有音频的清单不按语言选（变体没有语言）；见到多语言的纯音频来源时，变体改为引用音频组。
fn master(period: &Period, url: &Url) -> MasterPlaylist {
    let of_kind = |kind| {
        period
            .representations
            .iter()
            .filter(move |r| r.kind == kind)
    };
    let audio_codecs: Vec<&String> = of_kind(Kind::Audio).flat_map(|r| &r.codecs).collect();
    let has_video = of_kind(Kind::Video).next().is_some();
    let has_audio = of_kind(Kind::Audio).next().is_some();
    let main = if has_video { Kind::Video } else { Kind::Audio };
    let variants = of_kind(main)
        .map(|r| {
            let muxed = r
                .codecs
                .iter()
                .any(|c| CodecKind::of(c) == CodecKind::Audio);
            let group = has_video && has_audio && !muxed;
            let mut codecs = r.codecs.clone();
            if group {
                // 同 HLS：含所引用的组里各音频的编码
                for codec in &audio_codecs {
                    if !codecs.contains(codec) {
                        codecs.push((*codec).clone());
                    }
                }
            }
            Variant {
                uri: address(url, r),
                bandwidth: r.bandwidth,
                resolution: r.resolution,
                codecs,
                frame_rate: r.frame_rate,
                video_range: r.video_range.map(str::to_owned),
                audio: group.then(|| AUDIO_GROUP.to_owned()),
                subtitles: of_kind(Kind::Subtitles)
                    .next()
                    .map(|_| SUBTITLE_GROUP.to_owned()),
                stable_id: Some(r.id.clone()),
            }
        })
        .collect();
    let audio = of_kind(Kind::Audio).filter(|_| has_video);
    let renditions = audio
        .chain(of_kind(Kind::Subtitles))
        .map(|r| {
            let audio = r.kind == Kind::Audio;
            // 同一 AdaptationSet 里是同一内容的几种码率
            let better =
                |other: &Representation| other.set == r.set && other.bandwidth > r.bandwidth;
            Rendition {
                kind: if audio {
                    RenditionKind::Audio
                } else {
                    RenditionKind::Subtitles
                },
                group: if audio { AUDIO_GROUP } else { SUBTITLE_GROUP }.to_owned(),
                name: r.label.clone(),
                language: r.language.clone(),
                default: r.has_role("main") && audio,
                autoselect: false,
                forced: r.has_role("forced-subtitle") || r.has_role("forced_subtitle"),
                channels: r.channels.clone(),
                bandwidth: r.bandwidth,
                alternate: period.representations.iter().any(better),
                uri: Some(address(url, r)),
                stable_id: Some(r.id.clone()),
            }
        })
        .collect();
    MasterPlaylist {
        variants,
        renditions,
    }
}
