//! DASH：从 MPD 里取一条轨的分片，需要时先读媒体文件开头的分片索引；给分片编贯穿始终的序号。

use std::collections::HashMap;
use std::sync::Arc;

use hs_m3u8_dash::{self as dash, Feature, Index, IndexError, Presentation, Track};
use hs_m3u8_hls::{Encryption, MediaPlaylist, Segment};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::hooks::{Hooks, Purpose};
use crate::http::{Http, Permit, RangeRequest, Span, body_limit};
use crate::ident::Fingerprint;
use crate::resolve::Attempts;
use crate::{Error, Unsupported, resolve};

/// 解析 MPD 的错误；`url` 为 MPD 的地址。
pub(crate) fn error(url: &Url, error: dash::Error) -> Error {
    let url = Box::new(url.clone());
    match error {
        dash::Error::Malformed { line, what } => Error::Mpd { url, line, what },
        dash::Error::Truncated => Error::Incomplete { url },
        dash::Error::Unsupported {
            line,
            what: Feature::Drm { scheme },
        } => Error::Unsupported(Unsupported::Encryption {
            url,
            line: line as usize,
            what: Encryption::Drm { keyformat: scheme },
        }),
        dash::Error::Unsupported { line, what } => {
            Error::Unsupported(Unsupported::Dash { url, line, what })
        }
    }
}

/// 各轨共用的清单：直播刷新时一条轨拉到新的一份，别的轨跟着用，不各拉一次。
pub(crate) struct SharedManifest(Mutex<Latest>);

/// 最近拉到的清单。
struct Latest {
    /// 第几份，从 0 起
    generation: u64,
    presentation: Arc<Presentation>,
}

impl SharedManifest {
    pub(crate) fn new(presentation: Presentation) -> Arc<Self> {
        Arc::new(SharedManifest(Mutex::new(Latest {
            generation: 0,
            presentation: Arc::new(presentation),
        })))
    }

    /// 地址为 `url`（清单列出的）的轨，与它的分片。
    pub(crate) async fn read(
        self: &Arc<Self>,
        http: &Http,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<(DashTrack, MediaPlaylist), Error> {
        let presentation = self.0.lock().await.presentation.clone();
        let track = presentation.track(url).expect("选到的轨都在清单里");
        let mut playlist = media(http, &presentation, &track, Attempts::Retrying, cancel).await?;
        let mut numbering = Numbering::default();
        numbering.apply(&mut playlist);
        let track = DashTrack {
            manifest: self.clone(),
            track,
            numbering,
            seen: 0,
        };
        Ok((track, playlist))
    }
}

/// DASH 来源的一条轨。
#[derive(Clone)]
pub(crate) struct DashTrack {
    manifest: Arc<SharedManifest>,
    track: Track,
    numbering: Numbering,
    /// 用过的最新一份清单是第几份
    seen: u64,
}

impl DashTrack {
    /// 刷新：清单有没用过的一份时用它，没有时拉一份新的；失败不重试。
    pub(crate) async fn refresh(
        &mut self,
        http: &Http,
        hooks: &Arc<dyn Hooks>,
        cancel: &CancellationToken,
    ) -> Result<MediaPlaylist, Error> {
        let presentation = {
            let mut latest = self.manifest.0.lock().await;
            if latest.generation == self.seen {
                let url = &latest.presentation.url;
                let mut fetched = resolve::fetch_dash(http, hooks, url, cancel).await?;
                fetched.follow(&latest.presentation);
                *latest = Latest {
                    generation: self.seen + 1,
                    presentation: Arc::new(fetched),
                };
            }
            self.seen = latest.generation;
            latest.presentation.clone()
        };
        let attempts = Attempts::Once;
        let mut playlist = media(http, &presentation, &self.track, attempts, cancel).await?;
        self.numbering.apply(&mut playlist);
        Ok(playlist)
    }
}

/// 续录：各轨（`tracks` 为轨与刚编过序号的第一份分片）接着之前的运行录过的（`recorded`，按轨号）编序号与不连续段。
pub(crate) async fn continue_from(
    tracks: &mut [(&mut DashTrack, &mut MediaPlaylist)],
    recorded: &[Vec<Recorded>],
) {
    let mut groups: Vec<(u64, u64)> = Vec::new();
    for ((track, playlist), recorded) in tracks.iter_mut().zip(recorded) {
        for renamed in track.numbering.continue_from(recorded, playlist) {
            if !groups.contains(&renamed) {
                groups.push(renamed);
            }
        }
    }
    // 各轨同一段的编号一起改：没录过的轨（如这次才选的字幕）也要对得上
    for (track, playlist) in tracks.iter_mut() {
        let segments = playlist.segments.iter_mut();
        for group in segments.map(|s| &mut s.discontinuity) {
            *group = renamed(&groups, *group);
        }
        track.numbering.rename_groups(&groups);
    }
    if let Some((track, _)) = tracks.first() {
        let mut latest = track.manifest.0.lock().await;
        let presentation = Arc::make_mut(&mut latest.presentation);
        presentation.renumber_discontinuities(|group| renamed(&groups, group));
    }
}

/// `groups`（原来的与改成的）里 `group` 改成的编号；不在其中时不变。
fn renamed(groups: &[(u64, u64)], group: u64) -> u64 {
    let found = groups.iter().find(|(from, _)| *from == group);
    found.map_or(group, |(_, to)| *to)
}

/// `presentation` 里的轨 `track` 的分片；`attempts` 为读分片索引失败时再不再试。
async fn media(
    http: &Http,
    presentation: &Presentation,
    track: &Track,
    attempts: Attempts,
    cancel: &CancellationToken,
) -> Result<MediaPlaylist, Error> {
    let failed = |e| error(&presentation.url, e);
    let mut indexes = HashMap::new();
    for file in presentation.indexed(track).map_err(failed)? {
        let read = || read_index(http, &file, cancel);
        let index = match attempts {
            Attempts::Retrying => http.retrying(Purpose::Init, &file, cancel, read).await?,
            Attempts::Once => read().await?,
        };
        indexes.insert(file, index);
    }
    presentation.media(track, &indexes).map_err(failed)
}

/// 读媒体文件 `file` 的开头，到够解出分片索引为止。索引与 init 段放在一起，请求的用途与大小上限同 init 段。
async fn read_index(http: &Http, file: &Url, cancel: &CancellationToken) -> Result<Index, Error> {
    let request = RangeRequest {
        span: Some(Span {
            start: 0,
            end: None,
        }),
        if_range: None,
    };
    let mut stream = http
        .open(Purpose::Init, file, &request, Permit::Exempt, cancel)
        .await?;
    let url = || Box::new(file.clone());
    let limit = body_limit(Purpose::Init).expect("init 段有大小上限");
    let mut head = Vec::new();
    loop {
        let needed = match dash::read_index(&head) {
            Ok(index) => return Ok(index),
            Err(IndexError::Incomplete(needed)) => needed,
            Err(IndexError::Missing | IndexError::Malformed) => {
                return Err(Error::Unsupported(Unsupported::NoSegmentIndex(url())));
            }
        };
        if needed > limit {
            return Err(Error::ResponseTooLarge {
                url: url(),
                purpose: Purpose::Init,
                limit,
            });
        }
        while (head.len() as u64) < needed {
            if stream.read_into(&mut head, cancel).await? == 0 {
                return Err(Error::Incomplete { url: url() });
            }
        }
    }
}

/// 给一条轨的分片编从 0 起、连续的序号：[`Presentation::media`] 给出的序号是起点的毫秒数，同一分片前后相同而不连续，直播的窗
/// 口与缺失靠连续的序号判断。在清单里认出编过的分片，排在它们后面的接着编，中间隔着的按时长折成缺的片数；排在前面而没编过的
/// 不要（窗口比开始录时往前多列了几片）。
///
/// 简化：一片编过的也认不出时，时间往后的接着编，往前的整份不要（服务器给了很旧的清单）。来源重新开始、时间从头来的也是这
/// 样，录制因停滞而结束，已录到的照常合并；见到这样重新开始的来源时再另起会话。
#[derive(Clone, Default)]
pub(crate) struct Numbering {
    /// 编过的分片，按所在的不连续段与身份；同一段里名字可能重复（各 Period 各自从头编号），靠起点区分
    known: HashMap<(u64, Fingerprint), Vec<Numbered>>,
    /// 编过的最后一片与它所在的不连续段
    last: Option<(u64, Numbered)>,
    /// 上一份清单离编过的太远，这一份仍是时才当真（见 [`Numbering::apply`]）
    jumped: bool,
}

#[derive(Clone, Copy)]
struct Numbered {
    start_ms: u64,
    sequence: u64,
}

/// 之前的运行录过的一个分片。
pub(crate) struct Recorded {
    pub id: Fingerprint,
    pub sequence: u64,
    pub discontinuity: u64,
}

fn identity(segment: &Segment) -> Fingerprint {
    Fingerprint::of_segment(&segment.uri, segment.byte_range)
}

impl Numbering {
    /// `segment` 编过的序号。同一片在两份清单里算出的起点可以差不到一片：跨在 Period 边界上的，前一个 Period 滑出清单后从边
    /// 界算起。`longest_ms` 为最长的一片。
    fn find(&self, segment: &Segment, longest_ms: u64) -> Option<u64> {
        let same = self
            .known
            .get(&(segment.discontinuity, identity(segment)))?;
        let found = same
            .iter()
            .find(|n| n.start_ms.abs_diff(segment.sequence) <= longest_ms)?;
        Some(found.sequence)
    }

    /// 给刚从清单得到的 `playlist` 编序号。时间突然往后跳、与编过的接不上的清单（如一台时钟快了的服务器给的），连着两份都是才当
    /// 真，第一份当作没有分片；已结束的不等。
    pub(crate) fn apply(&mut self, playlist: &mut MediaPlaylist) {
        let longest_us = playlist.segments.iter().map(|s| s.duration_us).max();
        let longest_ms = (longest_us.unwrap_or(0) / 1000).max(1);
        let found: Vec<Option<u64>> = playlist
            .segments
            .iter()
            .map(|s| self.find(s, longest_ms))
            .collect();
        let newer = match (found.iter().rposition(Option::is_some), &self.last) {
            (Some(at), _) => at + 1,
            (None, None) => 0,
            (None, Some((_, last))) => {
                let later = |s: &Segment| s.sequence > last.start_ms;
                let first = playlist.segments.iter().position(later);
                first.unwrap_or(playlist.segments.len())
            }
        };
        let gap = playlist.segments.get(newer).zip(self.last.as_ref());
        let gap = gap.map_or(0, |(first, last)| missing(last, first, longest_ms));
        let jumps = gap > 0 && found.iter().all(Option::is_none) && !playlist.ended;
        if jumps && !self.jumped {
            self.jumped = true;
            playlist.segments.clear();
            return;
        }
        self.jumped = false;
        let mut at = 0;
        playlist.segments.retain_mut(|segment| {
            let (index, start_ms) = (at, segment.sequence);
            at += 1;
            let sequence = match found[index] {
                Some(sequence) => sequence,
                None if index < newer => return false,
                None => {
                    let last = self.last.as_ref();
                    let sequence = last.map_or(0, |last| {
                        last.1.sequence + 1 + missing(last, segment, longest_ms)
                    });
                    let numbered = Numbered { start_ms, sequence };
                    let key = (segment.discontinuity, identity(segment));
                    self.known.entry(key).or_default().push(numbered);
                    self.last = Some((segment.discontinuity, numbered));
                    sequence
                }
            };
            segment.sequence = sequence;
            true
        });
        playlist.media_sequence = playlist.segments.first().map_or(0, |s| s.sequence);
    }

    /// 见 [`continue_from`]：按两边都有的分片改成接着那时的序号，比那时的第一个分片还早的不要；返回不连续段的编号要怎样改。没有
    /// 都有的分片时不变。
    fn continue_from(
        &mut self,
        recorded: &[Recorded],
        playlist: &mut MediaPlaylist,
    ) -> Vec<(u64, u64)> {
        // 身份只含地址的最后一段，各 Period 里可能重名：两边都只有一个的才算
        let mut counts: HashMap<Fingerprint, usize> = HashMap::new();
        for id in playlist.segments.iter().map(identity) {
            *counts.entry(id).or_default() += 1;
        }
        let mut known: HashMap<Fingerprint, Option<&Recorded>> = HashMap::new();
        for r in recorded {
            known
                .entry(r.id)
                .and_modify(|same| *same = None)
                .or_insert(Some(r));
        }
        let mut groups = Vec::new();
        let mut shift = None;
        for segment in &playlist.segments {
            let id = identity(segment);
            if let Some(Some(recorded)) = known.get(&id)
                && counts[&id] == 1
            {
                shift = Some(i128::from(recorded.sequence) - i128::from(segment.sequence));
                let group = (segment.discontinuity, recorded.discontinuity);
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
        }
        let Some(shift) = shift else {
            return groups;
        };
        let moved = |sequence: &mut u64| {
            let shifted = u64::try_from(i128::from(*sequence) + shift);
            shifted.map(|shifted| *sequence = shifted).is_ok()
        };
        for same in self.known.values_mut() {
            same.retain_mut(|n| moved(&mut n.sequence));
        }
        if let Some((_, last)) = &mut self.last {
            moved(&mut last.sequence);
        }
        playlist.segments.retain_mut(|s| moved(&mut s.sequence));
        playlist.media_sequence = playlist.segments.first().map_or(0, |s| s.sequence);
        groups
    }

    /// 不连续段的编号按 `groups` 改。
    fn rename_groups(&mut self, groups: &[(u64, u64)]) {
        for ((group, id), same) in std::mem::take(&mut self.known) {
            let key = (renamed(groups, group), id);
            self.known.entry(key).or_default().extend(same);
        }
        if let Some((group, _)) = &mut self.last {
            *group = renamed(groups, *group);
        }
    }
}

/// 编过的最后一片 `last` 与 `next` 之间缺了几片，`longest_ms` 为最长的一片；不在同一个不连续段里时为 0（时间线不相接）。
fn missing(last: &(u64, Numbered), next: &Segment, longest_ms: u64) -> u64 {
    let (group, last) = last;
    if *group != next.discontinuity {
        return 0;
    }
    let apart = next.sequence.saturating_sub(last.start_ms + longest_ms);
    (apart + longest_ms / 2) / longest_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 各分片：不连续段、起点（秒）与名字，每片 2 秒。
    fn playlist(segments: &[(u64, u64, &str)]) -> MediaPlaylist {
        let base = Url::parse("https://example.com/").unwrap();
        let segments = segments
            .iter()
            .map(|&(discontinuity, start, name)| Segment {
                sequence: start * 1000,
                uri: base.join(name).unwrap(),
                duration_us: 2_000_000,
                byte_range: None,
                discontinuity,
                key: None,
                init: None,
                gap: false,
                local_offset_us: 0,
            });
        MediaPlaylist {
            target_duration_us: None,
            media_sequence: 0,
            ended: false,
            playlist_type: None,
            segments: segments.collect(),
        }
    }

    fn apply(numbering: &mut Numbering, segments: &[(u64, u64, &str)]) -> Vec<u64> {
        let mut playlist = playlist(segments);
        numbering.apply(&mut playlist);
        playlist.segments.iter().map(|s| s.sequence).collect()
    }

    /// 同一份清单里，跨在边界上的分片在两个不连续段里各有一片，后一段的起点可以早于前一段的结尾；都不丢。
    #[test]
    fn every_segment_of_the_first_manifest_is_numbered() {
        let segments = [(0, 0, "a"), (0, 2, "b"), (3, 2, "b"), (3, 4, "c")];
        assert_eq!(apply(&mut Numbering::default(), &segments), [0, 1, 2, 3]);
    }

    /// 窗口滑动时认出编过的；中间缺的折成片数；往前多列的与很旧的不要。
    #[test]
    fn sliding_windows_continue_the_numbers() {
        let mut numbering = Numbering::default();
        assert_eq!(apply(&mut numbering, &[(0, 10, "5"), (0, 12, "6")]), [0, 1]);
        let slid = [
            (0, 8, "4"),
            (0, 10, "5"),
            (0, 12, "6"),
            (0, 14, "7"),
            (0, 20, "10"),
        ];
        assert_eq!(apply(&mut numbering, &slid), [0, 1, 2, 5]);
        assert!(apply(&mut numbering, &[(0, 2, "1")]).is_empty());
        assert_eq!(apply(&mut numbering, &[(0, 20, "10"), (9, 1, "1")]), [5, 6]);
    }

    /// 时间突然往后跳的清单连着两份才当真：时钟快了的服务器给的一份不打乱编号。
    #[test]
    fn a_single_manifest_from_the_future_is_ignored() {
        let mut numbering = Numbering::default();
        apply(&mut numbering, &[(0, 0, "0"), (0, 2, "1")]);
        assert!(apply(&mut numbering, &[(0, 100, "50")]).is_empty());
        assert_eq!(apply(&mut numbering, &[(0, 2, "1"), (0, 4, "2")]), [1, 2]);
        assert!(apply(&mut numbering, &[(0, 100, "50")]).is_empty());
        assert_eq!(apply(&mut numbering, &[(0, 102, "51")]), [51]);
    }

    /// 续录：序号与不连续段接着录过的。
    #[test]
    fn recordings_continue_with_their_numbers_and_discontinuities() {
        let mut numbering = Numbering::default();
        let mut first = playlist(&[(7, 10, "a"), (7, 12, "b"), (7, 14, "c")]);
        numbering.apply(&mut first);
        let recorded = [("z", 30), ("b", 32)].map(|(name, sequence)| Recorded {
            id: identity(&playlist(&[(0, 0, name)]).segments[0]),
            sequence,
            discontinuity: 5,
        });
        assert_eq!(numbering.continue_from(&recorded, &mut first), [(7, 5)]);
        let sequences: Vec<u64> = first.segments.iter().map(|s| s.sequence).collect();
        assert_eq!(sequences, [31, 32, 33]);
        numbering.rename_groups(&[(7, 5)]);
        assert_eq!(
            apply(&mut numbering, &[(5, 14, "c"), (5, 16, "d")]),
            [33, 34]
        );
    }
}
