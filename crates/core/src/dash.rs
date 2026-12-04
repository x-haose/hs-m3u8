//! DASH：从 MPD 里取一条轨的分片，需要时先读媒体文件开头的分片索引；给分片编贯穿始终的序号。

use std::collections::{BTreeMap, HashMap};

use hs_m3u8_dash::{self as dash, Feature, Index, IndexError, Presentation};
use hs_m3u8_hls::{Encryption, MediaPlaylist, Segment};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::hooks::Purpose;
use crate::http::{Http, Permit, RangeRequest, Span, body_limit};
use crate::ident::Fingerprint;
use crate::{Error, Unsupported};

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

/// `presentation` 里地址为 `track` 的轨的分片。
pub(crate) async fn media(
    http: &Http,
    presentation: &Presentation,
    track: &Url,
    cancel: &CancellationToken,
) -> Result<MediaPlaylist, Error> {
    let failed = |e| error(track, e);
    let mut indexes = HashMap::new();
    for file in presentation.indexed(track).map_err(failed)? {
        let read = || read_index(http, &file, cancel);
        let index = http.retrying(Purpose::Init, &file, cancel, read).await?;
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

/// 同一个分片在两次拉到的清单里算出的起点最多差这么多毫秒：各 Period 的起点各自取整。
const SAME_START_MS: u64 = 5;

/// 给一条轨的分片编从 0 起、连续的序号：[`Presentation::media`] 给出的序号是起点的毫秒数，同一分片前后相同而不连续，直播的窗
/// 口与缺失靠连续的序号判断。按起点认出编过的分片，新的接着编，中间隔着的按时长折成缺的片数。
///
/// 比编过的最后一片早而没见过的不要：服务器给了很旧的清单，或前一个 Period 滑出清单后，边界上那片算出的起点变了。
///
/// 简化：来源重新开始、时间从头来的也是这样，录制因停滞而结束，已录到的照常合并。见到这样重新开始的来源时再另起会话。
#[derive(Debug, Clone, Default)]
pub(crate) struct Numbering {
    /// 编过的分片：起点的毫秒数 → 序号
    known: BTreeMap<u64, Numbered>,
}

#[derive(Debug, Clone, Copy)]
struct Numbered {
    sequence: u64,
    discontinuity: u64,
    duration_ms: u64,
}

impl Numbering {
    fn find(&self, start_ms: u64) -> Option<Numbered> {
        let near = start_ms.saturating_sub(SAME_START_MS)..=start_ms + SAME_START_MS;
        self.known.range(near).next().map(|(_, n)| *n)
    }

    /// 给刚从清单得到的 `playlist` 编序号。
    pub(crate) fn apply(&mut self, playlist: &mut MediaPlaylist) {
        // 清单里的不连续段编号 → 沿用的：时间线相接的几个 Period 里，第一个滑出清单后编号会变
        let mut groups: HashMap<u64, u64> = HashMap::new();
        playlist.segments.retain_mut(|segment| {
            let (start, group) = (segment.sequence, segment.discontinuity);
            let numbered = match (self.find(start), self.known.last_key_value()) {
                (Some(known), _) => known,
                (None, Some((&last, _))) if start < last => return false,
                (None, last) => {
                    let sequence = last.map_or(0, |(last, n)| {
                        let steps = (start - last + n.duration_ms / 2) / n.duration_ms.max(1);
                        n.sequence + steps.max(1)
                    });
                    let new = Numbered {
                        sequence,
                        discontinuity: groups.get(&group).copied().unwrap_or(group),
                        duration_ms: segment.duration_us / 1000,
                    };
                    self.known.insert(start, new);
                    new
                }
            };
            groups.entry(group).or_insert(numbered.discontinuity);
            segment.sequence = numbered.sequence;
            segment.discontinuity = numbered.discontinuity;
            true
        });
        playlist.media_sequence = playlist.segments.first().map_or(0, |s| s.sequence);
    }

    /// 续录：之前的运行录过 `recorded`（分片的身份与序号），`playlist` 为刚编过序号的第一份。按两边都有的分片改成接着那时的序
    /// 号；比那时的第一个分片还早的不要。没有都有的分片时不变。
    pub(crate) fn continue_from(
        &mut self,
        recorded: &[(Fingerprint, u64)],
        playlist: &mut MediaPlaylist,
    ) {
        // 身份只含地址的最后一段，各 Period 里可能重名：两边都只有一个的才算
        let shift = playlist.segments.iter().rev().find_map(|s| {
            let id = |s: &Segment| Fingerprint::of_segment(&s.uri, s.byte_range);
            let mut same = recorded.iter().filter(|(other, _)| *other == id(s));
            let &(_, sequence) = same.next()?;
            let alone = same.next().is_none()
                && playlist.segments.iter().filter(|o| id(o) == id(s)).count() == 1;
            alone.then(|| i128::from(sequence) - i128::from(s.sequence))
        });
        let Some(shift) = shift else {
            return;
        };
        let moved = |sequence: u64| u64::try_from(i128::from(sequence) + shift).ok();
        self.known.retain(|_, n| match moved(n.sequence) {
            Some(sequence) => {
                n.sequence = sequence;
                true
            }
            None => false,
        });
        playlist.segments.retain_mut(|s| match moved(s.sequence) {
            Some(sequence) => {
                s.sequence = sequence;
                true
            }
            None => false,
        });
        playlist.media_sequence = playlist.segments.first().map_or(0, |s| s.sequence);
    }
}
