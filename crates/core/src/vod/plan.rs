//! 点播计划与摘要（纯计算）：每条轨要下载的分片与 init 段、不连续段组，以及不下载的分片。

use std::ops::Range;
use std::time::Duration;

use hs_m3u8_hls::{InitSection, Segment};
use sha2::{Digest, Sha256};

use crate::ident::{Fingerprint, hex};
use hs_m3u8_remux::{Clip, Streams};

use crate::resolve::{self, ResolvedTrack};
use crate::{Error, MissReason, Missed, Unsupported};

/// 点播计划中的一条轨。
pub(crate) struct Track {
    /// 要下载的分片，按播放顺序
    pub segments: Vec<Segment>,
    /// 各分片在所属不连续段组内相对组起点的偏移（微秒，含前置 EXT-X-GAP 分片时长），与 `segments` 一一对应
    offsets_us: Vec<u64>,
    /// 不下载的分片的序号与原因，按播放顺序：来源标了 EXT-X-GAP 的（[`MissReason::Gap`]），所在的不连续段有音视频轨只有
    /// GAP 分片、合并不进输出的（[`MissReason::Unmergeable`]），字幕轨所在的不连续段在音视频轨里没有的
    /// （[`MissReason::NoMatchingDiscontinuity`]）
    pub skipped: Vec<(u64, MissReason)>,
    /// 要下载的分片用到的 init 段，按首次出现排序、不重复
    pub inits: Vec<InitSection>,
}

/// 一条轨的一段（不连续段）分片去哪里。
enum Placement {
    /// 进第几个可合并的组
    Group(usize),
    /// 不下载，原因为它（标了 EXT-X-GAP 的分片仍记为 [`MissReason::Gap`]）
    Skip(MissReason),
}

impl Track {
    /// 一条轨的分片 `segments` 按所在的段（`runs`，不连续段序号与分片下标范围）分拣，每段去哪里由 `place` 按序号定；另返回
    /// `groups` 个可合并组里这条轨的分片在 `segments` 中的下标范围，没有分片的组为空范围。
    fn new(
        segments: &[Segment],
        runs: &[(u64, Range<usize>)],
        groups: usize,
        place: impl Fn(u64) -> Placement,
    ) -> (Self, Vec<Range<usize>>, Vec<u64>) {
        let mut track = Track {
            segments: Vec::new(),
            offsets_us: Vec::new(),
            skipped: Vec::new(),
            inits: Vec::new(),
        };
        let mut ranges: Vec<Option<Range<usize>>> = vec![None; groups];
        let mut group_durations_us = vec![0u64; groups];
        // 各段按播放顺序，可合并的组也按播放顺序：段落进的组号递增，分片下标随之递增
        for (number, run) in runs {
            let placement = place(*number);
            let start = track.segments.len();
            let mut offset_us = 0u64;
            for s in &segments[run.clone()] {
                match &placement {
                    _ if s.gap => track.skipped.push((s.sequence, MissReason::Gap)),
                    Placement::Skip(reason) => track.skipped.push((s.sequence, reason.clone())),
                    Placement::Group(_) => {
                        track.segments.push(s.clone());
                        track.offsets_us.push(offset_us);
                    }
                }
                offset_us = offset_us.saturating_add(s.duration_us);
            }
            if let Placement::Group(group) = placement {
                ranges[group] = Some(start..track.segments.len());
                group_durations_us[group] = offset_us;
            }
        }
        for init in track.segments.iter().filter_map(|s| s.init.as_ref()) {
            if !track.inits.contains(init) {
                track.inits.push(init.clone());
            }
        }
        // 没有分片落进的组给空范围，起点接着前一组
        let mut next = 0;
        let ranges = ranges
            .into_iter()
            .map(|range| {
                let range = range.unwrap_or(next..next);
                next = range.end;
                range
            })
            .collect();
        (track, ranges, group_durations_us)
    }

    /// 分片所用 init 段在 `inits` 中的下标；无 init 段时为 None。
    pub(crate) fn init_index(&self, segment: &Segment) -> Option<usize> {
        let init = segment.init.as_ref()?;
        let index = self.inits.iter().position(|i| i == init);
        Some(index.expect("inits 含本轨所有分片的 init 段"))
    }
}

pub(crate) struct Plan {
    pub tracks: Vec<Track>,
    /// 不连续段组，按播放顺序；每组为各轨在组内的分片下标范围（轨道顺序同 `tracks`）。音视频轨的范围都不为空，字幕轨在
    /// 这一组里没有分片时为空
    pub groups: Vec<Vec<Range<usize>>>,
    /// 各可合并组在统一播放时间线上的基准起点（微秒），按第一条音视频轨前序各组总时长累计
    group_starts_us: Vec<u64>,
    /// 音视频轨的轨号（仅下字幕时为空）
    media: Vec<usize>,
    /// 见 [`Plan::digest`]
    digest: String,
    /// 各轨独立的分片身份摘要（见 [`Plan::track_digests`]）
    track_digests: Vec<String>,
    /// 只要一段时
    clip: Option<Clipping>,
}

/// 只要的一段（见 [`crate::JobRequest::clip`]）在播放列表时间线与输出时间线之间的换算。
#[derive(Debug, Clone)]
pub(crate) struct Clipping {
    clip: Clip,
    /// 可合并的各组里第一条音视频轨下载的部分在播放列表时间线上的起止，微秒；输出里首尾相接
    spans: Vec<Range<u64>>,
    /// 各轨在首个可合并组里实际保留的首片在原播放列表时间线上的起点（微秒），与计划轨号一一对应
    track_starts_us: Vec<u64>,
    /// 开头还可以往前多取一个分片：前面还有相接的
    extendable: bool,
}

impl Clipping {
    /// 原始请求的播放列表时间线裁切范围。
    pub(crate) fn clip(&self) -> Clip {
        self.clip
    }

    /// 实际下载的首个可合并组在原播放列表时间线上的起点（微秒）。
    pub(crate) fn source_start_us(&self) -> u64 {
        self.spans.first().map_or(0, |s| s.start)
    }

    /// 各轨在首个可合并组里实际保留的首片在原播放列表时间线上的起点（微秒）。
    pub(crate) fn track_source_starts_us(&self) -> &[u64] {
        &self.track_starts_us
    }

    /// 输出（不裁时）时间线上的这一段。
    pub(crate) fn wanted(&self) -> Clip {
        let place = |time: Duration| {
            let time = micros(time);
            let before = |s: &Range<u64>| time.clamp(s.start, s.end) - s.start;
            Duration::from_micros(self.spans.iter().map(before).sum())
        };
        Clip {
            start: place(self.clip.start),
            end: self.clip.end.map(place),
        }
    }

    /// 开头还可以往前多取。
    pub(crate) fn extendable(&self) -> bool {
        self.extendable
    }

    /// 起点离下载的第一个分片的开头多久。
    pub(crate) fn lead(&self) -> Duration {
        let first = self.spans.first().expect("至少一组可合并").start;
        self.clip.start.saturating_sub(Duration::from_micros(first))
    }

    /// 输出（不裁时）时间线上的时刻 `time` 在播放列表时间线上的位置。
    pub(crate) fn source_time(&self, time: Duration) -> Duration {
        let mut left = micros(time);
        let (last, earlier) = self.spans.split_last().expect("至少一组可合并");
        for span in earlier {
            let length = span.end - span.start;
            if left < length {
                return Duration::from_micros(span.start + left);
            }
            left -= length;
        }
        Duration::from_micros(last.start + left)
    }
}

/// 微秒；大到无法表示的按最大值。
fn micros(time: Duration) -> u64 {
    u64::try_from(time.as_micros()).unwrap_or(u64::MAX)
}

impl Plan {
    /// 点播计划；`streams` 为各轨的取流方式，字幕轨（[`Streams::Subtitles`]）不参与分组。音视频各轨的不连续段序列须相同
    /// （含标了 EXT-X-GAP 的分片），否则报 [`Unsupported::DiscontinuityMismatch`]；有音视频轨在某段里只有 GAP 分片时这段
    /// 合并不了，各轨在这段的分片都不下载；没有一段合并得了时报 [`Unsupported::NoMergeableGroup`]；音视频轨的播放列表没有
    /// 分片时报 [`Unsupported::EmptyPlaylist`]。字幕轨的分片按不连续段序号落进同号的组：同号的段合并不了的不下载
    /// （[`MissReason::Unmergeable`]），音视频轨里没有这个序号的不下载（[`MissReason::NoMatchingDiscontinuity`]）；一组里
    /// 没有字幕分片的这一组就没有字幕，字幕播放列表为空也可以。要下载的分片取不到
    /// key（见 [`resolve::require_key_uris`]，`custom_key` 为请求给了自定义 key）时报 [`Unsupported::KeyWithoutUri`]。`clip`
    /// 有值时只计划这一段的分片，开头往前多取那么多个（见 [`keep_clip`]）。
    pub(crate) fn new(
        mut tracks: Vec<ResolvedTrack>,
        streams: &[Streams],
        custom_key: bool,
        clip: Option<(Clip, usize)>,
    ) -> Result<Self, Error> {
        assert_eq!(tracks.len(), streams.len(), "每条轨一种取流方式");
        let seg_slices: Vec<&[Segment]> = tracks.iter().map(|t| &t.playlist.segments[..]).collect();
        let digest = digest(&seg_slices, clip.map(|(clip, _)| clip));
        let track_digests: Vec<String> = seg_slices
            .iter()
            .map(|segs| track_digest(segs, clip.map(|(clip, _)| clip)))
            .collect();
        let is_media = |track: usize| streams[track] != Streams::Subtitles;
        let media: Vec<usize> = (0..tracks.len()).filter(|&t| is_media(t)).collect();
        let anchor: Vec<usize> = if media.is_empty() {
            // 仅下字幕：取所有非空字幕轨作为时间与分组锚点（至少有一条非空）
            let non_empty: Vec<usize> = (0..tracks.len())
                .filter(|&t| !tracks[t].playlist.segments.is_empty())
                .collect();
            if non_empty.is_empty() {
                return Err(Error::Unsupported(Unsupported::EmptyPlaylist(Box::new(
                    tracks[0].url.clone(),
                ))));
            }
            vec![non_empty[0]]
        } else {
            if let Some(&t) = media
                .iter()
                .find(|&&t| tracks[t].playlist.segments.is_empty())
            {
                return Err(Error::Unsupported(Unsupported::EmptyPlaylist(Box::new(
                    tracks[t].url.clone(),
                ))));
            }
            media.clone()
        };
        let split = |tracks: &[ResolvedTrack]| -> Vec<Vec<(u64, Range<usize>)>> {
            tracks.iter().map(|t| runs(&t.playlist.segments)).collect()
        };
        let mut runs = split(&tracks);
        check_discontinuities(&runs, &anchor)?;
        let mut clipping = None;
        if let Some((clip, lead_in)) = clip {
            clipping = Some(keep_clip(
                &mut tracks,
                &runs,
                &anchor,
                streams,
                clip,
                lead_in,
            )?);
            runs = split(&tracks);
        }
        let anchor_runs: Vec<&[(u64, Range<usize>)]> =
            anchor.iter().map(|&t| &runs[t][..]).collect();
        let anchor_tracks: Vec<&ResolvedTrack> = anchor.iter().map(|&t| &tracks[t]).collect();
        let mergeable = mergeable(&anchor_tracks, &anchor_runs)?;
        if let Some(clipping) = &mut clipping {
            let mut kept = mergeable.iter();
            let expected = "留下的各段与 mergeable 一一对应";
            clipping.spans.retain(|_| *kept.next().expect(expected));
            clipping.extendable &= mergeable[0];
        }
        // 锚点轨的第 i 段（序号 numbers[i]）可合并时进第 groups_of[i] 个组
        let numbers: Vec<u64> = anchor_runs[0].iter().map(|(d, _)| *d).collect();
        let mut groups = 0;
        let groups_of: Vec<Option<usize>> = mergeable
            .iter()
            .map(|&m| {
                m.then(|| {
                    groups += 1;
                    groups - 1
                })
            })
            .collect();
        let group_of = |number: u64| {
            let at = numbers.iter().position(|&n| n == number)?;
            Some(groups_of[at].map_or(Placement::Skip(MissReason::Unmergeable), Placement::Group))
        };
        let mut planned = Vec::with_capacity(tracks.len());
        let mut ranges = Vec::with_capacity(tracks.len());
        let mut primary_group_durations = Vec::new();
        for (index, (t, runs)) in tracks.iter().zip(&runs).enumerate() {
            let (track, track_ranges, group_durations) = if anchor.contains(&index) {
                let place = |number| group_of(number).expect("音视频轨的不连续段序列相同");
                Track::new(&t.playlist.segments, runs, groups, place)
            } else {
                let place = |number| {
                    group_of(number).unwrap_or(Placement::Skip(MissReason::NoMatchingDiscontinuity))
                };
                Track::new(&t.playlist.segments, runs, groups, place)
            };
            resolve::require_key_uris(&t.url, &track.segments, custom_key)?;
            if index == anchor[0] {
                primary_group_durations = group_durations;
            }
            planned.push(track);
            ranges.push(track_ranges);
        }
        let mut group_starts_us = Vec::with_capacity(primary_group_durations.len());
        let mut cursor_us = 0u64;
        for duration_us in primary_group_durations {
            group_starts_us.push(cursor_us);
            cursor_us = cursor_us.saturating_add(duration_us);
        }
        // 各轨的组数相同（都按锚点轨的可合并段），转置成按组排
        let groups = (0..ranges[anchor[0]].len())
            .map(|group| ranges.iter().map(|r| r[group].clone()).collect())
            .collect();
        Ok(Plan {
            media,
            digest,
            track_digests,
            tracks: planned,
            groups,
            group_starts_us,
            clip: clipping,
        })
    }

    /// 要全部时为 None。
    pub(crate) fn clip(&self) -> Option<&Clipping> {
        self.clip.as_ref()
    }

    /// 返回每个可合并组按参考主轨计算的声明总时长（微秒）。
    pub(crate) fn group_durations_us(&self) -> Vec<u64> {
        let primary = self.media.first().copied().unwrap_or(0);
        self.groups
            .iter()
            .map(|ranges| {
                self.tracks[primary].segments[ranges[primary].clone()]
                    .iter()
                    .map(|s| s.duration_us)
                    .fold(0u64, u64::saturating_add)
            })
            .collect()
    }

    /// 剔除 `keep[g] == false` 的异构短插播组，将其各轨分片记入 `skipped`（`MissReason::Unmergeable`）并重建组索引与起点。
    /// 返回每条轨被剔除的分片掩码（对应调用前 `tracks[t].segments` 下标），供调用方同步裁剪 `names` 与 `items`。
    pub(crate) fn retain_groups(&mut self, keep: &[bool]) -> Vec<Vec<bool>> {
        assert_eq!(keep.len(), self.groups.len(), "掩码长度须与组数一致");
        let track_count = self.tracks.len();
        let mut keep_seg: Vec<Vec<bool>> = self
            .tracks
            .iter()
            .map(|t| vec![false; t.segments.len()])
            .collect();
        for (g_idx, ranges) in self.groups.iter().enumerate() {
            if keep[g_idx] {
                for (t, range) in ranges.iter().enumerate() {
                    for i in range.clone() {
                        keep_seg[t][i] = true;
                    }
                }
            }
        }

        let mut new_ranges_per_track: Vec<Vec<Range<usize>>> = vec![Vec::new(); track_count];
        for t in 0..track_count {
            let old_segs = std::mem::take(&mut self.tracks[t].segments);
            let old_offs = std::mem::take(&mut self.tracks[t].offsets_us);
            let mut new_segs = Vec::with_capacity(old_segs.len());
            let mut new_offs = Vec::with_capacity(old_offs.len());
            for (g_idx, ranges) in self.groups.iter().enumerate() {
                let range = &ranges[t];
                if keep[g_idx] {
                    let start = new_segs.len();
                    for i in range.clone() {
                        new_segs.push(old_segs[i].clone());
                        new_offs.push(old_offs[i]);
                    }
                    new_ranges_per_track[t].push(start..new_segs.len());
                } else {
                    for seg in &old_segs[range.clone()] {
                        self.tracks[t]
                            .skipped
                            .push((seg.sequence, MissReason::Unmergeable));
                    }
                }
            }
            self.tracks[t].segments = new_segs;
            self.tracks[t].offsets_us = new_offs;
            self.tracks[t].skipped.sort_by_key(|(seq, _)| *seq);
        }

        let new_group_count = new_ranges_per_track.first().map_or(0, Vec::len);
        self.groups = (0..new_group_count)
            .map(|g| {
                (0..track_count)
                    .map(|t| new_ranges_per_track[t][g].clone())
                    .collect()
            })
            .collect();
        let durations = self.group_durations_us();
        self.group_starts_us.clear();
        let mut cursor_us = 0u64;
        for d in durations {
            self.group_starts_us.push(cursor_us);
            cursor_us = cursor_us.saturating_add(d);
        }
        keep_seg
    }

    /// 各轨要下载分片在统一播放时间线上的起始时刻（微秒），与 `tracks[t].segments` 一一对应。
    /// 组内计入前置 EXT-X-GAP 分片时长，跨组按第一条音视频轨前序各组总时长对齐，保证伴随轨提权时间窗不漂移。
    pub(crate) fn segment_starts_us(&self) -> Vec<Vec<u64>> {
        let mut starts: Vec<Vec<u64>> = self
            .tracks
            .iter()
            .map(|t| vec![0u64; t.segments.len()])
            .collect();
        for (group_index, ranges) in self.groups.iter().enumerate() {
            let base_us = self.group_starts_us[group_index];
            for (track, range) in ranges.iter().enumerate() {
                for i in range.clone() {
                    starts[track][i] = base_us.saturating_add(self.tracks[track].offsets_us[i]);
                }
            }
        }
        starts
    }

    /// 各轨要下载的分片数与来源标了 EXT-X-GAP 的分片数，按轨号。
    pub(crate) fn track_counts(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.tracks.iter().map(|t| {
            let gaps = t
                .skipped
                .iter()
                .filter(|(_, r)| *r == MissReason::Gap)
                .count();
            (t.segments.len(), gaps)
        })
    }

    /// 检查同一组内每条音视频轨的 init 段内容不变（地址可以不同；字幕存成 WebVTT，合并不用 init 段）。`inits[t][i]` 为第 t 条轨
    /// `inits[i]` 的内容指纹。
    pub(crate) fn check_inits(&self, inits: &[Vec<Fingerprint>]) -> Result<(), Error> {
        for group in &self.groups {
            for &index in &self.media {
                let range = &group[index];
                let track = &self.tracks[index];
                let content = |s: &Segment| track.init_index(s).map(|i| inits[index][i]);
                let segments = &track.segments[range.clone()];
                let Some(first) = segments.first() else {
                    continue;
                };
                let first = content(first);
                if segments.iter().any(|s| content(s) != first) {
                    return Err(Error::Unsupported(Unsupported::InitChangesWithinGroup {
                        track: index,
                        discontinuity: segments[0].discontinuity,
                    }));
                }
            }
        }
        Ok(())
    }

    /// 续传校验用的摘要（SHA-256 十六进制），写进 job.json，口径改变须升格式版本。
    ///
    /// 只覆盖播放列表里全部分片的身份：轨道、序号、时长、不连续段序号、分片与 init 段的身份（见
    /// [`Fingerprint::of_segment`]，与直播比对分片用同一口径）。不含 key 地址与 IV：任务目录里存的是已解密的分片；不含
    /// 主机、路径前段与查询串：CDN 常在其中放每次会话不同的令牌；不含 EXT-X-GAP 标记：它只决定这次取哪些，不改已完成
    /// 分片的身份。只要一段时另含它的起止：任务目录里已完成的分片只按计划里的核对是不是同一份内容（见
    /// [`super::download`]），换一段就核对不到。
    pub(crate) fn digest(&self) -> String {
        self.digest.clone()
    }

    /// 各轨独立的分片摘要（不含轨号，用于按轨增量补下时逐轨核对是否仍是同一内容）。
    pub(crate) fn track_digests(&self) -> Vec<String> {
        self.track_digests.clone()
    }

    /// 不下载的分片，按轨道、序号排列，相接且原因相同的合成一个区间（会话为 0）。
    pub(crate) fn missed(&self) -> Vec<Missed> {
        let mut missed: Vec<Missed> = Vec::new();
        for (track, t) in self.tracks.iter().enumerate() {
            for (sequence, reason) in &t.skipped {
                match missed.last_mut() {
                    Some(m)
                        if m.track == track
                            && m.reason == *reason
                            && m.last.checked_add(1) == Some(*sequence) =>
                    {
                        m.last = *sequence;
                    }
                    _ => missed.push(Missed {
                        session: 0,
                        track,
                        first: *sequence,
                        last: *sequence,
                        reason: reason.clone(),
                    }),
                }
            }
        }
        missed
    }
}

/// 各轨的播放列表只留 `clip` 要的分片。第一条音视频轨（`media` 为音视频轨的轨号）留与它重叠的，开头再往前多取 `lead_in`
/// 个相接的；其余各轨在同号的不连续段（`runs`）里留与这条轨留下的重叠的，音视频轨没有重叠的留最近的一个。起点在第一条音视
/// 频轨结束之后报 [`Error::ClipBeyondEnd`]。
fn keep_clip(
    tracks: &mut [ResolvedTrack],
    runs: &[Vec<(u64, Range<usize>)>],
    media: &[usize],
    streams: &[Streams],
    clip: Clip,
    lead_in: usize,
) -> Result<Clipping, Error> {
    let wanted = micros(clip.start)..clip.end.map_or(u64::MAX, micros);
    // 不连续段序号、这一段的开头、留下的起止
    let mut kept: Vec<(u64, u64, Range<u64>)> = Vec::new();
    let mut spans = Vec::new();
    let mut extendable = false;
    let mut at = 0;
    let subtitle_anchor = streams[media[0]] == Streams::Subtitles;
    for (number, run) in &runs[media[0]] {
        let begin = at;
        let segments = &tracks[media[0]].playlist.segments[run.clone()];
        let times = timed(segments, begin);
        at = times.last().map_or(at, |last| last.end);
        let Some(mut first) = times.iter().position(|t| overlaps(t, &wanted)) else {
            continue;
        };
        let last = times.iter().rposition(|t| overlaps(t, &wanted));
        let end = times[last.expect("上面找到了一个")].end;
        // 标了 EXT-X-GAP 的取不到，再往前的与后面的接不上
        let joined = |first: usize| first > 0 && !segments[first].gap && !segments[first - 1].gap;
        if kept.is_empty() {
            // 字幕分片常含跨片边界的 cue：仅下字幕时向前多留 1 片，避免跨起点的 cue 丢失
            let extra = lead_in + usize::from(subtitle_anchor);
            for _ in 0..extra {
                first -= usize::from(joined(first));
            }
            extendable = joined(first);
        }
        // 开头标了 EXT-X-GAP 的不在下载的内容里
        let content = (first..segments.len()).find(|&i| !segments[i].gap);
        let start = content.map_or(end, |i| times[i].start.min(end));
        spans.push(start..end);
        kept.push((*number, begin, times[first].start..end));
    }
    if kept.is_empty() {
        return Err(Error::ClipBeyondEnd {
            duration: Duration::from_micros(at),
        });
    }
    let first_kept_number = kept[0].0;
    let mut track_starts_us = vec![spans[0].start; tracks.len()];
    for (index, (track, runs)) in tracks.iter_mut().zip(runs).enumerate() {
        let segments = std::mem::take(&mut track.playlist.segments);
        for (number, run) in runs {
            let Some((_, begin, span)) = kept.iter().find(|(n, ..)| n == number) else {
                continue;
            };
            let is_first_group = *number == first_kept_number;
            let run = &segments[run.clone()];
            let times = timed(run, *begin);
            let mut chosen: Vec<usize> = (0..run.len())
                .filter(|&i| overlaps(&times[i], span))
                .collect();
            if streams[index] == Streams::Subtitles
                && !subtitle_anchor
                && is_first_group
                && let Some(&first_idx) = chosen.first()
                && first_idx > 0
                && !run[first_idx - 1].gap
            {
                chosen.insert(0, first_idx - 1);
            }
            if is_first_group {
                if let Some(&first_idx) = chosen.first() {
                    track_starts_us[index] = times[first_idx].start;
                } else {
                    track_starts_us[index] = span.start;
                }
            }
            if chosen.is_empty() && media.contains(&index) {
                let before = times.iter().rposition(|t| t.end <= span.start);
                chosen.push(before.unwrap_or(0));
            }
            let chosen = chosen.into_iter().map(|i| run[i].clone());
            track.playlist.segments.extend(chosen);
        }
    }
    Ok(Clipping {
        clip,
        spans,
        track_starts_us,
        extendable,
    })
}

/// `segments` 从 `begin` 起首尾相接时各自的起止，微秒。
fn timed(segments: &[Segment], begin: u64) -> Vec<Range<u64>> {
    let mut at = begin;
    segments
        .iter()
        .map(|s| {
            let start = at;
            at = at.saturating_add(s.duration_us);
            start..at
        })
        .collect()
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

/// 各段（`runs` 为音视频各轨各段的不连续段序号与分片下标范围）合并得了：每条轨在这段里都有没标 EXT-X-GAP 的分片。
/// 没有一段合并得了时报 [`Unsupported::NoMergeableGroup`]，带第一段里只有 GAP 的那条轨的地址。
fn mergeable(
    tracks: &[&ResolvedTrack],
    runs: &[&[(u64, Range<usize>)]],
) -> Result<Vec<bool>, Error> {
    let has_content = |track: usize, group: usize| {
        tracks[track].playlist.segments[runs[track][group].1.clone()]
            .iter()
            .any(|s| !s.gap)
    };
    let mergeable: Vec<bool> = (0..runs[0].len())
        .map(|group| (0..tracks.len()).all(|track| has_content(track, group)))
        .collect();
    if mergeable.contains(&true) {
        return Ok(mergeable);
    }
    let track = (0..tracks.len())
        .find(|&track| !has_content(track, 0))
        .expect("第一段合并不了，即有轨在其中只有 GAP 分片");
    Err(Error::Unsupported(Unsupported::NoMergeableGroup(Box::new(
        tracks[track].url.clone(),
    ))))
}

/// 见 [`Plan::digest`]：`tracks` 为各轨播放列表里的全部分片，`clip` 为只要的一段。
fn digest(tracks: &[&[Segment]], clip: Option<Clip>) -> String {
    let mut hasher = Sha256::new();
    if let Some(clip) = clip {
        let end = clip
            .end
            .map_or_else(|| "end".to_owned(), |end| micros(end).to_string());
        hasher.update(format!("clip {} {end}\n", micros(clip.start)));
    }
    for (index, segments) in tracks.iter().enumerate() {
        hasher.update(format!("track {index} {}\n", segments.len()));
        for s in *segments {
            let init = s
                .init
                .as_ref()
                .map(|i| Fingerprint::of_segment(&i.uri, i.byte_range).to_string())
                .unwrap_or_default();
            hasher.update(format!(
                "{} {} {} {} {init}\n",
                s.sequence,
                Fingerprint::of_segment(&s.uri, s.byte_range),
                s.duration_us,
                s.discontinuity,
            ));
        }
    }
    hex(&hasher.finalize())
}

/// 单条轨的分片摘要（与轨号无关），用于增量补轨时核对已落盘轨道的分片身份是否改变。
fn track_digest(segments: &[Segment], clip: Option<Clip>) -> String {
    let mut hasher = Sha256::new();
    if let Some(clip) = clip {
        let end = clip
            .end
            .map_or_else(|| "end".to_owned(), |end| micros(end).to_string());
        hasher.update(format!("clip {} {end}\n", micros(clip.start)));
    }
    hasher.update(format!("segments {}\n", segments.len()));
    for s in segments {
        let init = s
            .init
            .as_ref()
            .map(|i| Fingerprint::of_segment(&i.uri, i.byte_range).to_string())
            .unwrap_or_default();
        hasher.update(format!(
            "{} {} {} {} {init}\n",
            s.sequence,
            Fingerprint::of_segment(&s.uri, s.byte_range),
            s.duration_us,
            s.discontinuity,
        ));
    }
    hex(&hasher.finalize())
}

/// 音视频各轨（轨号为 `media`）的不连续段序列须相同；`runs` 为各轨按不连续段序号切成的连续区间。报错里的第 0 条轨为
/// 第一条音视频轨（即变体）。
fn check_discontinuities(runs: &[Vec<(u64, Range<usize>)>], media: &[usize]) -> Result<(), Error> {
    let numbers = |runs: &[(u64, Range<usize>)]| runs.iter().map(|(d, _)| *d).collect::<Vec<_>>();
    let first = numbers(&runs[media[0]]);
    for &track in &media[1..] {
        let found = numbers(&runs[track]);
        if found != first {
            return Err(Error::Unsupported(Unsupported::DiscontinuityMismatch {
                track,
                first,
                found,
            }));
        }
    }
    Ok(())
}

/// 一条轨按不连续段序号切成的连续区间。播放列表中的不连续段序号只增不减，所以各区间的序号互不相同。
fn runs(segments: &[Segment]) -> Vec<(u64, Range<usize>)> {
    let mut runs: Vec<(u64, Range<usize>)> = Vec::new();
    for (i, s) in segments.iter().enumerate() {
        match runs.last_mut() {
            Some((discontinuity, range)) if *discontinuity == s.discontinuity => range.end = i + 1,
            _ => runs.push((s.discontinuity, i..i + 1)),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use hs_m3u8_hls::{Playlist, Url, parse};

    use super::*;

    /// 计划摘要写在 job.json 里，值变了即任务目录格式变了，须升格式版本。期望值是按 [`Plan::digest`] 文档
    /// 所述的编码，用另一个 SHA-256 实现算出的。
    #[test]
    fn digest_is_fixed() {
        let url = Url::parse("https://cdn.example/v/index.m3u8?token=1").unwrap();
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n\
                    #EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"100@0\"\n\
                    #EXT-X-BYTERANGE:500@100\n#EXTINF:10,\nseg0.m4s\n\
                    #EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init2.mp4\"\n\
                    #EXTINF:9.5,\nhttps://cdn2.example/x/seg1.m4s?sig=1\n#EXT-X-ENDLIST\n";
        let Ok(Playlist::Media(playlist)) = parse(text, &url) else {
            panic!("应解析为媒体播放列表");
        };
        let plan = Plan::new(
            vec![ResolvedTrack {
                url: url.clone(),
                playlist,
                dash: None,
            }],
            &[Streams::All],
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            plan.digest(),
            "9709cf9cb7943aae405f447022a77b9764cd6b8dca71c76e459631f92ccb162f"
        );

        // EXT-X-GAP 标记不算：标了与没标的同一份播放列表摘要相同
        let digest_of = |text: &str| {
            let Ok(Playlist::Media(playlist)) = parse(text, &url) else {
                panic!("应解析为媒体播放列表");
            };
            let track = ResolvedTrack {
                url: url.clone(),
                playlist,
                dash: None,
            };
            Plan::new(vec![track], &[Streams::All], false, None)
                .unwrap()
                .digest()
        };
        let plain =
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10,\nseg0.ts\n#EXTINF:10,\nseg1.ts\n";
        assert_eq!(
            digest_of(plain),
            digest_of(&plain.replace("#EXTINF:10,\nseg1", "#EXT-X-GAP\n#EXTINF:10,\nseg1"))
        );
    }

    /// 含前置 EXT-X-GAP 与前序组缺失字幕时，各轨分片的统一播放时间线起点仍与主轨对齐。
    #[test]
    fn segment_starts_align_across_gaps_and_missing_subtitle_groups() {
        let url = |name: &str| Url::parse(&format!("https://cdn.example/{name}")).unwrap();
        let parse_track = |name: &str, text: &str| {
            let u = url(name);
            let Ok(Playlist::Media(playlist)) = parse(text, &u) else {
                panic!("应解析为媒体播放列表");
            };
            ResolvedTrack {
                url: u,
                playlist,
                dash: None,
            }
        };
        let video = parse_track(
            "v.m3u8",
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n\
             #EXTINF:10,\nv0.ts\n#EXTINF:10,\nv1.ts\n#EXTINF:10,\nv2.ts\n\
             #EXT-X-DISCONTINUITY\n\
             #EXTINF:10,\nv3.ts\n#EXTINF:10,\nv4.ts\n#EXT-X-ENDLIST\n",
        );
        // 第 0 组前两片（20s）为 GAP，第 3 片起正常
        let audio = parse_track(
            "a.m3u8",
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n\
             #EXT-X-GAP\n#EXTINF:10,\na0.ts\n#EXT-X-GAP\n#EXTINF:10,\na1.ts\n#EXTINF:10,\na2.ts\n\
             #EXT-X-DISCONTINUITY\n\
             #EXTINF:10,\na3.ts\n#EXTINF:10,\na4.ts\n#EXT-X-ENDLIST\n",
        );
        // 第 0 组（30s）无字幕，第 1 组（从 30s 起）才有字幕
        let subtitle = parse_track(
            "s.m3u8",
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n\
             #EXTINF:10,\ns3.vtt\n#EXTINF:10,\ns4.vtt\n#EXT-X-ENDLIST\n",
        );
        let plan = Plan::new(
            vec![video, audio, subtitle],
            &[Streams::Video, Streams::Audio, Streams::Subtitles],
            false,
            None,
        )
        .unwrap();
        let starts = plan.segment_starts_us();
        assert_eq!(
            starts[0],
            vec![0, 10_000_000, 20_000_000, 30_000_000, 40_000_000]
        );
        assert_eq!(starts[1], vec![20_000_000, 30_000_000, 40_000_000]);
        assert_eq!(starts[2], vec![30_000_000, 40_000_000]);
    }
}
