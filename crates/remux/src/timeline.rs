//! 分片的解码时间范围。结构完整的分片只有在下一片起点也证实片尾缺失时才判截断。

use std::collections::BTreeMap;
use std::io::Cursor;

use crate::frame::Header;
use crate::standalone::{self, Format};
use crate::text_samples::visit_samples;

/// 分片中能连续计时的音视频流，不持有样本数据。
#[derive(Clone, Debug)]
pub struct Timeline {
    format: Option<Format>,
    streams: BTreeMap<u16, Span>,
}

/// start 为 TS / ID3 的 90 kHz 原值或 fMP4 的微秒数。其余时间均为相对起点的微秒数。
#[derive(Clone, Debug)]
struct Span {
    start: u64,
    duration: u64,
    /// TS 的 PES 不带时长，以片内最长的解码间隔估算末包占用时间。
    step: u64,
    samples: usize,
    first_counter: u8,
    last_counter: u8,
}

impl Span {
    fn new(start: u64) -> Self {
        Self {
            start,
            duration: 0,
            step: 0,
            samples: 0,
            first_counter: 0,
            last_counter: 0,
        }
    }

    fn end(&self) -> u64 {
        self.duration + self.step
    }

    // 容许清单取整与变帧率。TS 至少有一路看到了三个间隔，片尾空档再留两倍最长间隔。
    fn short(&self, declared: u64) -> bool {
        (self.step == 0 || self.samples >= 4)
            && declared.saturating_sub(self.end()) > (2 * self.step).max(100_000)
    }
}

impl Timeline {
    /// 从已校验结构的媒体分片读出解码时间。无法确定时间（如没有 ID3 时间戳的裸音频）时为 None。
    pub fn read(data: &[u8], init: Option<&[u8]>) -> Option<Self> {
        if let Some(init) = init {
            let mut span = None;
            let mut continuous = true;
            visit_samples(init, data, |sample, timed| {
                let start = sample.start_us as u64;
                let s = span.get_or_insert_with(|| Span::new(start));
                continuous &=
                    timed && start == s.start + s.duration && sample.end_us > sample.start_us;
                s.duration = (sample.end_us as u64).saturating_sub(s.start);
                s.samples += 1;
            })
            .ok()?;
            return continuous.then_some(Self {
                format: None,
                streams: BTreeMap::from([(0, span?)]),
            });
        }
        let head = standalone::read_head(&mut Cursor::new(data)).expect("从内存读取")?;
        let streams = if head.format == Format::Ts {
            transport_stream(data)?
        } else {
            BTreeMap::from([(0, audio(data, head)?)])
        };
        Some(Self {
            format: Some(head.format),
            streams,
        })
    }

    /// 片内各流都比清单声明的时长明显短，须再核对下一片的起点。
    pub fn short(&self, declared_us: u64) -> bool {
        self.streams.values().any(|s| s.short(declared_us))
            && self
                .streams
                .values()
                .all(|s| declared_us.saturating_sub(s.end()) > 100_000)
    }

    /// 补取的分片须保留已识别的流及起点，并填上原有空档。缺失计时信息不能证明补取成功。
    pub fn repairs(&self, short: &Self, next: &Self) -> bool {
        self.format == short.format
            && short.streams.iter().all(|(id, old)| {
                let (Some(s), Some(after)) = (self.streams.get(id), next.streams.get(id)) else {
                    return false;
                };
                let distance = if self.format.is_some() {
                    delta(old.start, after.start)
                } else {
                    after.start.saturating_sub(old.start)
                };
                // 已确认的截断，补取后末包应在下一片起点之前并覆盖到该起点。
                // TS 末包可能只有部分帧，按原片最大间隔容许交错，拒绝用跨片跳时填空。
                s.start == old.start
                    && s.end() > old.end()
                    && if self.format == Some(Format::Ts) {
                        s.duration < distance
                            && s.step <= old.step * 2 + 1
                            && distance.saturating_sub(s.end()) <= old.step / 2
                    } else {
                        distance.abs_diff(s.end()) <= 1_000
                    }
            })
    }

    /// 同一连续段内紧接的下一片为 next。缺失时返回本片估计覆盖到的位置（自本片起点算，微秒）。
    pub fn missing_before(&self, next: &Self, declared_us: u64) -> Option<u64> {
        if !self.short(declared_us) || self.format != next.format {
            return None;
        }
        let mut broken_counter = false;
        for (id, s) in &self.streams {
            let after = next.streams.get(id)?;
            let distance = if self.format.is_some() {
                delta(s.start, after.start)
            } else {
                after.start.checked_sub(s.start)?
            };
            if distance.abs_diff(declared_us) > 100_000
                || distance.saturating_sub(s.end()) <= 100_000
            {
                return None;
            }
            broken_counter |= (s.last_counter + 1) % 16 != after.first_counter;
        }
        // 只有一路 TS 时，最后一帧可能本来就显示很久，另要求包的连续计数中断。
        if self.format == Some(Format::Ts) && self.streams.len() == 1 && !broken_counter {
            return None;
        }
        self.streams.values().map(Span::end).max()
    }
}

fn delta(start: u64, end: u64) -> u64 {
    (end.wrapping_sub(start) & ((1 << 33) - 1)) * 1_000_000 / 90_000
}

fn transport_stream(data: &[u8]) -> Option<BTreeMap<u16, Span>> {
    let mut streams = BTreeMap::<u16, Span>::new();
    for p in data.as_chunks::<188>().0 {
        if p[0] != 0x47 || p[1] & 0x80 != 0 {
            return None;
        }
        if p[3] & 0x10 == 0 {
            continue;
        }
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let counter = p[3] & 15;
        if let Some(span) = streams.get_mut(&pid) {
            span.last_counter = counter;
        }
        if p[1] & 0x40 == 0 {
            continue;
        }
        let offset = if p[3] & 0x20 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        let pes = p.get(offset..)?;
        if !pes.starts_with(&[0, 0, 1]) || !matches!(pes.get(3)?, 0xc0..=0xef | 0xbd) {
            continue;
        }
        // PTS_DTS_flags 为 11 时用 PTS 后的 DTS，10 时两者相同。
        let at = match pes.get(7)? >> 6 {
            2 => 9,
            3 => 14,
            _ => return None,
        };
        if usize::from(*pes.get(8)?) + 9 < at + 5 {
            return None;
        }
        let t = pes.get(at..at + 5)?;
        if t[0] & t[2] & t[4] & 1 != 1 {
            return None;
        }
        let stamp = u64::from(t[0] & 14) << 29
            | u64::from(t[1]) << 22
            | u64::from(t[2] & 254) << 14
            | u64::from(t[3]) << 7
            | u64::from(t[4] >> 1);
        let span = streams.entry(pid).or_insert_with(|| Span {
            first_counter: counter,
            last_counter: counter,
            ..Span::new(stamp)
        });
        let elapsed = delta(span.start, stamp);
        if span.samples > 0 && elapsed <= span.duration {
            return None;
        }
        span.step = span.step.max(elapsed - span.duration);
        span.duration = elapsed;
        span.samples += 1;
    }
    (!streams.is_empty() && streams.values().all(|s| s.samples > 1)).then_some(streams)
}

fn audio(data: &[u8], head: standalone::Head) -> Option<Span> {
    let mut span = Span::new(head.timestamp? as u64);
    let mut rest = data.get(head.data_start as usize..)?;
    let mut samples = 0u64;
    let mut rate = None::<u32>;
    while !rest.is_empty() && !standalone::is_id3v1(rest) {
        let frame = standalone::item(head.format, rest)?;
        let bytes = rest.get(..frame.len)?;
        rest = &rest[frame.len..];
        let Some(header) = frame.header else { continue };
        let (count, hz) = match header {
            Header::Adts(h) => {
                let hz = [
                    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025,
                    8000, 7350,
                ];
                (
                    1024 * (1 + u32::from(bytes[6] & 3)),
                    hz[h.sampling_index as usize],
                )
            }
            Header::Mpeg(h) => {
                let shift = u32::from(h.version != 3) + u32::from(h.version == 0);
                let hz = [44100, 48000, 32000][h.sampling_index as usize] >> shift;
                let count = match h.layer {
                    3 => 384,
                    1 if h.version != 3 => 576,
                    _ => 1152,
                };
                (count, hz)
            }
            Header::Ac3(h) => {
                if h.substream.is_some_and(|s| s != (0, 0)) {
                    return None;
                }
                let hz = [48000, 44100, 32000];
                let rate = match h.sample_rate {
                    (3, index) => hz[index as usize] / 2,
                    (index, shift) => hz[index as usize] >> shift,
                };
                (256 * h.blocks, rate)
            }
        };
        if *rate.get_or_insert(hz) != hz {
            return None;
        }
        samples += u64::from(count);
        span.samples += 1;
    }
    span.duration = samples.checked_mul(1_000_000)? / u64::from(rate?);
    Some(span)
}
