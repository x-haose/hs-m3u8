//! 文件开头的分片索引：init 段（sidx 之前的部分）与 sidx（ISO/IEC 14496-12 8.16.3），可以有几级。

use hs_m3u8_hls::ByteRange;

use crate::segments::scale;

/// 一个文件的 init 段与各分片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub init: ByteRange,
    /// 按播放顺序
    pub segments: Vec<Indexed>,
}

/// 索引里的一个分片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Indexed {
    pub range: ByteRange,
    /// 在媒体时间线上的起点，微秒
    pub start_us: u64,
    pub duration_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IndexError {
    /// 还要读到文件的这么多字节才解得出
    #[error("索引还没读完，要读到第 {0} 字节")]
    Incomplete(u64),
    #[error("不是 fMP4，或内容不合法")]
    Malformed,
    /// 文件里没有分片索引（sidx）
    #[error("文件里没有分片索引（sidx）")]
    Missing,
}

/// 从文件的开头 `head` 读出索引。`head` 不够时报 [`IndexError::Incomplete`]，多读一些再试。
///
/// 简化：不看 MPD 写的 indexRange 与 Initialization 的范围，按它们通常的位置（依次在文件开头）读；见到放在别处的来源时
/// 改为按写的范围取。
pub fn read_index(head: &[u8]) -> Result<Index, IndexError> {
    let mut at = 0;
    let mut has_moov = false;
    loop {
        let (kind, size) = box_header(head, at)?;
        match &kind {
            b"sidx" if has_moov => break,
            b"moof" | b"mdat" => return Err(IndexError::Missing),
            _ => {}
        }
        has_moov |= &kind == b"moov";
        at = at.checked_add(size).ok_or(IndexError::Malformed)?;
    }
    let mut segments = Vec::new();
    let mut boxes_left = MAX_BOXES;
    sidx(head, at, 0, &mut boxes_left, &mut segments)?;
    Ok(Index {
        init: ByteRange {
            offset: 0,
            length: at,
        },
        segments,
    })
}

/// 最多几级、共几个 sidx：实际见到的是两级、几十个；防止写错的引用套个没完。
const MAX_DEPTH: usize = 4;
const MAX_BOXES: usize = 10_000;

/// 一个文件最多几个分片：每秒一片也有十几天。
const MAX_SEGMENTS: usize = 1_000_000;

/// 从 `at` 起的 sidx 列出的分片，接在 `segments` 后面；指向下一级索引的接着读，`boxes_left` 为还能读几个。
fn sidx(
    head: &[u8],
    at: u64,
    depth: usize,
    boxes_left: &mut usize,
    segments: &mut Vec<Indexed>,
) -> Result<(), IndexError> {
    let (kind, size) = box_header(head, at)?;
    if &kind != b"sidx" || depth >= MAX_DEPTH || *boxes_left == 0 {
        return Err(IndexError::Malformed);
    }
    *boxes_left -= 1;
    let end = at.checked_add(size).ok_or(IndexError::Malformed)?;
    let body = slice(head, at, size)?;
    // 头 8 字节，版本与标志 4，reference_ID 4
    let mut fields = Fields(body.get(8..).ok_or(IndexError::Malformed)?);
    let version = fields.u32()? >> 24;
    fields.u32()?;
    let timescale = fields.u32()?;
    if timescale == 0 {
        return Err(IndexError::Malformed);
    }
    // 最早的呈现时刻与 first_offset，版本 0 各 4 字节，之后各 8 字节
    let (mut time, first_offset) = if version == 0 {
        (u64::from(fields.u32()?), u64::from(fields.u32()?))
    } else {
        (fields.u64()?, fields.u64()?)
    };
    let micros = |ticks| scale(ticks, 1_000_000, u64::from(timescale));
    let count = fields.u32()? & 0xFFFF;
    let mut offset = end.checked_add(first_offset).ok_or(IndexError::Malformed)?;
    for _ in 0..count {
        let reference = fields.u32()?;
        let duration = fields.u32()?;
        fields.u32()?;
        let length = u64::from(reference & 0x7FFF_FFFF);
        if length == 0 || segments.len() >= MAX_SEGMENTS {
            return Err(IndexError::Malformed);
        }
        if reference >> 31 == 1 {
            sidx(head, offset, depth + 1, boxes_left, segments)?;
        } else {
            segments.push(Indexed {
                range: ByteRange { offset, length },
                start_us: micros(time),
                duration_us: micros(u64::from(duration)),
            });
        }
        time = time.saturating_add(u64::from(duration));
        offset = offset.checked_add(length).ok_or(IndexError::Malformed)?;
    }
    Ok(())
}

/// 从 `at` 起的 box 的类型与长度（至少 8）。
fn box_header(head: &[u8], at: u64) -> Result<([u8; 4], u64), IndexError> {
    let mut fields = Fields(slice(head, at, 8)?);
    let size = fields.u32()?;
    let kind = fields.u32()?.to_be_bytes();
    if !kind.iter().all(|b| (0x20..0x7F).contains(b)) {
        return Err(IndexError::Malformed);
    }
    let size = match size {
        1 => Fields(&slice(head, at, 16)?[8..]).u64()?,
        size => u64::from(size),
    };
    if size < 8 {
        return Err(IndexError::Malformed);
    }
    Ok((kind, size))
}

/// 从 `at` 起的 `len` 个字节；`head` 不够时报要读到哪里。
fn slice(head: &[u8], at: u64, len: u64) -> Result<&[u8], IndexError> {
    let end = at.checked_add(len).ok_or(IndexError::Malformed)?;
    if end > head.len() as u64 {
        return Err(IndexError::Incomplete(end));
    }
    Ok(&head[at as usize..end as usize])
}

/// 依次读大端整数。
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn u32(&mut self) -> Result<u32, IndexError> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(IndexError::Malformed)?;
        self.0 = rest;
        Ok(u32::from_be_bytes(*taken))
    }

    fn u64(&mut self) -> Result<u64, IndexError> {
        let high = u64::from(self.u32()?);
        Ok(high << 32 | u64::from(self.u32()?))
    }
}
