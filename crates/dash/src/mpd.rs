//! 读 MPD 的 XML：各级（Period、AdaptationSet、Representation）写的属性展开到每个 Representation。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use hs_m3u8_hls::{CodecKind, Resolution, Url, codec_family, is_image_subtitle};
use roxmltree::{Document, Node, ParsingOptions};

use crate::segments::{self, Addressing};
use crate::{Error, Feature};

pub(crate) struct Mpd {
    /// 根元素所在的行
    pub line: u32,
    /// 再拉一次清单用的地址：写了 Location 的是它
    pub url: Url,
    pub live: bool,
    /// 分片最长多久，微秒
    pub max_segment_us: Option<u64>,
    /// 有内容（有认得的 Representation，时长不为 0）的 Period，按播放顺序
    pub periods: Vec<Period>,
}

#[derive(Debug, Clone)]
pub(crate) struct Period {
    pub index: usize,
    pub id: Option<String>,
    /// 呈现时间线上的起点，微秒
    pub start_us: u64,
    /// 微秒；清单里推不出时为 None
    pub duration_us: Option<u64>,
    /// 不连续段序号：时间线相接的几个 Period 里第一个的起点，毫秒；直播里前面的滑出清单后，后面的沿用（见
    /// [`crate::Presentation::follow`]）
    pub discontinuity: u64,
    /// 时间线接着清单里的前一个 Period
    pub joined: bool,
    /// 直播里按时钟推算的分片，取得到的是这一段里的；从 Period 的起点算起，微秒
    pub available_us: Option<Range<u64>>,
    pub representations: Vec<Representation>,
}

impl Period {
    /// 接着 `previous`：两边的视频、音频一一对应，都接得上（见 [`segments::continues`]）。
    fn continues(&self, previous: &Period) -> bool {
        let media = |r: &&Representation| r.kind != Kind::Subtitles;
        let before = previous.representations.iter().filter(media);
        let after = || self.representations.iter().filter(media);
        before.clone().count() == after().count()
            && before
                .clone()
                .all(|a| after().any(|b| segments::continues(a, previous.duration_us, b)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Video,
    Audio,
    Subtitles,
}

#[derive(Debug, Clone)]
pub(crate) struct Representation {
    /// 在所在的 Period 里唯一
    pub id: String,
    /// 所在的 AdaptationSet 在 Period 里的位置
    pub set: usize,
    pub kind: Kind,
    pub bandwidth: Option<u64>,
    pub codecs: Vec<String>,
    pub resolution: Option<Resolution>,
    /// 千分之一帧每秒
    pub frame_rate: Option<u32>,
    /// `PQ` 或 `HLG`；SDR 与没写的为 None
    pub video_range: Option<&'static str>,
    pub language: Option<String>,
    pub label: Option<String>,
    pub channels: Option<String>,
    pub roles: Vec<String>,
    /// 有 ContentProtection 时为它的行号与 DRM 系统的标识
    pub protection: Option<(u32, String)>,
    /// 写错的留到取这条轨时再报：别的轨照常
    pub addressing: Result<Addressing, Error>,
}

impl Representation {
    /// 编码的种类，见 [`codec_family`]。
    pub(crate) fn codec(&self) -> Option<String> {
        self.codecs.first().map(|c| codec_family(c))
    }

    pub(crate) fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

type Xml<'a> = Node<'a, 'a>;

/// 节点所在的行，从 1 起。
pub(crate) fn line(node: Xml) -> u32 {
    node.document().text_pos_at(node.range().start).row
}

pub(crate) fn malformed(node: Xml, what: impl Into<String>) -> Error {
    Error::Malformed {
        line: line(node),
        what: what.into(),
    }
}

/// 名为 `name` 的各子元素；不看命名空间（有清单写错）。
pub(crate) fn children<'a>(node: Xml<'a>, name: &'a str) -> impl Iterator<Item = Xml<'a>> {
    node.children().filter(move |n| n.tag_name().name() == name)
}

pub(crate) fn child<'a>(node: Xml<'a>, name: &'a str) -> Option<Xml<'a>> {
    children(node, name).next()
}

/// 属性 `name` 的值换成数；没写时为 None，不是数时报错。
pub(crate) fn number<T: std::str::FromStr>(node: Xml, name: &str) -> Result<Option<T>, Error> {
    node.attribute(name)
        .map(|value| {
            let parsed = value.trim().parse();
            parsed.map_err(|_| malformed(node, format!("{name} 不是有效的数值：{value:?}")))
        })
        .transpose()
}

/// `node` 的 BaseURL（有几个时为备用地址，取第一个）按 `base` 解析；没写时即 `base`。
fn base_url(node: Xml, base: &Url) -> Result<Url, Error> {
    match child(node, "BaseURL").and_then(|n| n.text()) {
        Some(text) => join(node, base, text.trim()),
        None => Ok(base.clone()),
    }
}

pub(crate) fn join(node: Xml, base: &Url, uri: &str) -> Result<Url, Error> {
    let joined = base.join(uri);
    joined.map_err(|e| malformed(node, format!("无法解析为 URL：{e}")))
}

/// 按时钟推算直播的分片时，结束不到这么久的还不取：各机器的时钟有出入，取早了得到 404。
const LIVE_MARGIN_US: u64 = 2_000_000;

pub(crate) fn parse(
    text: &str,
    url: &Url,
    now: SystemTime,
    mut keep: impl FnMut(&crate::PeriodInfo) -> bool,
) -> Result<Mpd, Error> {
    let options = ParsingOptions::default();
    let document = Document::parse_with_options(text, options).map_err(|e| match e {
        roxmltree::Error::UnexpectedEndOfStream | roxmltree::Error::UnclosedRootNode => {
            Error::Truncated
        }
        e => Error::Malformed {
            line: e.pos().row,
            what: e.to_string(),
        },
    })?;
    let root = document.root_element();
    if root.tag_name().name() != "MPD" {
        return Err(malformed(root, "根元素不是 MPD"));
    }
    let base = base_url(root, url)?;
    let total = duration(root, "mediaPresentationDuration")?;
    let nodes: Vec<Xml> = children(root, "Period").collect();
    let location = child(root, "Location").and_then(|n| n.text());
    let mut mpd = Mpd {
        line: line(root),
        url: location.map_or(Ok(url.clone()), |text| join(root, url, text.trim()))?,
        live: root.attribute("type") == Some("dynamic"),
        max_segment_us: duration(root, "maxSegmentDuration")?,
        periods: Vec::new(),
    };
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let now_us = u64::try_from(now.as_micros()).unwrap_or(u64::MAX);
    let live_since = match root.attribute("availabilityStartTime") {
        Some(text) if mpd.live => Some(epoch_us(text.trim()).ok_or_else(|| {
            malformed(
                root,
                format!("availabilityStartTime 不是有效的时刻：{text:?}"),
            )
        })?),
        _ => None,
    };
    let depth = duration(root, "timeShiftBufferDepth")?;
    let mut start = 0;
    let mut separated = false;
    for (i, &node) in nodes.iter().enumerate() {
        start = duration(node, "start")?.unwrap_or(start);
        let next = match nodes.get(i + 1) {
            Some(next) => duration(*next, "start")?,
            None => total,
        };
        let length = match duration(node, "duration")? {
            Some(length) => Some(length),
            None => next.map(|next| next.saturating_sub(start)),
        };
        let info = crate::PeriodInfo {
            index: i,
            id: node.attribute("id").map(str::to_owned),
            duration_us: length,
        };
        let end = start
            .checked_add(length.unwrap_or(0))
            .ok_or_else(|| malformed(node, "Period 结束时间超出范围"))?;
        if !keep(&info) {
            start = end;
            separated = true;
            continue;
        }
        remote(node)?;
        let mut period = Period {
            index: i,
            id: info.id,
            start_us: start,
            duration_us: length,
            discontinuity: start / 1000,
            joined: false,
            available_us: live_since.map(|since| {
                let elapsed = now_us.saturating_sub(since.saturating_add(start));
                let first = depth.map_or(0, |depth| elapsed.saturating_sub(depth));
                first..elapsed.saturating_sub(LIVE_MARGIN_US)
            }),
            representations: Vec::new(),
        };
        // 格式下不了的
        let mut skipped: Vec<(Kind, String)> = Vec::new();
        for (set, adaptation_set) in children(node, "AdaptationSet").enumerate() {
            remote(adaptation_set)?;
            let base = base_url(adaptation_set, &base_url(node, &base)?)?;
            for representation in children(adaptation_set, "Representation") {
                let levels = [representation, adaptation_set, node];
                match read(levels, set, &base)? {
                    Listed::Yes(representation) => period.representations.push(*representation),
                    Listed::Unsupported(kind, mime) => skipped.push((kind, mime)),
                    Listed::Other => {}
                }
            }
        }
        require_playable(node, &period.representations, &skipped)?;
        make_ids_unique(&mut period.representations);
        if !period.representations.is_empty() && length != Some(0) {
            if let Some(previous) = mpd.periods.last()
                && !separated
                && period.continues(previous)
            {
                period.discontinuity = previous.discontinuity;
                period.joined = true;
            }
            mpd.periods.push(period);
            separated = false;
        }
        start = end;
    }
    Ok(mpd)
}

/// 一个 Representation 列不列出来。
enum Listed {
    Yes(Box<Representation>),
    /// 格式下不了；带它的种类与格式
    Unsupported(Kind, String),
    /// 不是正常播放的内容：缩略图、只有关键帧的、图形字幕、有必须理解而本库不认的性质的
    Other,
}

/// `period` 里有视频（或音频）而全都下不了（`skipped`）时报错：不然下出的就少了画面或声音。混在视频里的音频也算有。
fn require_playable(
    period: Xml,
    listed: &[Representation],
    skipped: &[(Kind, String)],
) -> Result<(), Error> {
    let audio = |codec: &String| CodecKind::of(codec) == CodecKind::Audio;
    for kind in [Kind::Video, Kind::Audio] {
        let has = listed
            .iter()
            .any(|r| r.kind == kind || kind == Kind::Audio && r.codecs.iter().any(audio));
        let mut types: Vec<String> = skipped
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, mime)| mime.clone())
            .collect();
        types.dedup();
        if !has && !types.is_empty() {
            return Err(Error::Unsupported {
                line: line(period),
                what: Feature::MediaTypes(types),
            });
        }
    }
    Ok(())
}

/// 内容在另一个文件里的元素不支持；指向空内容的（`resolve-to-zero`）照常（它没有子元素，即什么都没有）。
fn remote(node: Xml) -> Result<(), Error> {
    let href = node.attribute(("http://www.w3.org/1999/xlink", "href"));
    match href {
        Some(href) if href != "urn:mpeg:dash:resolve-to-zero:2013" => Err(Error::Unsupported {
            line: line(node),
            what: Feature::RemoteElement,
        }),
        _ => Ok(()),
    }
}

/// id 重复的（不合规范）从第二个起在后面加上 `~` 与第几个，没写的当作空串。
fn make_ids_unique(representations: &mut [Representation]) {
    let mut taken: HashSet<String> = HashSet::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for representation in representations {
        let id = representation.id.clone();
        while !taken.insert(representation.id.clone()) {
            let count = counts.entry(id.clone()).or_insert(1);
            *count += 1;
            representation.id = format!("{id}~{count}");
        }
    }
}

/// 一个 Representation 与它的上级（`levels`，从内到外）；`base` 为上级的 BaseURL。
fn read(levels: [Xml; 3], set: usize, base: &Url) -> Result<Listed, Error> {
    let [node, adaptation_set, _] = levels;
    let own = [node, adaptation_set];
    let attribute = |name| own.iter().find_map(|n| n.attribute(name));
    let mime = attribute("mimeType").unwrap_or_default();
    let codecs: Vec<String> = attribute("codecs")
        .unwrap_or_default()
        .split(',')
        .map(|c| c.trim().to_owned())
        .filter(|c| !c.is_empty())
        .collect();
    let essential = own.iter().flat_map(|n| children(*n, "EssentialProperty"));
    let understood = essential
        .filter_map(|p| p.attribute("schemeIdUri"))
        .all(|scheme| scheme.starts_with(CICP));
    let Some(kind) = kind(attribute("contentType"), mime, &codecs).filter(|_| understood) else {
        return Ok(Listed::Other);
    };
    if mime.ends_with("/webm") {
        return Ok(Listed::Unsupported(kind, mime.to_owned()));
    }
    let size = |name| -> Result<Option<u32>, Error> {
        match number(node, name)? {
            Some(value) => Ok(Some(value)),
            None => number(adaptation_set, name),
        }
    };
    let resolution = match (size("width")?, size("height")?) {
        (Some(width), Some(height)) => Some(Resolution { width, height }),
        _ => None,
    };
    let configuration = own
        .iter()
        .find_map(|n| child(*n, "AudioChannelConfiguration"));
    let label = own.iter().find_map(|n| child(*n, "Label"));
    Ok(Listed::Yes(Box::new(Representation {
        id: node.attribute("id").unwrap_or_default().to_owned(),
        set,
        kind,
        bandwidth: number(node, "bandwidth").ok().flatten(),
        codecs,
        resolution,
        frame_rate: attribute("frameRate").and_then(frame_rate),
        video_range: video_range(&own),
        language: attribute("lang")
            .filter(|l| !l.is_empty() && *l != "und")
            .map(str::to_owned),
        label: label.and_then(|n| n.text()).map(|t| t.trim().to_owned()),
        channels: configuration.and_then(channels),
        roles: own
            .iter()
            .flat_map(|n| children(*n, "Role"))
            .filter_map(|n| n.attribute("value").map(str::to_owned))
            .collect(),
        protection: protection(&own),
        addressing: base_url(node, base).and_then(|base| segments::addressing(levels, &base)),
    })))
}

/// 内容的种类；不是视频、音频、字幕的（如缩略图）与图形字幕为 None。
fn kind(content_type: Option<&str>, mime: &str, codecs: &[String]) -> Option<Kind> {
    let main = mime.split('/').next().unwrap_or_default();
    let subtitles = |codec: &String| CodecKind::of(codec) == CodecKind::Subtitles;
    if codecs.iter().any(|c| is_image_subtitle(c)) {
        return None;
    }
    if mime == "application/ttml+xml" || codecs.iter().any(subtitles) {
        return Some(Kind::Subtitles);
    }
    match (main, content_type) {
        ("video", _) | ("" | "application", Some("video")) => Some(Kind::Video),
        ("audio", _) | ("" | "application", Some("audio")) => Some(Kind::Audio),
        ("text", _) | ("" | "application", Some("text")) => Some(Kind::Subtitles),
        _ => None,
    }
}

/// `30` 或 `30000/1001` 换成千分之一帧每秒。
fn frame_rate(value: &str) -> Option<u32> {
    let (frames, seconds) = value.split_once('/').unwrap_or((value, "1"));
    let rate = frames.trim().parse::<f64>().ok()? / seconds.trim().parse::<f64>().ok()?;
    (0.0..=1_000_000.0)
        .contains(&rate)
        .then(|| (rate * 1000.0).round() as u32)
}

/// 视频色彩性质的标识（ISO/IEC 23091-2）的前缀。
const CICP: &str = "urn:mpeg:mpegB:cicp:";

fn video_range(own: &[Xml]) -> Option<&'static str> {
    own.iter()
        .flat_map(|n| n.children())
        .filter(|n| {
            matches!(
                n.tag_name().name(),
                "EssentialProperty" | "SupplementalProperty"
            )
        })
        .filter(|n| {
            let scheme = n.attribute("schemeIdUri").unwrap_or_default();
            scheme.strip_prefix(CICP) == Some("TransferCharacteristics")
        })
        .find_map(|n| match n.attribute("value")? {
            "16" => Some("PQ"),
            "18" => Some("HLG"),
            _ => None,
        })
}

/// 声道数；写法不是声道数的（如杜比的声道位图）为 None。
fn channels(node: Xml) -> Option<String> {
    let scheme = node.attribute("schemeIdUri")?;
    let value = node.attribute("value")?.trim();
    let count = scheme.ends_with("audio_channel_configuration:2011")
        && scheme.contains("23003:3")
        && value.parse::<u32>().is_ok();
    count.then(|| value.to_owned())
}

fn protection(own: &[Xml]) -> Option<(u32, String)> {
    /// 通用加密：说明用了哪种加密方式，不是具体的 DRM 系统
    const COMMON: &str = "urn:mpeg:dash:mp4protection:2011";
    let found = || own.iter().flat_map(|n| children(*n, "ContentProtection"));
    let scheme = |n: &Xml| n.attribute("schemeIdUri").map(str::to_ascii_lowercase);
    let system = found().find(|n| scheme(n).is_some_and(|s| s != COMMON));
    let node = system.or_else(|| found().next())?;
    Some((line(node), scheme(&node).unwrap_or_default()))
}

/// 属性 `name` 的时长（xs:duration，如 `PT1H2M3.5S`），微秒；没写时为 None。年与月没有固定的长度，不认。
fn duration(node: Xml, name: &str) -> Result<Option<u64>, Error> {
    let Some(value) = node.attribute(name) else {
        return Ok(None);
    };
    let parsed = duration_us(value.trim());
    let bad = || malformed(node, format!("{name} 不是有效的时长：{value:?}"));
    parsed.map(Some).ok_or_else(bad)
}

fn duration_us(value: &str) -> Option<u64> {
    let (date, time) = value
        .strip_prefix('P')?
        .split_once('T')
        .unwrap_or((value.strip_prefix('P')?, ""));
    let mut total = 0u64;
    for (part, units) in [
        (date, [('Y', None), ('M', None), ('D', Some(86_400))]),
        (time, [('H', Some(3_600)), ('M', Some(60)), ('S', Some(1))]),
    ] {
        let mut rest = part;
        while let Some(at) = rest.find(|c: char| c.is_ascii_alphabetic()) {
            let (amount, unit) = rest.split_at(at);
            let amount: f64 = amount.parse().ok().filter(|a: &f64| *a >= 0.0)?;
            let seconds = units.iter().find(|(u, _)| unit.starts_with(*u))?.1;
            let us = match seconds {
                Some(seconds) => amount * f64::from(seconds) * 1_000_000.0,
                None if amount == 0.0 => 0.0,
                None => return None,
            };
            // 2^53 微秒约 285 年，f64 在这个范围里精确
            total = total.checked_add(Some(us).filter(|us| *us < 9e15)?.round() as u64)?;
            rest = &unit[1..];
        }
        if !rest.is_empty() {
            return None;
        }
    }
    Some(total)
}

/// 时刻（xs:dateTime，如 `2026-10-16T01:00:03.009Z`）离 1970 年的微秒数；没写时区的当作 UTC。1970 年之前的不认。
fn epoch_us(value: &str) -> Option<u64> {
    let (date, time) = value.split_once('T')?;
    let mut date = date.split('-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let zone_at = time.find(['Z', '+', '-']).unwrap_or(time.len());
    let (clock, zone) = time.split_at(zone_at);
    let mut clock = clock.split(':').map(|part| part.parse::<f64>().ok());
    let (hours, minutes, seconds) = (clock.next()??, clock.next()??, clock.next()??);
    let offset = match zone.split_at_checked(1) {
        Some((sign @ ("+" | "-"), rest)) => {
            let (hours, minutes) = rest.split_once(':')?;
            let minutes = hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?;
            if sign == "+" { minutes } else { -minutes }
        }
        _ => 0,
    };
    let valid = (1970..=9999).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (0.0..=24.0 * 3600.0).contains(&(hours * 3600.0 + minutes * 60.0 + seconds));
    if !valid || offset.abs() > 24 * 60 {
        return None;
    }
    // 公历日期到 1970 年的天数：一年从三月算起，闰日落在年末
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days =
        365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 719_469;
    let us = ((hours * 3600.0 + minutes * 60.0 + seconds) * 1_000_000.0).round() as i64;
    u64::try_from((days * 86_400 - offset * 60) * 1_000_000 + us).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_follow_xs_date_time() {
        for (text, us) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2000-02-29T12:00:00", Some(951_825_600_000_000)),
            ("2026-10-16T01:00:03.009Z", Some(1_792_112_403_009_000)),
            ("2026-10-16T09:00:03.009+08:00", Some(1_792_112_403_009_000)),
            ("1969-12-31T23:59:59Z", None),
            ("2026-13-01T00:00:00Z", None),
            ("2026-10-16", None),
        ] {
            assert_eq!(epoch_us(text), us, "{text}");
        }
    }

    #[test]
    fn durations_follow_xs_duration() {
        for (text, us) in [
            ("PT634.566S", Some(634_566_000)),
            ("PT0H9M54.00S", Some(594_000_000)),
            ("P0Y0M1DT1H2M3S", Some(90_123_000_000)),
            ("PT498996H31M", Some(1_796_387_460_000_000)),
            ("P1M", None),
            ("10", None),
            ("PT5", None),
            ("PT-1S", None),
            ("PTNaNS", None),
        ] {
            assert_eq!(duration_us(text), us, "{text}");
        }
    }
}
