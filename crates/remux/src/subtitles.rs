//! HLS 与外部文件的字幕轨：逐组读 WebVTT 分片（或外部 WebVTT/SRT/TTML 文件、已有容器内的文本字幕），换到输出时间线，
//! 生成要封进输出的字幕包（Matroska 为 SubRip，MP4 为 mov_text），并留下对齐后的 cue 供另存为文件。
//!
//! 对齐规则（RFC 8216 3.5，与 hls.js 相同）：cue 的媒体时刻为 MPEGTS + (cue − LOCAL)，没有 X-TIMESTAMP-MAP 时本地 0 即
//! 媒体 0；33 位回绕按离本组最早的呈现时刻最近的一种展开（同 [`crate::timing`] 对齐各输入的做法）。同组内偶发丢失
//! X-TIMESTAMP-MAP 的分片沿用本组之前已建立的映射基准；高 PTS 起点直播源全组均无 X-TIMESTAMP-MAP 且按原规则全部落在本组
//! 起点之前时，按相对时间（片内从 0 重置时累计分片时长，否则整体从组起点起算）对齐。开始早于本组起点的从起点开始，结束不
//! 晚于起点的丢掉；起止换到字幕流的时间基（1 毫秒，四舍五入），再去重（见 [`hs_m3u8_subtitle::dedup`]）。解析时跳过的块与
//! 丢掉的 cue 记在 [`Lane::aligned_discarded`]。
//!
//! 封进输出时每路字幕流的起点不往回走：SubRip 后一条的起点不早于前一条的（Matroska 允许重叠），mov_text 的段不早于前一段
//! 的结尾（MP4 同一时刻只有一个样本，起点严格递增）。推到没有长度的与没有文字的 cue 不封进输出，记在
//! [`Lane::packet_discarded`]。

use std::collections::VecDeque;
use std::path::Path;

use hs_m3u8_subtitle::{self as subtitle, Cue, TimestampMap};

use crate::clip::micros;
use crate::timing::wrap_shift_us;
use crate::{
    Clip, Container, Error, ExternalSubtitle, Origin, SubtitleCues, TrackSegments, Unsupported,
};

/// 高 PTS 起点无 X-TIMESTAMP-MAP 回退阈值（微秒）：避开普通点播 TS 常见的 ~1.4s 起始偏移。
const HIGH_PTS_THRESHOLD_US: i64 = 10_000_000;

/// 字幕流的时间基的一个 tick，微秒：WebVTT 的精度为 1 毫秒，Matroska 的时间基也是；cue 的起止先换到它，写出时不再舍入。
pub(crate) const TICK_US: i64 = 1000;

/// 封进输出的字幕编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    /// Matroska 的 S_TEXT/UTF8：每条 cue 一个包，可以重叠
    Subrip,
    /// MP4 的 tx3g：同一时刻只有一个样本，重叠的切成段；清屏的空样本由封装器补
    MovText,
}

impl Codec {
    pub(crate) fn of(container: Container) -> Codec {
        match container {
            Container::Matroska => Codec::Subrip,
            Container::Mp4 => Codec::MovText,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Codec::Subrip => "subrip",
            Codec::MovText => "mov_text",
        }
    }
}

/// 一个待写的字幕包，时刻为输出时间线上的微秒，都是 [`TICK_US`] 的整数倍。
pub(crate) struct Packet {
    pub(crate) start_us: i64,
    /// 大于 0
    pub(crate) duration_us: i64,
    pub(crate) data: Vec<u8>,
}

/// 写入单组 HLS 字幕时的裁切上下文：区分已跳过的前置分片时长与本组首片内的裁切偏移。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GroupClip {
    /// 本组是否处于裁切起点（为 true 时落在起点前被裁掉的 cue 不计入 `aligned_discarded`）
    pub(crate) active: bool,
    /// 跳过的本组前置分片在原播放列表中的总时长（微秒）
    pub(crate) timeline_offset_us: i64,
    /// 本组首片内从首包到实际裁切起点的偏移（微秒）
    pub(crate) in_group_start_us: i64,
}

/// 一条字幕轨在各组间的状态。
pub(crate) struct Lane {
    pub(crate) track: usize,
    /// 正在写的组
    group: usize,
    /// 报错时的来源位置（外部字幕或合并文件输入用 `Origin::Input`）
    origin: Option<Origin>,
    /// 封进输出时的输出流下标与编码；不封时为 None，只留下 cue
    pub(crate) output: Option<(usize, Codec)>,
    /// 本组待写的包，按时刻排列
    pub(crate) queue: VecDeque<Packet>,
    /// 已排进队列的最后一个包的起点与结束：SubRip 的起点、mov_text 的段都不往回走
    last: Option<(i64, i64)>,
    /// 对齐后的 cue，各组依次相接（取出时排序，见 [`Lane::into_cues`]）
    cues: Vec<Cue>,
    /// 解析时按 WebVTT 的规则跳过的块，与对齐后不剩长度或时刻超出范围的 cue
    pub(crate) aligned_discarded: u64,
    /// 封进输出时没有文字的 cue，与被前一个包挡住、推到没有长度的包（SubRip 为 cue，mov_text 为切出的段）
    pub(crate) packet_discarded: u64,
}

impl Lane {
    pub(crate) fn new(track: usize, output: Option<(usize, Codec)>) -> Lane {
        Lane {
            track,
            group: 0,
            origin: None,
            output,
            queue: VecDeque::new(),
            last: None,
            cues: Vec::new(),
            aligned_discarded: 0,
            packet_discarded: 0,
        }
    }

    pub(crate) fn external(origin: Origin, output: Option<(usize, Codec)>) -> Lane {
        Lane {
            track: origin.index(),
            group: 0,
            origin: Some(origin),
            output,
            queue: VecDeque::new(),
            last: None,
            cues: Vec::new(),
            aligned_discarded: 0,
            packet_discarded: 0,
        }
    }

    /// 读第 `group` 组这条轨的分片 `segments`（可以没有），换到输出时间线并排进队列。`reference_us` 为本组各输入里最早的
    /// 呈现时刻（输入时间线，已按回绕对齐），`offset_us` 为本组的偏移：输出时间线上本组从 `reference_us + offset_us`
    /// 开始。`clip` 为本组的裁切上下文：[`GroupClip::active`] 控制起点前被裁掉的 cue 不计入丢掉的，高 PTS 判定先扣除
    /// `timeline_offset_us + in_group_start_us`，避免普通点播跳片裁切误触发相对时间回退。
    pub(crate) fn load_group(
        &mut self,
        group: usize,
        segments: &TrackSegments,
        reference_us: i64,
        offset_us: i64,
        clip: GroupClip,
    ) -> Result<(), Error> {
        self.group = group;
        let at = self.at();
        let clipped = clip.active;
        let start_us = reference_us + offset_us;
        let total_clip_start_us = clip
            .timeline_offset_us
            .saturating_add(clip.in_group_start_us);
        let unclipped_reference_us = reference_us.saturating_sub(total_clip_start_us);
        let continuous_base_us = start_us.saturating_sub(total_clip_start_us);
        let per_seg_base_us = start_us.saturating_sub(clip.in_group_start_us);
        let mut parsed_segments = Vec::with_capacity(segments.segments.len());
        let mut any_map = false;
        let mut total_cues = 0usize;
        for segment in &segments.segments {
            let parsed = read(&segment.path, at)?;
            self.aligned_discarded += parsed.skipped as u64;
            any_map |= parsed.map.is_some();
            total_cues += parsed.cues.len();
            parsed_segments.push((segment.duration_us, parsed));
        }

        let mut cues = Vec::new();
        let mut discarded_here = 0u64;
        let mut last_map: Option<TimestampMap> = None;
        for (_, parsed) in &parsed_segments {
            if let Some(map) = parsed.map {
                last_map = Some(map);
            }
            let effective_map = parsed.map.as_ref().or(last_map.as_ref());
            for cue in &parsed.cues {
                match align(
                    cue.clone(),
                    effective_map,
                    reference_us,
                    offset_us,
                    start_us,
                ) {
                    Some(cue) => cues.push(cue),
                    None if clipped => {}
                    None => discarded_here += 1,
                }
            }
        }

        // 高 PTS 直播源的 WebVTT 常漏写 X-TIMESTAMP-MAP：若全组均无 map 且按原规则全员落在起点前，
        // 按相对时间（分片独立从 0 计时或组内连续相对时间）对齐到未裁切前的基准起点。
        if !any_map
            && total_cues > 0
            && cues.is_empty()
            && unclipped_reference_us >= HIGH_PTS_THRESHOLD_US
        {
            let per_segment = is_per_segment_relative(&parsed_segments);
            let mut seg_offset_us: i64 = 0;
            discarded_here = 0;
            for (duration_us, parsed) in &parsed_segments {
                let shift = if per_segment {
                    per_seg_base_us.saturating_add(seg_offset_us)
                } else {
                    continuous_base_us
                };
                for cue in &parsed.cues {
                    match shift_cue(cue.clone(), shift, start_us) {
                        Some(cue) => cues.push(cue),
                        None if clipped => {}
                        None => discarded_here += 1,
                    }
                }
                seg_offset_us =
                    seg_offset_us.saturating_add(i64::try_from(*duration_us).unwrap_or(i64::MAX));
            }
        } else if !any_map && total_cues > 0 && is_per_segment_relative(&parsed_segments) {
            // 即使 reference_us 接近 0，每片各自从 0 重新计时的无 map 字幕也须累计分片偏移，否则会全部重叠在 0 处。
            cues.clear();
            discarded_here = 0;
            let mut seg_offset_us: i64 = 0;
            for (duration_us, parsed) in &parsed_segments {
                let shift = per_seg_base_us.saturating_add(seg_offset_us);
                for cue in &parsed.cues {
                    match shift_cue(cue.clone(), shift, start_us) {
                        Some(cue) => cues.push(cue),
                        None if clipped => {}
                        None => discarded_here += 1,
                    }
                }
                seg_offset_us =
                    seg_offset_us.saturating_add(i64::try_from(*duration_us).unwrap_or(i64::MAX));
            }
        }

        self.aligned_discarded += discarded_here;
        subtitle::dedup(&mut cues);
        if let Some((_, codec)) = self.output {
            self.queue_packets(&cues, codec, at)?;
        }
        self.cues.extend(cues);
        Ok(())
    }

    /// 加载外部文本字幕文件（WebVTT、SRT 或 TTML），应用 `offset_us` 与输出裁切范围 `[clip_start_us, clip_end_us)`。
    pub(crate) fn load_external(
        &mut self,
        subtitle: &ExternalSubtitle,
        clip_start_us: i64,
        clip_end_us: i64,
    ) -> Result<(), Error> {
        let at = self.at();
        let bytes = std::fs::read(&subtitle.path).map_err(|cause| Error::Io {
            action: "读取",
            path: subtitle.path.clone(),
            cause,
        })?;
        let parsed = subtitle::parse_text(&bytes).map_err(|cause| Error::Subtitle {
            at,
            path: subtitle.path.clone(),
            cause,
        })?;
        self.aligned_discarded += parsed.skipped as u64;
        let cues: Vec<Cue> = parsed
            .cues
            .into_iter()
            .filter_map(|cue| {
                let start = TimestampMap::media_us(parsed.map.as_ref(), cue.start_us)?;
                let end = TimestampMap::media_us(parsed.map.as_ref(), cue.end_us)?;
                Some(Cue {
                    start_us: start.checked_add(subtitle.offset_us)?,
                    end_us: end.checked_add(subtitle.offset_us)?,
                    ..cue
                })
            })
            .collect();
        self.load_cues(cues, clip_start_us, clip_end_us)
    }

    /// 加载已在时间线上的 cue（如从已有容器读出的文本字幕或外部字幕），按 `[clip_start_us, clip_end_us)` 平移到 0 起算。
    pub(crate) fn load_cues(
        &mut self,
        raw_cues: Vec<Cue>,
        clip_start_us: i64,
        clip_end_us: i64,
    ) -> Result<(), Error> {
        let at = self.at();
        let clipped = clip_start_us > 0 || clip_end_us < i64::MAX;
        let limit_us = if clip_end_us < i64::MAX {
            clip_end_us.saturating_sub(clip_start_us)
        } else {
            i64::MAX
        };
        let mut cues = Vec::new();
        for cue in raw_cues {
            let Some(mut shifted) = shift_cue(cue, -clip_start_us, 0) else {
                if !clipped {
                    self.aligned_discarded += 1;
                }
                continue;
            };
            if shifted.start_us >= limit_us {
                continue;
            }
            shifted.end_us = shifted.end_us.min(limit_us);
            if shifted.end_us <= shifted.start_us {
                continue;
            }
            cues.push(shifted);
        }
        subtitle::dedup(&mut cues);
        if let Some((_, codec)) = self.output {
            self.queue_packets(&cues, codec, at)?;
        }
        self.cues.extend(cues);
        Ok(())
    }

    /// 本组对齐后的 `cues`（按起点排序）生成字幕包排进队列，起点不往回走、没有文字的不写（见模块说明）。
    fn queue_packets(&mut self, cues: &[Cue], codec: Codec, at: Origin) -> Result<(), Error> {
        match codec {
            Codec::Subrip => {
                for cue in cues {
                    let text = subtitle::srt_text(&cue.text);
                    let start_us = self
                        .last
                        .map_or(cue.start_us, |(last_start, _)| cue.start_us.max(last_start));
                    if text.is_empty() || cue.end_us <= start_us {
                        self.packet_discarded += 1;
                        continue;
                    }
                    self.push(Packet {
                        start_us,
                        duration_us: cue.end_us - start_us,
                        data: text.into_bytes(),
                    });
                }
            }
            Codec::MovText => {
                let texted: Vec<Cue> = cues
                    .iter()
                    .filter(|cue| !subtitle::plain_text(&cue.text).is_empty())
                    .cloned()
                    .collect();
                self.packet_discarded += (cues.len() - texted.len()) as u64;
                // 空档不写空样本：链接的 FFmpeg 的 movenc 在任何一路的包越过上一个字幕样本的结尾时自己补一个清屏的空样本
                // （mov_write_packet 与 mov_write_trailer），自己再写会多出一个；slices 不给空档出段
                for slice in subtitle::slices(&texted) {
                    let start_us = self
                        .last
                        .map_or(slice.start_us, |(_, end)| slice.start_us.max(end));
                    if slice.end_us <= start_us {
                        self.packet_discarded += 1;
                        continue;
                    }
                    let data = subtitle::mov_text_sample(&slice.text).map_err(|too_long| {
                        Error::Unsupported(Unsupported::SubtitleTooLong {
                            at,
                            bytes: too_long.0,
                        })
                    })?;
                    self.push(Packet {
                        start_us,
                        duration_us: slice.end_us - start_us,
                        data,
                    });
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, packet: Packet) {
        self.last = Some((packet.start_us, packet.start_us + packet.duration_us));
        self.queue.push_back(packet);
    }

    /// 各组对齐后的 cue，到 `end_us`（输出时间线上的微秒，到结尾为 [`i64::MAX`]）为止，跨过它的截短；按起点排列（起点相同
    /// 的保持原来的先后）：前一组里起点晚于画面结尾的 cue 可以晚于后一组开头的。
    pub(crate) fn into_cues(mut self, end_us: i64) -> Vec<Cue> {
        self.cues.retain(|c| c.start_us < end_us);
        for cue in &mut self.cues {
            cue.end_us = cue.end_us.min(end_us);
        }
        self.cues.sort_by_key(|c| c.start_us);
        self.cues
    }

    /// 正在写的组里的这条轨，报错时用。
    pub(crate) fn at(&self) -> Origin {
        self.origin.unwrap_or(Origin::Track {
            group: self.group,
            track: self.track,
        })
    }

    /// 队首的包在输出时间线上的起点。
    pub(crate) fn front_us(&self) -> Option<i64> {
        self.queue.front().map(|p| p.start_us)
    }
}

/// 纯字幕对齐导出（不经 FFmpeg）：用于仅下字幕任务。`groups` 按不连续段组组织，每组各轨对应一条字幕轨；
/// `clip` 有值时按播放列表时间线精确裁切 `[clip.start, clip.end)` 并平移至 0 起算。
pub fn align_subtitles(
    groups: &[Vec<TrackSegments>],
    clip: Option<Clip>,
) -> Result<Vec<SubtitleCues>, Error> {
    let track_count = groups.first().map_or(0, Vec::len);
    align_subtitles_from(groups, &vec![0; track_count], clip)
}

/// 同 [`align_subtitles`]，另接受每条字幕轨在原播放列表时间线上的首片起点 `track_starts_us`（微秒）：
/// 当下载阶段已按 `clip` 跳过前置分片时，各轨按自身实际首片起点还原原时间线，再统一按 `[clip.start, clip.end)` 裁切。
pub fn align_subtitles_from(
    groups: &[Vec<TrackSegments>],
    track_starts_us: &[i64],
    clip: Option<Clip>,
) -> Result<Vec<SubtitleCues>, Error> {
    crate::clip::check_clip(clip)?;
    let first = groups.first().ok_or(Error::NoGroups)?;
    let track_count = first.len();
    for (group, tracks) in groups.iter().enumerate() {
        if tracks.len() != track_count {
            return Err(Error::TrackCount {
                group,
                expected: track_count,
                found: tracks.len(),
            });
        }
    }
    let clip_start_us = clip.map_or(0, |c| micros(c.start));
    let clip_end_us = clip.and_then(|c| c.end).map_or(i64::MAX, micros);
    let mut lanes: Vec<Lane> = (0..track_count).map(|t| Lane::new(t, None)).collect();
    let mut track_cursors: Vec<i64> = (0..track_count)
        .map(|t| track_starts_us.get(t).copied().unwrap_or(0))
        .collect();
    for (group_index, tracks) in groups.iter().enumerate() {
        let mut group_end_us = 0i64;
        for (track_index, segments) in tracks.iter().enumerate() {
            let at = Origin::Track {
                group: group_index,
                track: track_index,
            };
            let cursor_us = track_cursors[track_index];
            let (reference_us, base_us) =
                first_group_reference(segments, at, group_index == 0, cursor_us)?;
            let offset_us = base_us.saturating_sub(reference_us);
            lanes[track_index].load_group(
                group_index,
                segments,
                reference_us,
                offset_us,
                GroupClip::default(),
            )?;
            let track_dur_us = segments
                .segments
                .iter()
                .map(|s| i64::try_from(s.duration_us).unwrap_or(i64::MAX))
                .fold(0i64, i64::saturating_add);
            group_end_us = group_end_us.max(cursor_us.saturating_add(track_dur_us));
        }
        track_cursors.fill(group_end_us);
    }
    let mut out = Vec::with_capacity(track_count);
    for lane in lanes {
        let discarded = lane.aligned_discarded;
        let all = lane.into_cues(i64::MAX);
        if clip.is_some() {
            let mut clipped_lane = Lane::new(0, None);
            clipped_lane.aligned_discarded = discarded;
            clipped_lane.load_cues(all, clip_start_us, clip_end_us)?;
            let total_discarded = clipped_lane.aligned_discarded;
            out.push(SubtitleCues {
                discarded_cues: total_discarded,
                cues: clipped_lane.into_cues(i64::MAX),
            });
        } else {
            out.push(SubtitleCues {
                discarded_cues: discarded,
                cues: all,
            });
        }
    }
    Ok(out)
}

/// 纯字幕模式下估算单组媒体参考起点 `reference_us` 与输出时间线基准 `base_us`。
fn first_group_reference(
    segments: &TrackSegments,
    at: Origin,
    is_first_group: bool,
    timeline_start_us: i64,
) -> Result<(i64, i64), Error> {
    let mut parsed_segments = Vec::with_capacity(segments.segments.len());
    let mut origins = Vec::new();
    let mut min_start_us = i64::MAX;
    let mut max_end_us = 0i64;
    for segment in &segments.segments {
        let parsed = read(&segment.path, at)?;
        if let Some(map) = parsed.map
            && let Some(origin) = TimestampMap::media_us(Some(&map), 0)
        {
            origins.push(origin.max(0));
        }
        for cue in &parsed.cues {
            min_start_us = min_start_us.min(cue.start_us);
            max_end_us = max_end_us.max(cue.end_us);
        }
        parsed_segments.push((segment.duration_us, parsed));
    }
    let reference = origins.first().copied().unwrap_or(0);
    if !is_first_group || timeline_start_us <= 0 {
        return Ok((reference, timeline_start_us));
    }
    if !origins.is_empty() {
        let constant_origin = origins.iter().all(|&o| o == reference);
        let first_dur = segments
            .segments
            .first()
            .map_or(0, |s| i64::try_from(s.duration_us).unwrap_or(i64::MAX));
        let looks_global = constant_origin
            && (min_start_us >= timeline_start_us
                || max_end_us > first_dur.saturating_add(2_000_000));
        return Ok((reference, if looks_global { 0 } else { timeline_start_us }));
    }
    if is_per_segment_relative(&parsed_segments) {
        return Ok((0, timeline_start_us));
    }
    let single_segment_zero_based = parsed_segments.len() == 1
        && min_start_us < timeline_start_us
        && max_end_us
            <= i64::try_from(parsed_segments[0].0)
                .unwrap_or(i64::MAX)
                .saturating_add(1_000_000);
    Ok((
        0,
        if single_segment_zero_based {
            timeline_start_us
        } else {
            0
        },
    ))
}

/// 判断无 X-TIMESTAMP-MAP 的多片字幕是否为每片各自从 0 重新计时：至少两片含 cue，不存在与前一片完全相同的跨片重复 cue
/// （重复 cue 证明各片共享同一条全局时间线），且存在后一片最早 cue 起点严格小于前序分片累计时长的一半、同时早于前一片最后
/// cue 终点。
fn is_per_segment_relative(segments: &[(u64, subtitle::WebVtt)]) -> bool {
    let mut prev_cues: Option<&[Cue]> = None;
    let mut prev_max_end: Option<i64> = None;
    let mut elapsed_us: i64 = 0;
    let mut resets = 0usize;
    let mut non_empty = 0usize;
    for (duration_us, parsed) in segments {
        if let (Some(min_start), Some(max_end)) = (
            parsed.cues.iter().map(|c| c.start_us).min(),
            parsed.cues.iter().map(|c| c.end_us).max(),
        ) {
            if let Some(previous) = prev_cues
                && parsed.cues.iter().any(|c| {
                    previous.iter().any(|p| {
                        p.start_us == c.start_us && p.end_us == c.end_us && p.text == c.text
                    })
                })
            {
                return false;
            }
            non_empty += 1;
            if let Some(prev_end) = prev_max_end
                && min_start < prev_end
                && min_start < elapsed_us / 2
            {
                resets += 1;
            }
            prev_cues = Some(&parsed.cues);
            prev_max_end = Some(max_end);
        }
        elapsed_us = elapsed_us.saturating_add(i64::try_from(*duration_us).unwrap_or(i64::MAX));
    }
    non_empty >= 2 && resets > 0
}

fn shift_cue(mut cue: Cue, shift_us: i64, floor_us: i64) -> Option<Cue> {
    let start = cue.start_us.checked_add(shift_us)?.max(floor_us);
    let end = cue.end_us.checked_add(shift_us)?;
    let (start, end) = (to_tick(start)?, to_tick(end)?);
    if end <= start {
        return None;
    }
    cue.start_us = start;
    cue.end_us = end;
    Some(cue)
}

/// 一条 cue 换到输出时间线：媒体时刻（见模块说明）展开回绕、加上 `offset_us`，开始早于本组起点 `start_us` 的从起点开始，
/// 起止换到 [`TICK_US`] 的整数倍（四舍五入）。不剩长度或时刻超出 i64 时为 None。
fn align(
    mut cue: Cue,
    map: Option<&TimestampMap>,
    reference_us: i64,
    offset_us: i64,
    start_us: i64,
) -> Option<Cue> {
    let output = |us| {
        let media = TimestampMap::media_us(map, us)?;
        let unwrapped = media.checked_add(wrap_shift_us(media.checked_sub(reference_us)?))?;
        unwrapped.checked_add(offset_us)
    };
    let start = output(cue.start_us)?.max(start_us);
    let (start, end) = (to_tick(start)?, to_tick(output(cue.end_us)?)?);
    if end <= start {
        return None;
    }
    cue.start_us = start;
    cue.end_us = end;
    Some(cue)
}

/// 微秒换成 [`TICK_US`] 的整数倍，四舍五入；超出 i64 时为 None。
fn to_tick(us: i64) -> Option<i64> {
    us.checked_add(TICK_US / 2)?
        .div_euclid(TICK_US)
        .checked_mul(TICK_US)
}

/// 读并解析一个字幕分片：文件出错为 [`Error::Io`]，内容不是 WebVTT 为 [`Error::Subtitle`]。
fn read(path: &Path, at: Origin) -> Result<subtitle::WebVtt, Error> {
    let bytes = std::fs::read(path).map_err(|cause| Error::Io {
        action: "读取",
        path: path.to_path_buf(),
        cause,
    })?;
    subtitle::parse(&bytes).map_err(|cause| Error::Subtitle {
        at,
        path: path.to_path_buf(),
        cause,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start_us: i64, end_us: i64) -> Cue {
        Cue {
            start_us,
            end_us,
            id: None,
            settings: String::new(),
            text: "x".into(),
        }
    }

    /// 开始早于本组起点的从起点开始，起点落在毫秒中间时四舍五入，不足一个 tick 的丢掉；结束晚于什么都不截；换算溢出的
    /// 丢掉；33 位回绕按参照展开。
    #[test]
    fn cues_are_moved_to_the_group_start_and_snapped_to_milliseconds() {
        let aligned = |c: Cue| align(c, None, 0, 0, 9_999_600).map(|c| (c.start_us, c.end_us));
        assert_eq!(aligned(cue(9_000_000, 10_000_000)), None);
        assert_eq!(aligned(cue(9_000_000, 10_000_400)), None);
        assert_eq!(
            aligned(cue(9_000_000, 10_500_000)),
            Some((10_000_000, 10_500_000))
        );
        assert_eq!(
            aligned(cue(19_000_000, 25_000_000)),
            Some((19_000_000, 25_000_000))
        );
        assert_eq!(aligned(cue(i64::MAX - 10, i64::MAX)), None);

        // 2^33 × 100 / 9 微秒，四舍五入
        let wrap = 95_443_717_689;
        let near_wrap = align(cue(wrap - 1_000, wrap + 2_000), None, 1_000, 0, 0);
        assert_eq!(near_wrap.map(|c| (c.start_us, c.end_us)), Some((0, 2_000)));
    }

    #[test]
    fn high_pts_live_subtitles_without_map_align_relatively_and_dedup_cross_segment() {
        let dir = std::env::temp_dir().join("hs_m3u8_remux_high_pts_sub_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. 高 PTS (10 小时 = 36_000s) 无 map，两片连续相对时间
        let s0 = dir.join("c0.vtt");
        let s1 = dir.join("c1.vtt");
        std::fs::write(&s0, "WEBVTT\n\n00:00.200 --> 00:01.800\n第一句\n").unwrap();
        std::fs::write(&s1, "WEBVTT\n\n00:02.100 --> 00:03.500\n第二句\n").unwrap();
        let segs = TrackSegments {
            init: None,
            segments: vec![
                crate::Segment {
                    path: s0,
                    duration_us: 2_000_000,
                },
                crate::Segment {
                    path: s1,
                    duration_us: 2_000_000,
                },
            ],
            gaps: Vec::new(),
        };
        let high_pts = 36_000_000_000i64;
        let mut lane = Lane::new(1, None);
        lane.load_group(0, &segs, high_pts, -high_pts, GroupClip::default())
            .unwrap();
        let got: Vec<(i64, i64, String)> = lane
            .into_cues(i64::MAX)
            .into_iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text))
            .collect();
        assert_eq!(
            got,
            [
                (200, 1800, "第一句".to_owned()),
                (2100, 3500, "第二句".to_owned()),
            ]
        );

        // 2. 高 PTS 无 map，每片各自从 0 重新计时
        let r0 = dir.join("r0.vtt");
        let r1 = dir.join("r1.vtt");
        std::fs::write(&r0, "WEBVTT\n\n00:00.200 --> 00:01.500\n片零\n").unwrap();
        std::fs::write(&r1, "WEBVTT\n\n00:00.300 --> 00:01.600\n片一\n").unwrap();
        let reset_segs = TrackSegments {
            init: None,
            segments: vec![
                crate::Segment {
                    path: r0,
                    duration_us: 2_000_000,
                },
                crate::Segment {
                    path: r1,
                    duration_us: 2_000_000,
                },
            ],
            gaps: Vec::new(),
        };
        let mut lane_reset = Lane::new(1, None);
        lane_reset
            .load_group(0, &reset_segs, high_pts, -high_pts, GroupClip::default())
            .unwrap();
        let got_reset: Vec<(i64, i64, String)> = lane_reset
            .into_cues(i64::MAX)
            .into_iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text))
            .collect();
        assert_eq!(
            got_reset,
            [
                (200, 1500, "片零".to_owned()),
                (2300, 3600, "片一".to_owned()),
            ]
        );

        // 3. 跨片重复 cue（全局时间线）不误判为每片归零，照常去重为 1 条
        let d0 = dir.join("d0.vtt");
        let d1 = dir.join("d1.vtt");
        let shared = "WEBVTT\n\n00:00.300 --> 00:01.200\n跨片\n";
        std::fs::write(&d0, shared).unwrap();
        std::fs::write(&d1, shared).unwrap();
        let dup_segs = TrackSegments {
            init: None,
            segments: vec![
                crate::Segment {
                    path: d0,
                    duration_us: 1_000_000,
                },
                crate::Segment {
                    path: d1,
                    duration_us: 1_000_000,
                },
            ],
            gaps: Vec::new(),
        };
        let mut lane_dup = Lane::new(1, None);
        lane_dup
            .load_group(0, &dup_segs, 0, 0, GroupClip::default())
            .unwrap();
        assert_eq!(lane_dup.into_cues(i64::MAX).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 复核回归：普通点播 PTS=0 经 --clip 15:35 不得因 reference_us >= 10s 复活已裁掉的台词；
    /// 固定非零 X-TIMESTAMP-MAP 的全局时间线字幕在 clip 下不重复叠加偏移；
    /// 多组多字幕轨首片起点不同时在第 1 组严格对齐无漂移。
    #[test]
    fn clip_and_multi_group_subtitle_alignment_regressions() {
        let dir = std::env::temp_dir().join("hs_m3u8_remux_clip_sub_regressions");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. 普通点播无 map：起点从 0 裁到 15s，12.5..14.5s 台词已被裁掉，不得触发高 PTS 回退而复活
        let pre = dir.join("pre_clip.vtt");
        std::fs::write(&pre, "WEBVTT\n\n00:12.500 --> 00:14.500\n已裁掉\n").unwrap();
        let pre_segs = TrackSegments {
            init: None,
            segments: vec![crate::Segment {
                path: pre,
                duration_us: 5_000_000,
            }],
            gaps: Vec::new(),
        };
        let clip_start = 15_000_000i64;
        let mut clipped_lane = Lane::new(1, None);
        clipped_lane
            .load_group(
                0,
                &pre_segs,
                clip_start,
                -clip_start,
                GroupClip {
                    active: true,
                    timeline_offset_us: clip_start,
                    in_group_start_us: 0,
                },
            )
            .unwrap();
        assert_eq!(clipped_lane.aligned_discarded, 0);
        assert!(
            clipped_lane.into_cues(i64::MAX).is_empty(),
            "普通点播跳片边界裁切后不得复活起点前的台词"
        );

        // 1b. 真实高 PTS (36_000s) 跳片 15s + 组内裁 2s：连续相对时间扣 17s，每片归零仅扣 2s
        let hi_cont = dir.join("hi_cont.vtt");
        std::fs::write(
            &hi_cont,
            "WEBVTT\n\n00:16.000 --> 00:16.800\n前\n\n00:18.000 --> 00:19.000\n中\n",
        )
        .unwrap();
        let hi_clip = GroupClip {
            active: true,
            timeline_offset_us: 15_000_000,
            in_group_start_us: 2_000_000,
        };
        let hi_ref = 36_000_000_000i64 + 17_000_000;
        let mut hi_cont_lane = Lane::new(1, None);
        hi_cont_lane
            .load_group(
                0,
                &TrackSegments {
                    init: None,
                    segments: vec![crate::Segment {
                        path: hi_cont,
                        duration_us: 5_000_000,
                    }],
                    gaps: Vec::new(),
                },
                hi_ref,
                -hi_ref,
                hi_clip,
            )
            .unwrap();
        assert_eq!(hi_cont_lane.aligned_discarded, 0);
        let got_hi_cont: Vec<(i64, i64, String)> = hi_cont_lane
            .into_cues(i64::MAX)
            .into_iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text))
            .collect();
        assert_eq!(got_hi_cont, [(1000, 2000, "中".to_owned())]);

        let hi_p0 = dir.join("hi_p0.vtt");
        let hi_p1 = dir.join("hi_p1.vtt");
        std::fs::write(&hi_p0, "WEBVTT\n\n00:02.500 --> 00:03.500\n片零有效\n").unwrap();
        std::fs::write(&hi_p1, "WEBVTT\n\n00:00.500 --> 00:01.500\n片一有效\n").unwrap();
        let mut hi_per_lane = Lane::new(1, None);
        hi_per_lane
            .load_group(
                0,
                &TrackSegments {
                    init: None,
                    segments: vec![
                        crate::Segment {
                            path: hi_p0,
                            duration_us: 5_000_000,
                        },
                        crate::Segment {
                            path: hi_p1,
                            duration_us: 5_000_000,
                        },
                    ],
                    gaps: Vec::new(),
                },
                hi_ref,
                -hi_ref,
                hi_clip,
            )
            .unwrap();
        let got_hi_per: Vec<(i64, i64, String)> = hi_per_lane
            .into_cues(i64::MAX)
            .into_iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text))
            .collect();
        assert_eq!(
            got_hi_per,
            [
                (500, 1500, "片零有效".to_owned()),
                (3500, 4500, "片一有效".to_owned()),
            ]
        );

        // 2. 固定非零 X-TIMESTAMP-MAP（MPEGTS:126000 = 1.4s）全局时间线，在 clip 4..8s 下不重复加 4s
        let m0 = dir.join("map_fixed.vtt");
        std::fs::write(
            &m0,
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:126000,LOCAL:00:00:00.000\n\n\
             00:04.500 --> 00:05.500\n精准对齐\n",
        )
        .unwrap();
        let fixed_groups = vec![vec![TrackSegments {
            init: None,
            segments: vec![crate::Segment {
                path: m0,
                duration_us: 4_000_000,
            }],
            gaps: Vec::new(),
        }]];
        let aligned_fixed = align_subtitles_from(
            &fixed_groups,
            &[4_000_000],
            Some(Clip {
                start: std::time::Duration::from_secs(4),
                end: Some(std::time::Duration::from_secs(8)),
            }),
        )
        .unwrap();
        let got_fixed: Vec<(i64, i64, String)> = aligned_fixed[0]
            .cues
            .iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000, c.text.clone()))
            .collect();
        assert_eq!(got_fixed, [(500, 1500, "精准对齐".to_owned())]);

        // 3. 多组多字幕轨：第 0 组轨 0 从 2s 起共 4s（止于 6s），轨 1 从 4s 起共 2s（也止于 6s）；
        //    第 1 组两条轨应统一从 6s 起算，不得因轨 0 长度把轨 1 推到 8s
        let g0_t0 = dir.join("g0_t0.vtt");
        let g0_t1 = dir.join("g0_t1.vtt");
        let g1_t0 = dir.join("g1_t0.vtt");
        let g1_t1 = dir.join("g1_t1.vtt");
        std::fs::write(&g0_t0, "WEBVTT\n\n00:04.200 --> 00:05.000\n组0轨0\n").unwrap();
        std::fs::write(&g0_t1, "WEBVTT\n\n00:04.200 --> 00:05.000\n组0轨1\n").unwrap();
        std::fs::write(
            &g1_t0,
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n00:00.500 --> 00:01.500\n组1轨0\n",
        )
        .unwrap();
        std::fs::write(
            &g1_t1,
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n00:00.500 --> 00:01.500\n组1轨1\n",
        )
        .unwrap();
        let multi_groups = vec![
            vec![
                TrackSegments {
                    init: None,
                    segments: vec![crate::Segment {
                        path: g0_t0,
                        duration_us: 4_000_000,
                    }],
                    gaps: Vec::new(),
                },
                TrackSegments {
                    init: None,
                    segments: vec![crate::Segment {
                        path: g0_t1,
                        duration_us: 2_000_000,
                    }],
                    gaps: Vec::new(),
                },
            ],
            vec![
                TrackSegments {
                    init: None,
                    segments: vec![crate::Segment {
                        path: g1_t0,
                        duration_us: 2_000_000,
                    }],
                    gaps: Vec::new(),
                },
                TrackSegments {
                    init: None,
                    segments: vec![crate::Segment {
                        path: g1_t1,
                        duration_us: 2_000_000,
                    }],
                    gaps: Vec::new(),
                },
            ],
        ];
        let aligned_multi = align_subtitles_from(
            &multi_groups,
            &[2_000_000, 4_000_000],
            Some(Clip {
                start: std::time::Duration::from_secs(4),
                end: Some(std::time::Duration::from_secs(8)),
            }),
        )
        .unwrap();
        let times_t0: Vec<(i64, i64)> = aligned_multi[0]
            .cues
            .iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000))
            .collect();
        let times_t1: Vec<(i64, i64)> = aligned_multi[1]
            .cues
            .iter()
            .map(|c| (c.start_us / 1000, c.end_us / 1000))
            .collect();
        assert_eq!(times_t0, [(200, 1000), (2500, 3500)]);
        assert_eq!(times_t1, [(200, 1000), (2500, 3500)]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
