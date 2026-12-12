//! MPEG-DASH 清单（MPD，ISO/IEC 23009-1）解析，纯计算，不做网络与文件 IO。
//!
//! 把 MPD 换成 HLS 播放列表的模型（[`hs_m3u8_hls`]）：视频 Representation 为变体，音频与字幕 Representation 为 rendition，
//! 每个 Period 为一个不连续段（时间线相接的并作一段）。轨的地址是 MPD 的地址加上片段 `#<Representation 的 id>`。
//!
//! 用法：[`parse`] 得到 [`Presentation`]，从 [`Presentation::master`] 选轨，用 [`Presentation::track`] 换成 [`Track`]，再用
//! [`Presentation::media`] 取它的分片，之后再拉到的清单也用同一个 [`Track`]；
//! 分片的位置写在媒体文件里的（SegmentBase），先按 [`Presentation::indexed`] 读出索引（[`read_index`]）。

mod index;
mod mpd;
mod segments;

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use hs_m3u8_hls::{
    CodecKind, MasterPlaylist, MediaPlaylist, Rendition, RenditionKind, Resolution, Segment, Url,
    Variant,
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
    /// 视频或音频没有一条的格式下得了（如全是 WebM）；值为清单里有的格式。只有一部分下不了的不列出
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

/// 一条轨。各 Period、各次拉到的清单里按这些属性找对应的 Representation：id 只在一个 Period 里唯一，换了 Period 可以变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    kind: Kind,
    id: String,
    language: Option<String>,
    /// 编码的种类，见 [`hs_m3u8_hls::codec_family`]
    codec: Option<String>,
    resolution: Option<Resolution>,
    channels: Option<String>,
    /// 如主音轨、解说
    roles: Vec<String>,
    bandwidth: Option<u64>,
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
    /// 主 Period 的轨道 ID 到各段实际使用的 Representation 下标。只用于显式约束的静态轨道。
    matched: HashMap<String, Vec<usize>>,
    /// 最长的 Period 的下标
    main: usize,
    /// 再拉一次清单用的地址
    pub url: Url,
}

/// 解析 MPD。`url` 为它的最终地址（跟随重定向之后），相对地址按它解析；`now` 为服务器的当前时刻，按时钟推算分片的直播用它
/// 定下哪些取得到。
pub fn parse(text: &str, url: &Url, now: SystemTime) -> Result<Presentation, Error> {
    let mpd = mpd::parse(text, url, now, |_| true)?;
    presentation(mpd)
}

/// 先按原序号、ID 和时长筛选，再解析保留段的轨道。无内容命中时为 None。
pub fn parse_periods(
    text: &str,
    url: &Url,
    now: SystemTime,
    keep: impl FnMut(&PeriodInfo) -> bool,
) -> Result<Option<Presentation>, Error> {
    let mpd = mpd::parse(text, url, now, keep)?;
    if mpd.periods.is_empty() {
        return Ok(None);
    }
    presentation(mpd).map(Some)
}

fn presentation(mpd: mpd::Mpd) -> Result<Presentation, Error> {
    let main = longest(&mpd.periods).ok_or_else(|| Error::Malformed {
        line: mpd.line,
        what: "没有内容".to_owned(),
    })?;
    let master = master(&mpd.periods[main], &mpd.url, false);
    Ok(Presentation {
        master,
        live: mpd.live,
        max_segment_us: mpd.max_segment_us,
        periods: mpd.periods,
        matched: HashMap::new(),
        main,
        url: mpd.url,
    })
}

// 没写时长的是直播里还没结束的那个。
fn longest(periods: &[Period]) -> Option<usize> {
    (0..periods.len()).max_by_key(|&i| {
        (
            periods[i].duration_us.unwrap_or(u64::MAX),
            std::cmp::Reverse(i),
        )
    })
}

/// MPD 中有内容的 Period，index 为原 XML 中从 0 开始的位置，含空 Period。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodInfo {
    pub index: usize,
    pub id: Option<String>,
    pub duration_us: Option<u64>,
}

impl Presentation {
    pub fn periods(&self) -> impl Iterator<Item = PeriodInfo> + '_ {
        self.periods.iter().map(|p| PeriodInfo {
            index: p.index,
            id: p.id.clone(),
            duration_us: p.duration_us,
        })
    }

    /// 主 Period 是否有视频，按媒体类型判断，不依赖 CODECS 是否完整。
    pub fn has_video(&self) -> bool {
        self.periods[self.main]
            .representations
            .iter()
            .any(|r| r.kind == Kind::Video)
    }

    /// 纯音频 MPD 需要按语言或角色选轨时，列出独立音轨。变体仍保留，下载时只读取选中的音轨。
    pub fn separate_audio(&mut self) {
        if !self.has_video() {
            self.master = master(&self.periods[self.main], &self.url, true);
        }
    }

    /// 静态 MPD 中，为选中的轨道确定每段的实际来源。每个 Period 先按类型筛出允许的 ID，再在其中找最近且未占用的轨道。
    /// 回调接收原段序号、候选清单、类型、主段清单和主段轨道 ID，返回本段允许的 ID。
    /// 整组匹配成功后才生效，分片索引和媒体分片共用同一对应关系。
    pub fn align(
        &mut self,
        addresses: &[&Url],
        mut allowed: impl FnMut(
            usize,
            &MasterPlaylist,
            RenditionKind,
            &MasterPlaylist,
            &str,
        ) -> Result<HashSet<String>, hs_m3u8_hls::SelectError>,
    ) -> Result<(), hs_m3u8_hls::SelectError> {
        use hs_m3u8_hls::SelectError;
        if addresses.is_empty() || self.periods.len() == 1 {
            return Ok(());
        }
        let tracks = addresses
            .iter()
            .map(|addr| self.track(addr).ok_or(SelectError::VariantNotFound))
            .collect::<Result<Vec<_>, _>>()?;
        let mut matched = HashMap::<String, Vec<usize>>::new();
        for track in &tracks {
            if matched
                .insert(track.id.clone(), Vec::with_capacity(self.periods.len()))
                .is_some()
            {
                return Err(SelectError::Unmatched {
                    kind: "DASH".into(),
                    candidates: vec![format!("重复的轨道 ID {:?}", track.id)],
                });
            }
        }
        for (i, period) in self.periods.iter().enumerate() {
            let mut used = HashSet::new();
            let view = (i != self.main).then(|| master(period, &self.url, true));
            for track in &tracks {
                let kind = match track.kind {
                    Kind::Video => RenditionKind::Video,
                    Kind::Audio => RenditionKind::Audio,
                    Kind::Subtitles => RenditionKind::Subtitles,
                };
                let at = if let Some(view) = &view {
                    if kind == RenditionKind::Video
                        && !period.representations.iter().any(|r| r.kind == Kind::Video)
                    {
                        return Err(SelectError::Unmatched {
                            kind: format!("Period #{}", period.index),
                            candidates: vec!["缺少视频声明".into()],
                        });
                    }
                    let ids = allowed(period.index, view, kind, &self.master, &track.id)?;
                    let index = closest(period, track, |r| {
                        ids.contains(&r.id) && !used.contains(&r.id)
                    })
                    .ok_or_else(|| SelectError::Unmatched {
                        kind: format!("Period #{} {kind:?}", period.index),
                        candidates: vec![format!(
                            "轨道 {:?} 的候选 {ids:?} 已由其他轨道使用",
                            track.id
                        )],
                    })?;
                    used.insert(&period.representations[index].id);
                    index
                } else {
                    period
                        .representations
                        .iter()
                        .position(|r| r.id == track.id)
                        .expect("轨道来自主 Period")
                };
                matched
                    .get_mut(&track.id)
                    .expect("已为每条轨道分配下标表")
                    .push(at);
            }
        }
        self.matched = matched;
        Ok(())
    }

    /// 直播里接着上次拉到的 `previous`：两边都有的 Period 沿用那时的不连续段序号，接着它们的新 Period 也一样。时间线相接的几个
    /// Period 里第一个滑出清单后，各轨的分片仍在原来的段里。
    pub fn follow(&mut self, previous: &Presentation) {
        for i in 0..self.periods.len() {
            let start_us = self.periods[i].start_us;
            let known = previous.periods.iter().find(|p| p.start_us == start_us);
            let earlier = i
                .checked_sub(1)
                .map(|before| self.periods[before].discontinuity);
            let period = &mut self.periods[i];
            if let Some(known) = known {
                period.discontinuity = known.discontinuity;
            } else if let Some(earlier) = earlier.filter(|_| period.joined) {
                period.discontinuity = earlier;
            }
        }
    }

    /// 不连续段序号按 `renumber` 改：续录时沿用之前的运行记下的。
    pub fn renumber_discontinuities(&mut self, renumber: impl Fn(u64) -> u64) {
        for period in &mut self.periods {
            period.discontinuity = renumber(period.discontinuity);
        }
    }

    /// 地址为 `address`（[`Presentation::master`] 里的）的轨；不在其中时为 None。
    pub fn track(&self, address: &Url) -> Option<Track> {
        let representations = &self.periods[self.main].representations;
        let found = representations
            .iter()
            .find(|r| track_address(&self.url, r) == *address)?;
        Some(Track {
            kind: found.kind,
            id: found.id.clone(),
            language: found.language.clone(),
            codec: found.codec(),
            resolution: found.resolution,
            channels: found.channels.clone(),
            roles: found.roles.clone(),
            bandwidth: found.bandwidth,
        })
    }

    /// 轨 `track` 在各 Period 里，分片的位置写在文件里的那些文件：取它的分片前先读出索引。
    pub fn indexed(&self, track: &Track) -> Result<HashSet<Url>, Error> {
        let parts = self.parts(track)?;
        Ok(parts
            .into_iter()
            .filter_map(|(_, r)| match &r.addressing {
                Ok(Addressing::Indexed { file, .. }) => Some(file.clone()),
                _ => None,
            })
            .collect())
    }

    /// 轨 `track` 的分片；`indexes` 为 [`Presentation::indexed`] 列出的各文件的索引。DASH 的编号不贯穿各 Period，`$Time$`
    /// 寻址的没有编号，所以序号取分片在呈现时间线上的起点（毫秒）：再拉一次清单时同一个分片的相同，但不连续。
    pub fn media(
        &self,
        track: &Track,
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
    fn parts(&self, track: &Track) -> Result<Vec<(&Period, &Representation)>, Error> {
        let mut parts = Vec::new();
        for (i, period) in self.periods.iter().enumerate() {
            let at = match self.matched.get(&track.id) {
                Some(indexes) => indexes[i],
                None => match closest(period, track, |r| {
                    r.kind != Kind::Subtitles || r.language == track.language
                }) {
                    Some(index) => index,
                    None => continue,
                },
            };
            let found = &period.representations[at];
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

/// `period` 里与 `track` 最接近的同类 Representation：依次看语言、角色、编码种类、分辨率、声道是否相同，再看码率差
/// 多少、id 是否相同。
fn closest(
    period: &Period,
    track: &Track,
    allowed: impl Fn(&Representation) -> bool,
) -> Option<usize> {
    let bandwidth = |bandwidth: Option<u64>| bandwidth.unwrap_or(0);
    period
        .representations
        .iter()
        .enumerate()
        .filter(|(_, r)| r.kind == track.kind && allowed(r))
        .min_by_key(|(_, r)| {
            (
                r.language != track.language,
                r.roles != track.roles,
                r.codec() != track.codec,
                r.resolution != track.resolution,
                r.channels != track.channels,
                bandwidth(r.bandwidth).abs_diff(bandwidth(track.bandwidth)),
                r.id != track.id,
            )
        })
        .map(|(i, _)| i)
}

/// 地址片段会对非 ASCII 字符编码并去掉制表符与换行，先转义字面百分号与这些控制字符，保持 ID 唯一。
fn track_address(url: &Url, representation: &Representation) -> Url {
    let mut url = url.clone();
    let id = representation
        .id
        .replace('%', "%25")
        .replace('\t', "%09")
        .replace('\n', "%0A")
        .replace('\r', "%0D");
    url.set_fragment(Some(&id));
    url
}

/// 由 `period` 列出可选的轨。没有视频时各音频为变体。
/// 纯音频来源在 separate_audio 时也列为独立音轨，供按语言和角色筛选。
fn master(period: &Period, url: &Url, separate_audio: bool) -> MasterPlaylist {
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
            let group = has_audio && if has_video { !muxed } else { separate_audio };
            let mut codecs = r.codecs.clone();
            if group && has_video {
                // 同 HLS：含所引用的组里各音频的编码
                for codec in &audio_codecs {
                    if !codecs.contains(codec) {
                        codecs.push((*codec).clone());
                    }
                }
            }
            Variant {
                roles: r.roles.clone(),
                name: r.label.clone(),
                uri: track_address(url, r),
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
    let audio = of_kind(Kind::Audio).filter(|_| has_video || separate_audio);
    let renditions = audio
        .chain(of_kind(Kind::Subtitles))
        .map(|r| {
            let audio = r.kind == Kind::Audio;
            // 同一 AdaptationSet 里是同一内容的几种码率
            let better =
                |other: &Representation| other.set == r.set && other.bandwidth > r.bandwidth;
            Rendition {
                roles: r.roles.clone(),
                codecs: r.codecs.clone(),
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
                uri: Some(track_address(url, r)),
                stable_id: Some(r.id.clone()),
            }
        })
        .collect();
    MasterPlaylist {
        variants,
        renditions,
    }
}
