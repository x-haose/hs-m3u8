//! fMP4 里的字幕轨：取出一个分片的各样本与它们的时刻，内容（wvtt、stpp）由调用方解析。

use std::io::Cursor;

use crate::fmp4::{Fields, Problem, children, of_kind, walk};

/// 一个样本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSample<'a> {
    /// 媒体时间线上的起止，微秒
    pub start_us: i64,
    pub end_us: i64,
    pub data: &'a [u8],
}

/// init 段里第一条轨的默认值。
struct Defaults {
    track: u32,
    /// 每秒的刻度数，不为 0
    timescale: u32,
    /// 样本的时长（刻度）与长度（字节）
    duration: u32,
    size: u32,
}

impl Defaults {
    fn read(init: &[u8]) -> Result<Defaults, Problem> {
        let walked = walk(&mut Cursor::new(init)).expect("读内存不会出错");
        let moov = walked.boxes.iter().find(|b| &b.kind == b"moov");
        let moov = moov.ok_or(Problem::NotFmp4)?;
        let malformed = || Problem::Malformed { at: moov.at };
        let inside = |body, kind| {
            let found = children(body).ok_or_else(malformed)?;
            of_kind(found, kind).next().ok_or_else(malformed)
        };
        let body = moov.body(init);
        let trak = inside(body, b"trak")?;
        // 两者的版本 1 把创建与修改时刻写成 64 位，后面的字段晚 8 字节
        let field = |body, at: usize| -> Result<u32, Problem> {
            let mut fields = Fields::new(body, moov.at);
            let long = fields.u32()? >> 24 == 1;
            fields.take(if long { at + 8 } else { at })?;
            fields.u32()
        };
        let mut defaults = Defaults {
            track: field(inside(trak, b"tkhd")?, 8)?,
            timescale: field(inside(inside(trak, b"mdia")?, b"mdhd")?, 8)?,
            duration: 0,
            size: 0,
        };
        for trex in of_kind(
            children(inside(body, b"mvex")?).ok_or_else(malformed)?,
            b"trex",
        ) {
            let mut fields = Fields::new(trex, moov.at);
            fields.take(4)?;
            if fields.u32()? == defaults.track {
                fields.take(4)?;
                (defaults.duration, defaults.size) = (fields.u32()?, fields.u32()?);
            }
        }
        if defaults.timescale == 0 {
            return Err(malformed());
        }
        Ok(defaults)
    }
}

/// 分片 `segment`（须通过 [`crate::fmp4::check`]，`init` 为所用的 init 段）里第一条轨的各样本。
pub fn text_samples<'a>(init: &[u8], segment: &'a [u8]) -> Result<Vec<TextSample<'a>>, Problem> {
    let mut samples = Vec::new();
    visit_samples(init, segment, |sample, _| samples.push(sample))?;
    Ok(samples)
}

/// 逐个读取第一条轨的样本；第二个参数表示解码时间来自 tfdt。
pub(crate) fn visit_samples<'a>(
    init: &[u8],
    segment: &'a [u8],
    mut visit: impl FnMut(TextSample<'a>, bool),
) -> Result<(), Problem> {
    let defaults = Defaults::read(init)?;
    let walked = walk(&mut Cursor::new(segment)).expect("读内存不会出错");
    let mut remaining = segment.len();
    for moof in walked.boxes.iter().filter(|b| &b.kind == b"moof") {
        let malformed = || Problem::Malformed { at: moof.at };
        let mut at = moof.at;
        for traf in of_kind(children(moof.body(segment)).ok_or_else(malformed)?, b"traf") {
            let (mut own, mut duration, mut size) = (false, defaults.duration, defaults.size);
            let mut time = 0u64;
            let mut timed = false;
            for (kind, body) in children(traf).ok_or_else(malformed)? {
                let mut fields = Fields::new(body, moof.at);
                match &kind {
                    b"tfhd" => {
                        let flags = fields.u32()?;
                        own = fields.u32()? == defaults.track;
                        // 样本描述下标
                        fields.take(4 * usize::from(flags & 0x02 != 0))?;
                        if flags & 0x08 != 0 {
                            duration = fields.u32()?;
                        }
                        if flags & 0x10 != 0 {
                            size = fields.u32()?;
                        }
                    }
                    b"tfdt" => {
                        timed = true;
                        let long = fields.u32()? >> 24 == 1;
                        time = u64::from(fields.u32()?);
                        if long {
                            time = time << 32 | u64::from(fields.u32()?);
                        }
                    }
                    b"trun" if own => {
                        let flags = fields.u32()?;
                        let count = fields.u32()?;
                        if flags & 0x01 != 0 {
                            let offset = i64::from(fields.u32()? as i32);
                            at = moof.at.checked_add_signed(offset).ok_or_else(malformed)?;
                        }
                        fields.take(4 * usize::from(flags & 0x04 != 0))?;
                        // 每个样本至少一个字节：不照写错的个数循环
                        remaining = remaining
                            .checked_sub(count as usize)
                            .ok_or_else(malformed)?;
                        for _ in 0..count {
                            let mut entry = |bit, default| {
                                if flags & bit != 0 {
                                    fields.u32()
                                } else {
                                    Ok(default)
                                }
                            };
                            let (duration, size) = (entry(0x100, duration)?, entry(0x200, size)?);
                            // 标志与合成时间偏移
                            entry(0x400, 0)?;
                            entry(0x800, 0)?;
                            let end = at.checked_add(u64::from(size)).ok_or_else(malformed)?;
                            let data = segment.get(at as usize..end as usize);
                            let until = time.saturating_add(u64::from(duration));
                            let micros = |ticks| {
                                let us =
                                    u128::from(ticks) * 1_000_000 / u128::from(defaults.timescale);
                                i64::try_from(us).map_err(|_| malformed())
                            };
                            visit(
                                TextSample {
                                    start_us: micros(time)?,
                                    end_us: micros(until)?,
                                    data: data.ok_or_else(malformed)?,
                                },
                                timed,
                            );
                            (at, time) = (end, until);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
