//! 分片寻址：SegmentTemplate、SegmentList 与写在文件里的索引（SegmentBase）换成一个个分片。

use std::collections::HashMap;

use hs_m3u8_hls::{ByteRange, InitSection, Segment, Url};
use roxmltree::Node;

use crate::mpd::{Kind, Period, Representation, child, children, join, line, malformed, number};
use crate::{Error, Index};

/// 一条轨最多列出的分片数：每秒一片也够一整天；防止清单写错的时长、重复次数把内存占满。
pub(crate) const MAX_SEGMENTS: usize = 100_000;

/// 按时钟推算的直播最多往回列这么多片：时移窗口更长或没写多长时只取最近的。
const MAX_WINDOW: u64 = 90_000;

/// 按时长推算分片数时，不足这么多微秒的零头不另算一片：清单里的时长取整后会多出不到一帧。
const ROUNDING_US: u64 = 50_000;

#[derive(Debug, Clone)]
pub(crate) enum Addressing {
    /// 分片地址由模板生成，或逐个列出
    Explicit(Box<Explicit>),
    /// 一个文件，分片的位置写在文件开头（sidx）；`offset_us` 为 Period 的起点在媒体时间线上的时刻
    Indexed { file: Url, offset_us: u64 },
    /// 一个文件即全部内容（字幕）
    Whole(Url),
}

#[derive(Debug, Clone)]
pub(crate) struct Explicit {
    /// 所在的行，报错用
    line: u32,
    base: Url,
    id: String,
    bandwidth: Option<u64>,
    /// 每秒的刻度数，不为 0
    timescale: u64,
    /// Period 的起点在媒体时间线上的刻度
    offset: u64,
    start_number: u64,
    end_number: Option<u64>,
    init: Option<InitSection>,
    timing: Timing,
    media: Media,
}

#[derive(Debug, Clone)]
enum Timing {
    /// 每片的刻度数，不为 0；只有一片、没写时长的为最大值
    Even(u64),
    Timeline(Vec<Run>),
}

/// SegmentTimeline 的一个 S：从 `start` 起（没写时接着前一个，第一个从 0 起）、编号从 `number` 起（没写时接着前一个）连着 `repeat` + 1 片，每片 `duration` 个刻度（不为 0）；
/// `repeat` 为负时到下一个 S 或 Period 结束为止。
#[derive(Debug, Clone)]
struct Run {
    start: Option<u64>,
    number: Option<u64>,
    duration: u64,
    repeat: i64,
}

#[derive(Debug, Clone)]
enum Media {
    Template(String),
    List(Vec<(Url, Option<ByteRange>)>),
}

/// `levels` 为 Representation 与它的上级，从内到外；`base` 为它的 BaseURL。SegmentTemplate、SegmentList 的属性逐级继承。
pub(crate) fn addressing(levels: [Node; 3], base: &Url) -> Result<Addressing, Error> {
    for name in ["SegmentTemplate", "SegmentList"] {
        let found: Vec<Node> = levels.iter().filter_map(|n| child(*n, name)).collect();
        if !found.is_empty() {
            return explicit(levels[0], &found, base).map(|e| Addressing::Explicit(Box::new(e)));
        }
    }
    let mime = levels.iter().find_map(|n| n.attribute("mimeType"));
    if let Some("text/vtt" | "application/ttml+xml") = mime {
        return Ok(Addressing::Whole(base.clone()));
    }
    let found: Vec<Node> = levels
        .iter()
        .filter_map(|n| child(*n, "SegmentBase"))
        .collect();
    let timescale = timescale(&found)?;
    let offset = inherited(&found, "presentationTimeOffset")?.unwrap_or(0);
    Ok(Addressing::Indexed {
        file: base.clone(),
        offset_us: scale(offset, 1_000_000, timescale),
    })
}

/// 各级的同名元素（从内到外）里最近一级写了的属性 `name`。
fn inherited(found: &[Node], name: &str) -> Result<Option<u64>, Error> {
    let written = found.iter().find(|n| n.has_attribute(name));
    written.map_or(Ok(None), |n| number(*n, name))
}

/// 每秒的刻度数，不为 0；没写时为 1。
fn timescale(found: &[Node]) -> Result<u64, Error> {
    Ok(inherited(found, "timescale")?
        .filter(|t| *t > 0)
        .unwrap_or(1))
}

/// 下一个 Period 里的 `next` 接着这个 Period（时长为 `duration_us`）里的 `previous`：同一条轨、同一个 init 段（或文件），媒
/// 体时间线首尾相接（差不到一帧）。
pub(crate) fn continues(
    previous: &Representation,
    duration_us: Option<u64>,
    next: &Representation,
) -> bool {
    /// init 段（或文件），与 Period 的起点在媒体时间线上的时刻
    fn origin(addressing: &Addressing) -> Option<(&Url, Option<ByteRange>, u64)> {
        match addressing {
            Addressing::Explicit(e) => {
                let init = e.init.as_ref()?;
                Some((&init.uri, init.byte_range, e.micros(e.offset)))
            }
            Addressing::Indexed { file, offset_us } => Some((file, None, *offset_us)),
            Addressing::Whole(_) => None,
        }
    }
    let (Ok(a), Ok(b), Some(duration)) = (&previous.addressing, &next.addressing, duration_us)
    else {
        return false;
    };
    let (Some(a), Some(b)) = (origin(a), origin(b)) else {
        return false;
    };
    previous.id == next.id
        && (a.0, a.1) == (b.0, b.1)
        && b.2.abs_diff(a.2.saturating_add(duration)) < ROUNDING_US
}

/// `found` 为各级的 SegmentTemplate 或 SegmentList，从内到外。
fn explicit(representation: Node, found: &[Node], base: &Url) -> Result<Explicit, Error> {
    let node = found[0];
    let attribute = |name| found.iter().find_map(|n| n.attribute(name));
    let value = |name| inherited(found, name);
    let element = |name| found.iter().find_map(|n| child(*n, name));
    let id = representation
        .attribute("id")
        .unwrap_or_default()
        .to_owned();
    let bandwidth = number(representation, "bandwidth").ok().flatten();
    let init = match (attribute("initialization"), element("Initialization")) {
        (Some(template), _) => {
            let uri = expand(template, &id, bandwidth, None);
            Some((join(node, base, &uri)?, None))
        }
        (None, Some(init)) => Some(resource(init, "sourceURL", "range", base)?),
        (None, None) => None,
    };
    let media = match attribute("media") {
        Some(template) => Media::Template(template.to_owned()),
        None => {
            let listed = found.iter().find(|n| child(**n, "SegmentURL").is_some());
            let listed = listed.into_iter().flat_map(|n| children(*n, "SegmentURL"));
            Media::List(
                listed
                    .map(|n| resource(n, "media", "mediaRange", base))
                    .collect::<Result<_, _>>()?,
            )
        }
    };
    let single = match &media {
        Media::Template(template) => {
            let at = |n| expand(template, &id, bandwidth, Some((n, n)));
            at(1) == at(2)
        }
        Media::List(list) => list.len() <= 1,
    };
    let timing = match (element("SegmentTimeline"), value("duration")?) {
        // 地址里没有编号与时刻：不管写了几片，都是同一个文件
        _ if single => Timing::Even(u64::MAX),
        (Some(timeline), _) => Timing::Timeline(timeline_runs(timeline)?),
        (None, Some(duration)) if duration > 0 => Timing::Even(duration),
        _ => return Err(malformed(node, "没有写分片的时长")),
    };
    Ok(Explicit {
        line: line(node),
        base: base.clone(),
        id,
        bandwidth,
        timescale: timescale(found)?,
        offset: value("presentationTimeOffset")?.unwrap_or(0),
        start_number: value("startNumber")?.unwrap_or(1),
        end_number: value("endNumber")?,
        init: init.map(|(uri, byte_range)| InitSection {
            uri,
            byte_range,
            key: None,
        }),
        timing,
        media,
    })
}

fn timeline_runs(timeline: Node) -> Result<Vec<Run>, Error> {
    children(timeline, "S")
        .map(|s| {
            Ok(Run {
                start: number(s, "t")?,
                number: number(s, "n")?,
                duration: number(s, "d")?
                    .filter(|d| *d > 0)
                    .ok_or_else(|| malformed(s, "S 没有写时长"))?,
                repeat: number(s, "r")?.unwrap_or(0),
            })
        })
        .collect()
}

/// 元素 `node` 写的地址（属性 `uri`，没写时即 `base`）与字节范围（属性 `range`，如 `0-726`，含末字节）。
fn resource(
    node: Node,
    uri: &str,
    range: &str,
    base: &Url,
) -> Result<(Url, Option<ByteRange>), Error> {
    let url = match node.attribute(uri) {
        Some(uri) => join(node, base, uri)?,
        None => base.clone(),
    };
    let Some(text) = node.attribute(range) else {
        return Ok((url, None));
    };
    let parsed = text.split_once('-').and_then(|(first, last)| {
        let offset: u64 = first.trim().parse().ok()?;
        let length = last.trim().parse::<u64>().ok()?.checked_sub(offset)?;
        Some(ByteRange {
            offset,
            length: length.checked_add(1)?,
        })
    });
    let range = parsed.ok_or_else(|| malformed(node, format!("字节范围写错：{text:?}")))?;
    Ok((url, Some(range)))
}

/// 模板 `template` 里的 `$…$` 换成实际的值；`at` 为分片的编号与时刻，init 段没有。认不出的照原样。
fn expand(template: &str, id: &str, bandwidth: Option<u64>, at: Option<(u64, u64)>) -> String {
    let mut text = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('$') {
        text += before;
        let Some((name, after)) = after.split_once('$') else {
            text += "$";
            rest = after;
            break;
        };
        // 数可以写最少几位，如 `Number%05d`
        let (key, width) = name.split_once('%').unwrap_or((name, "1d"));
        let width: usize = width.trim_end_matches('d').parse().unwrap_or(1).min(64);
        let value = match key {
            "Number" => at.map(|(number, _)| number),
            "Time" => at.map(|(_, time)| time),
            "Bandwidth" => bandwidth,
            _ => None,
        };
        match (key, value) {
            ("", _) => text += "$",
            ("RepresentationID", _) => text += id,
            (_, Some(value)) => text += &format!("{value:0width$}"),
            (_, None) => {
                text += "$";
                text += name;
                text += "$";
            }
        }
        rest = after;
    }
    text + rest
}

/// Period 的起点在 `representation` 的媒体时间线上的时刻，微秒。
fn start_us(representation: &Representation) -> i64 {
    let us = match &representation.addressing {
        Ok(Addressing::Explicit(explicit)) => explicit.micros(explicit.offset),
        Ok(Addressing::Indexed { offset_us, .. }) => *offset_us,
        Ok(Addressing::Whole(_)) | Err(_) => 0,
    };
    i64::try_from(us).unwrap_or(i64::MAX)
}

/// 列出 `representation` 在 `period` 里的分片，接在 `segments` 后面；`indexes` 见 [`crate::Presentation::media`]。时间线相接
/// 的 Period 在边界上共用的分片只列一次。
///
/// 简化：分片整个取，跨在 Period 边界上的不裁；音频与视频按各自的媒体时间戳对齐，两者的 presentationTimeOffset 换成秒后
/// 当作相同。见到对不齐的来源时，把差值带到合并。
pub(crate) fn list(
    representation: &Representation,
    period: &Period,
    indexes: &HashMap<Url, Index>,
    segments: &mut Vec<Segment>,
) -> Result<(), Error> {
    // 字幕按自己的时间线写，画面的时间线可以从别处开始
    let local_offset_us = if representation.kind == Kind::Subtitles {
        let media = period.representations.iter();
        let media = media
            .filter(|r| r.kind != Kind::Subtitles)
            .map(start_us)
            .next();
        media.unwrap_or(0) - start_us(representation)
    } else {
        0
    };
    let mut push =
        |uri: &Url, byte_range, start_us: u64, duration_us, init: Option<InitSection>| {
            if segments.len() >= MAX_SEGMENTS {
                return false;
            }
            if let Some(last) = segments.last_mut()
                && (&last.uri, last.byte_range, last.discontinuity)
                    == (uri, byte_range, period.discontinuity)
            {
                // 在前一个 Period 里的时长只算到边界
                last.duration_us = last.duration_us.max(duration_us);
                return true;
            }
            segments.push(Segment {
                sequence: start_us / 1000,
                uri: uri.clone(),
                duration_us,
                byte_range,
                discontinuity: period.discontinuity,
                key: None,
                init,
                gap: false,
                local_offset_us,
            });
            true
        };
    match representation.addressing.as_ref().map_err(Error::clone)? {
        Addressing::Whole(uri) => {
            push(
                uri,
                None,
                period.start_us,
                period.duration_us.unwrap_or(0),
                None,
            );
        }
        Addressing::Indexed { file, offset_us } => {
            let index = indexes.get(file).expect("调用方按 indexed 列出的读过索引");
            let init = InitSection {
                uri: file.clone(),
                byte_range: Some(index.init),
                key: None,
            };
            let end_us = period
                .duration_us
                .map_or(u64::MAX, |d| offset_us.saturating_add(d));
            for s in &index.segments {
                if s.start_us < end_us && s.start_us.saturating_add(s.duration_us) > *offset_us {
                    let start_us = period
                        .start_us
                        .saturating_add(s.start_us)
                        .saturating_sub(*offset_us);
                    push(
                        file,
                        Some(s.range),
                        start_us,
                        s.duration_us,
                        Some(init.clone()),
                    );
                }
            }
        }
        Addressing::Explicit(explicit) => {
            explicit.each(period, |uri, range, start_us, duration_us| {
                push(&uri, range, start_us, duration_us, explicit.init.clone())
            })?;
        }
    }
    Ok(())
}

impl Explicit {
    /// 依次把各分片的地址、字节范围、在呈现时间线上的起点与时长（微秒）交给 `push`，它说收不下（false）时报错。整个在 Period
    /// 之外的不给出。
    fn each(
        &self,
        period: &Period,
        mut push: impl FnMut(Url, Option<ByteRange>, u64, u64) -> bool,
    ) -> Result<(), Error> {
        let malformed = |what: &str| Error::Malformed {
            line: self.line,
            what: what.to_owned(),
        };
        let live = period.available_us.as_ref();
        // 刻度比时长粗时往后取整：不丢末尾不足一个刻度的
        let after = |us: u64| {
            let ticks = u128::from(us) * u128::from(self.timescale);
            let ticks = u64::try_from(ticks.div_ceil(1_000_000)).unwrap_or(u64::MAX);
            self.offset.saturating_add(ticks)
        };
        let period_end = period.duration_us.map(after);
        // 没写有几片时到 Period 结束为止，直播到已整个生成的为止
        let implied_end = |duration: u64| {
            let end = period
                .duration_us
                .map(|us| after(us.saturating_sub(ROUNDING_US).max(1)));
            let complete = live.map(|live| {
                let now = self.offset.saturating_add(self.ticks(live.end));
                now.saturating_sub(duration - 1)
            });
            end.into_iter().chain(complete).min()
        };
        let even;
        let (mut index, mut time, runs) = match &self.timing {
            Timing::Timeline(runs) => (0, 0, &runs[..]),
            &Timing::Even(duration) => {
                let first = live.map_or(0, |live| {
                    let latest = self.ticks(live.end) / duration;
                    let first = self.ticks(live.start).div_ceil(duration);
                    first.max(latest.saturating_sub(MAX_WINDOW))
                });
                let start = self.offset.saturating_add(first.saturating_mul(duration));
                even = [Run {
                    start: None,
                    number: None,
                    duration,
                    repeat: -1,
                }];
                (first, start, &even[..])
            }
        };
        for (i, run) in runs.iter().enumerate() {
            time = run.start.unwrap_or(time);
            if let Some(number) = run.number {
                index = number.saturating_sub(self.start_number);
            }
            let until = match u64::try_from(run.repeat) {
                Ok(repeat) => {
                    let length = run.duration.saturating_mul(repeat.saturating_add(1));
                    Some(time.saturating_add(length))
                }
                Err(_) => {
                    let next = runs.get(i + 1).and_then(|next| next.start);
                    next.or_else(|| implied_end(run.duration))
                }
            };
            if until.is_none() && matches!(self.media, Media::Template(_)) {
                return Err(malformed("推不出有多少个分片：没有写时长"));
            }
            let until = until.into_iter().chain(period_end).min();
            // 整个在 Period 之前的一步跳过
            let before = until.map_or(self.offset, |until| until.min(self.offset));
            let skipped = before.saturating_sub(time) / run.duration;
            time += skipped * run.duration;
            index = index.saturating_add(skipped);
            while until.is_none_or(|until| time < until) {
                let number = self.start_number.saturating_add(index);
                if self.end_number.is_some_and(|end| number > end) {
                    return Ok(());
                }
                let end = time.saturating_add(run.duration);
                if end > self.offset {
                    let Some((uri, range)) = self.locate(index, number, time)? else {
                        return Ok(());
                    };
                    let (offset_us, begin_us) = (self.micros(self.offset), self.micros(time));
                    let mut end_us = self.micros(end);
                    if let Some(length) = period.duration_us {
                        end_us = end_us.min(offset_us.saturating_add(length));
                    }
                    let start_us = period.start_us.saturating_add(begin_us);
                    let start_us = start_us.saturating_sub(offset_us);
                    if !push(uri, range, start_us, end_us.saturating_sub(begin_us)) {
                        return Err(malformed("分片太多"));
                    }
                }
                (time, index) = (end, index.saturating_add(1));
            }
        }
        Ok(())
    }

    /// 第 `index` 个分片（编号 `number`，从刻度 `time` 起）的地址与字节范围；逐个列出的已列完时为 None。
    fn locate(
        &self,
        index: u64,
        number: u64,
        time: u64,
    ) -> Result<Option<(Url, Option<ByteRange>)>, Error> {
        match &self.media {
            Media::List(list) => Ok(list.get(index as usize).cloned()),
            Media::Template(template) => {
                let uri = expand(template, &self.id, self.bandwidth, Some((number, time)));
                let uri = self.base.join(&uri).map_err(|e| Error::Malformed {
                    line: self.line,
                    what: format!("无法解析为 URL：{e}"),
                })?;
                Ok(Some((uri, None)))
            }
        }
    }

    fn micros(&self, ticks: u64) -> u64 {
        scale(ticks, 1_000_000, self.timescale)
    }

    fn ticks(&self, us: u64) -> u64 {
        scale(us, self.timescale, 1_000_000)
    }
}

/// `value` × `numerator` ÷ `denominator`，四舍五入；超出 64 位时为最大值。
pub(crate) fn scale(value: u64, numerator: u64, denominator: u64) -> u64 {
    let product = u128::from(value) * u128::from(numerator) + u128::from(denominator / 2);
    u64::try_from(product / u128::from(denominator)).unwrap_or(u64::MAX)
}
