//! 没有 init 段的分片：MPEG-TS，或 RFC 8216 3.4 的打包音频（裸的 AAC（ADTS）、MP3、AC-3 或 E-AC-3 帧，前面可有
//! 多个 ID3v2 标签）。打包音频首个样本的 PTS 写在 owner 为 `com.apple.streaming.transportStreamTimestamp` 的 ID3
//! PRIV 帧里（90 kHz、33 位，与 TS 同一个时钟）。

use std::io::{self, Read, Seek, SeekFrom};

use crate::frame;

/// 没有 init 段的分片的格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Ts,
    Aac,
    Mp3,
    Ac3,
    Eac3,
}

impl Format {
    /// 全部格式。
    pub const ALL: [Format; 5] = [
        Format::Ts,
        Format::Aac,
        Format::Mp3,
        Format::Ac3,
        Format::Eac3,
    ];

    /// 打包音频的帧头格式；TS 为 None。
    pub(crate) fn framing(self) -> Option<frame::Framing> {
        match self {
            Format::Ts => None,
            Format::Aac => Some(frame::Framing::Adts),
            Format::Mp3 => Some(frame::Framing::Mpeg),
            Format::Ac3 | Format::Eac3 => Some(frame::Framing::Ac3),
        }
    }
}

/// 分片开头的信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub format: Format,
    /// 开头的 ID3 标签之后数据的起点，字节；TS 为 0
    pub data_start: u64,
    /// 打包音频首个样本的 PTS（90 kHz，未展开的 33 位值），取第一个带它的标签；TS 或没有时为 None
    pub timestamp: Option<i64>,
}

/// PRIV 帧里时间戳的 owner。
const TIMESTAMP_OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp";

/// 时间戳 PRIV 帧的内容长度：owner、NUL 与 8 字节的值。
const TIMESTAMP_FRAME_LEN: usize = TIMESTAMP_OWNER.len() + 1 + 8;

/// TS 包的字节数。
const TS_PACKET: usize = 188;

/// 识别格式要看的开头字节数：TS 的前两个包。
const PROBE_LEN: usize = 2 * TS_PACKET;

/// 允许前导伪装头（如 BMP / PNG / GIF / JPEG）的最大搜索字节数（64 KiB）。
const MAX_CAMO_PREFIX: usize = 64 * 1024;

/// 识别伪装头之后的 TS 至少连续验证的包数，防止图片压缩字节偶然碰撞 `0x47`。
const CAMO_VERIFY_PACKETS: usize = 4;

/// 验证非 PSI/PES 起头延续分片时向后核对同 PID 复现的最大包数。
const CAMO_PID_SCAN_PACKETS: usize = 32;

fn is_gif_magic(data: &[u8]) -> bool {
    data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")
}

fn has_camouflage_magic(data: &[u8]) -> bool {
    data.starts_with(b"\x89PNG\r\n\x1a\n")
        || data.starts_with(&[0xff, 0xd8, 0xff])
        || is_gif_magic(data)
        || (data.len() >= 14 && data.starts_with(b"BM") && data[6..10] == [0, 0, 0, 0])
        || (data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP")
}

/// 扫描带前导图片伪装头（PNG / JPEG / GIF / BMP / WebP）的 MPEG-TS 起点偏移。
///
/// 仅当开头明确命中已知伪装容器魔数时才启动扫描，绝不跳过未伪装但首包损坏的 TS 分片；
/// 起点包除连续 4 包合法未加扰 TS 头与合法自适应区长度外，还须为合法 PAT（`PID == 0`）或与后续包共享有效 PID，
/// 消除在 `real_offset - 188` 处退化为单包随机碰撞的误判。
pub fn camouflaged_ts_offset(data: &[u8]) -> Option<usize> {
    let min_tail = CAMO_VERIFY_PACKETS * TS_PACKET;
    if data.len() <= min_tail || !has_camouflage_magic(data) {
        return None;
    }
    let max_offset = (data.len() - min_tail).min(MAX_CAMO_PREFIX);
    for offset in 1..=max_offset {
        if is_valid_ts_run(&data[offset..]) {
            return Some(offset);
        }
    }
    None
}

fn ts_packet_pid(pkt: &[u8]) -> u16 {
    (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2])
}

fn is_valid_unscrambled_ts_packet(pkt: &[u8]) -> bool {
    if pkt[0] != 0x47 {
        return false;
    }
    // TEI 须为 0，且 standalone 明文 TS 的 transport_scrambling_control (bits 7..6) 须为 00
    if (pkt[1] & 0x80) != 0 || (pkt[3] & 0xc0) != 0 {
        return false;
    }
    match (pkt[3] >> 4) & 0x03 {
        0b00 => false,
        0b01 => true,
        0b10 => pkt[4] == 183,
        0b11 => pkt[4] <= 182,
        _ => unreachable!(),
    }
}

fn ts_payload_offset(pkt: &[u8]) -> Option<usize> {
    let offset = match (pkt[3] >> 4) & 0x03 {
        0b01 => 4usize,
        0b11 => 5usize + usize::from(pkt[4]),
        _ => return None,
    };
    (offset < TS_PACKET).then_some(offset)
}

fn is_valid_psi_start_packet(pkt: &[u8]) -> bool {
    if (pkt[1] & 0x40) == 0 {
        return false;
    }
    let pid = ts_packet_pid(pkt);
    let Some(payload_start) = ts_payload_offset(pkt) else {
        return false;
    };
    let pointer = usize::from(pkt[payload_start]);
    let sec_pos = payload_start + 1 + pointer;
    if sec_pos + 3 > TS_PACKET {
        return false;
    }
    let table_id = pkt[sec_pos];
    let b1 = pkt[sec_pos + 1];
    let b2 = pkt[sec_pos + 2];
    if (b1 & 0x80) == 0 {
        return false;
    }
    let section_length = (usize::from(b1 & 0x0f) << 8) | usize::from(b2);
    if !(9..=1021).contains(&section_length) {
        return false;
    }
    let valid_table = match (pid, table_id) {
        (0x0000, 0x00) => (b1 & 0x40) == 0,
        (0x0010, 0x40 | 0x41) | (0x0011, 0x42 | 0x46) => true,
        (0x0020..=0x1ffe, 0x02) => {
            if (b1 & 0x40) != 0 || section_length < 13 {
                return false;
            }
            if sec_pos + 12 <= TS_PACKET {
                let prog_info_len =
                    (usize::from(pkt[sec_pos + 10] & 0x0f) << 8) | usize::from(pkt[sec_pos + 11]);
                if prog_info_len > section_length - 13 {
                    return false;
                }
            }
            true
        }
        _ => false,
    };
    if !valid_table {
        return false;
    }
    let sec_end = sec_pos + 3 + section_length;
    if sec_end < TS_PACKET {
        let next_byte = pkt[sec_end];
        if next_byte != 0xff && (sec_end + 2 >= TS_PACKET || (pkt[sec_end + 1] & 0x80) == 0) {
            return false;
        }
    }
    true
}

fn is_valid_pes_start_packet(pkt: &[u8]) -> bool {
    if (pkt[1] & 0x40) == 0 {
        return false;
    }
    let pid = ts_packet_pid(pkt);
    if !(0x0020..=0x1ffe).contains(&pid) {
        return false;
    }
    let Some(payload_start) = ts_payload_offset(pkt) else {
        return false;
    };
    payload_start + 4 <= TS_PACKET
        && pkt[payload_start..payload_start + 3] == [0x00, 0x00, 0x01]
        && pkt[payload_start + 3] >= 0xbc
}

fn is_valid_ts_run(tail: &[u8]) -> bool {
    for k in 0..CAMO_VERIFY_PACKETS {
        let at = k * TS_PACKET;
        if !is_valid_unscrambled_ts_packet(&tail[at..at + TS_PACKET]) {
            return false;
        }
    }
    let first_pkt = &tail[..TS_PACKET];
    if is_valid_psi_start_packet(first_pkt) || is_valid_pes_start_packet(first_pkt) {
        return true;
    }
    let first_pid = ts_packet_pid(first_pkt);
    if first_pid == 0x1fff {
        return false;
    }
    let first_cc = first_pkt[3] & 0x0f;
    let scan_packets = (tail.len() / TS_PACKET).min(CAMO_PID_SCAN_PACKETS);
    for k in 1..scan_packets {
        let at = k * TS_PACKET;
        let pkt = &tail[at..at + TS_PACKET];
        if !is_valid_unscrambled_ts_packet(pkt) {
            return false;
        }
        if ts_packet_pid(pkt) == first_pid {
            let next_cc = pkt[3] & 0x0f;
            return next_cc == ((first_cc + 1) & 0x0f) || next_cc == first_cc;
        }
    }
    false
}

/// ID3v1 标签的字节数（MP3 文件末尾，以 `TAG` 开头）。
const ID3V1_LEN: usize = 128;

/// 读出分片开头的信息：TS 要偏移 0 处、长度够时偏移 188 处都是同步字节 0x47；打包音频要 ID3 标签之后是 ADTS、
/// MPEG 音频或 AC-3 / E-AC-3 的合法帧头。都不是（含标签不完整、长度字段不合法）时为 None。只读开头与标签里的帧头，
/// 大标签（如带封面图）不整个读进来。
pub fn read_head(reader: &mut (impl Read + Seek)) -> io::Result<Option<Head>> {
    let mut start = 0u64;
    let mut timestamp = None;
    loop {
        reader.seek(SeekFrom::Start(start))?;
        let mut probe = Vec::with_capacity(PROBE_LEN);
        reader
            .by_ref()
            .take(PROBE_LEN as u64)
            .read_to_end(&mut probe)?;
        let data = probe.as_slice();
        if data.starts_with(b"ID3") {
            let Some(tag) = TagHeader::parse(data) else {
                return Ok(None);
            };
            if timestamp.is_none() {
                timestamp = tag.timestamp(reader, start)?;
            }
            start += tag.len();
            continue;
        }
        if data.first() == Some(&0x47) && start == 0 && !is_gif_magic(data) {
            return Ok(
                (data.len() < PROBE_LEN || data[TS_PACKET] == 0x47).then_some(Head {
                    format: Format::Ts,
                    data_start: 0,
                    timestamp: None,
                }),
            );
        }
        // 打包音频：开头是合法的帧头（判定见 crate::frame）
        let format = if frame::is_adts(data) {
            Format::Aac
        } else if frame::mpeg_audio(data).is_some() {
            Format::Mp3
        } else {
            match frame::ac3(data) {
                Some((frame, _)) if frame.substream.is_none() => Format::Ac3,
                Some(_) => Format::Eac3,
                None => return Ok(None),
            }
        };
        return Ok(Some(Head {
            format,
            data_start: start,
            timestamp,
        }));
    }
}

/// 没有 init 段的分片 `data`（开头的信息为 `head`，见 [`read_head`]）截在一个 TS 包、音频帧或 ID3v2 标签中间：
/// - TS 要前两个包的起点都是同步字，末尾不足一个包的部分也以同步字起头；
/// - 打包音频从开头起逐个切出 ID3v2 标签或帧，最后一个超出了数据，或末尾切不出的字节比帧头或标签头短、开头与同步字
///   或 `ID3` 相同。中途有切不出的字节的不算。
///
/// 恰好在包、帧或标签的边界上结束的看不出截断，不算。
pub fn truncated(data: &[u8], head: &Head) -> bool {
    if head.format == Format::Ts {
        let partial = data.len() % TS_PACKET;
        return data.get(TS_PACKET) == Some(&0x47)
            && partial != 0
            && data[data.len() - partial] == 0x47;
    }
    let mut at = head.data_start as usize;
    loop {
        let rest = &data[at..];
        if rest.is_empty() || is_id3v1(rest) {
            return false;
        }
        match item(head.format, rest) {
            Some(item) if item.len <= rest.len() => at += item.len,
            Some(_) => return true,
            None => return cut_header(head.format, rest),
        }
    }
}

/// `tail`（打包音频末尾切不出标签或帧的字节）是截断的帧头或 ID3v2 标签头：比读出它要的字节少（标签头 10 字节；帧头
/// ADTS 7 字节，MPEG 音频 4 字节，AC-3 至多 7 字节、E-AC-3 至多 12 字节，见 [`frame`]），开头与 `ID3` 或同步字
/// （ADTS 为 12 位的 0xFFF，MPEG 音频为 11 位的 0x7FF，AC-3 与 E-AC-3 为 0x0B77）的前几个字节相同。
fn cut_header(format: Format, tail: &[u8]) -> bool {
    let starts = |sync: [u8; 2], mask: [u8; 2]| {
        tail.iter()
            .zip(sync.iter().zip(&mask))
            .all(|(byte, (sync, mask))| byte & mask == *sync)
    };
    let tag = tail.len() < 10 && b"ID3".starts_with(&tail[..tail.len().min(3)]);
    let frame = match format {
        Format::Aac => tail.len() < 7 && starts([0xFF, 0xF0], [0xFF, 0xF0]),
        Format::Mp3 => tail.len() < 4 && starts([0xFF, 0xE0], [0xFF, 0xE0]),
        Format::Ac3 => tail.len() < 7 && starts([0x0B, 0x77], [0xFF, 0xFF]),
        Format::Eac3 => tail.len() < 12 && starts([0x0B, 0x77], [0xFF, 0xFF]),
        Format::Ts => false,
    };
    tag || frame
}

/// 一个 ID3v2 标签或打包音频的帧。
pub(crate) struct Item {
    /// 字节数，可能超出数据
    pub len: usize,
    /// 帧头里比较是否同一路流的参数；标签为 None
    pub header: Option<frame::Header>,
}

/// `data` 开头的 ID3v2 标签或 `format`（打包音频）的帧；都不是、或是读不出帧长的自由格式 MP3 时为 None。
pub(crate) fn item(format: Format, data: &[u8]) -> Option<Item> {
    if let Some(tag) = TagHeader::parse(data) {
        return Some(Item {
            len: usize::try_from(tag.len()).ok()?,
            header: None,
        });
    }
    let framing = format.framing().expect("TS 分片没有标签与帧");
    let (header, len) = frame::header(framing, data)?;
    Some(Item {
        len: len?,
        header: Some(header),
    })
}

/// `data` 是分片末尾的 ID3v1 标签（128 字节，以 `TAG` 开头）。
pub(crate) fn is_id3v1(data: &[u8]) -> bool {
    data.len() == ID3V1_LEN && data.starts_with(b"TAG")
}

/// ID3v2 标签头（10 字节）。
struct TagHeader {
    version: u8,
    flags: u8,
    /// 头与尾部之间的字节数：扩展头、各帧与填充
    body: u64,
}

impl TagHeader {
    /// 头不完整或长度字段不合法时为 None。
    fn parse(data: &[u8]) -> Option<TagHeader> {
        let header = data.get(..10).filter(|h| h.starts_with(b"ID3"))?;
        Some(TagHeader {
            version: header[3],
            flags: header[5],
            body: syncsafe(&header[6..10])?,
        })
    }

    /// 标签总长，含头与尾部。
    fn len(&self) -> u64 {
        let footer = if self.flags & 0x10 != 0 { 10 } else { 0 };
        10 + self.body + footer
    }

    /// 从 `start` 开始的这个标签里时间戳 PRIV 帧的值：8 字节大端数的低 33 位。只认 v2.3 与 v2.4；帧长度超出标签等
    /// 写法不合规时为 None。
    fn timestamp(&self, reader: &mut (impl Read + Seek), start: u64) -> io::Result<Option<i64>> {
        if !matches!(self.version, 3 | 4) {
            return Ok(None);
        }
        let end = start + 10 + self.body;
        let mut at = start + 10;
        // 扩展头：v2.4 的长度为 syncsafe 且含长度字段本身，v2.3 的为普通整数且不含长度字段
        if self.flags & 0x40 != 0 {
            let Some(size) = read_at::<4>(reader, at, end)? else {
                return Ok(None);
            };
            let skip = match self.version {
                4 => syncsafe(&size),
                _ => Some(u64::from(u32::from_be_bytes(size)) + 4),
            };
            let Some(skip) = skip else {
                return Ok(None);
            };
            at += skip;
        }
        // 各帧：4 字节 ID、4 字节长度（v2.4 为 syncsafe）、2 字节标志；ID 为 0 即进入填充
        while let Some(header) = read_at::<10>(reader, at, end)? {
            if header[0] == 0 {
                return Ok(None);
            }
            let size = match self.version {
                4 => syncsafe(&header[4..8]),
                _ => Some(u64::from(u32::from_be_bytes(
                    header[4..8].try_into().expect("切片长 4"),
                ))),
            };
            let Some(size) = size.filter(|&size| at + 10 + size <= end) else {
                return Ok(None);
            };
            if &header[..4] == b"PRIV" && size == TIMESTAMP_FRAME_LEN as u64 {
                let Some(data) = read_at::<TIMESTAMP_FRAME_LEN>(reader, at + 10, end)? else {
                    return Ok(None);
                };
                if data.starts_with(TIMESTAMP_OWNER) && data[TIMESTAMP_OWNER.len()] == 0 {
                    let value: [u8; 8] = data[TIMESTAMP_FRAME_LEN - 8..]
                        .try_into()
                        .expect("切片长 8");
                    return Ok(Some((u64::from_be_bytes(value) & ((1 << 33) - 1)) as i64));
                }
            }
            at += 10 + size;
        }
        Ok(None)
    }
}

/// 从 `at` 起读 `N` 字节；超出 `end` 或读到末尾时为 None。
fn read_at<const N: usize>(
    reader: &mut (impl Read + Seek),
    at: u64,
    end: u64,
) -> io::Result<Option<[u8; N]>> {
    if at + N as u64 > end {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(at))?;
    let mut buf = Vec::with_capacity(N);
    reader.take(N as u64).read_to_end(&mut buf)?;
    Ok(buf.try_into().ok())
}

/// 4 个各 7 位的字节（最高位须为 0）表示的长度。
fn syncsafe(bytes: &[u8]) -> Option<u64> {
    bytes.iter().try_fold(0u64, |size, &b| {
        (b < 0x80).then_some(size << 7 | u64::from(b))
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn head(data: &[u8]) -> Option<Head> {
        read_head(&mut Cursor::new(data)).unwrap()
    }

    fn format(data: &[u8]) -> Option<Format> {
        head(data).map(|h| h.format)
    }

    fn ts_packets(count: usize) -> Vec<u8> {
        let mut data = vec![0u8; 188 * count];
        for packet in data.chunks_mut(188) {
            packet[0] = 0x47;
        }
        data
    }

    /// v2.4 的 syncsafe 长度。
    fn syncsafe_bytes(size: usize) -> [u8; 4] {
        [size >> 21, size >> 14, size >> 7, size].map(|b| (b & 0x7F) as u8)
    }

    /// v2.4 的帧。
    fn frame(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        [id.as_slice(), &syncsafe_bytes(data.len()), &[0, 0], data].concat()
    }

    /// 时间戳 PRIV 帧的内容。
    fn priv_timestamp(value: u64) -> Vec<u8> {
        [TIMESTAMP_OWNER, &[0], &value.to_be_bytes()].concat()
    }

    /// v2.4 标签：`flags` 为头里的标志，`body` 为扩展头与各帧，后面补 `padding` 个 0。
    fn tag(flags: u8, body: &[u8], padding: usize) -> Vec<u8> {
        let size = body.len() + padding;
        let footer = if flags & 0x10 != 0 {
            [b"3DI\x04\x00".as_slice(), &[flags], &syncsafe_bytes(size)].concat()
        } else {
            Vec::new()
        };
        [
            b"ID3\x04\x00".as_slice(),
            &[flags],
            &syncsafe_bytes(size),
            body,
            &vec![0; padding],
            &footer,
        ]
        .concat()
    }

    const ADTS: [u8; 7] = [0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC];

    #[test]
    fn formats_are_told_apart() {
        use Format::*;
        let mp3 = [0xFF, 0xFB, 0x90, 0x64];
        let ac3 = [0x0B, 0x77, 0, 0, 0, 8 << 3, 0];
        // strmtyp 0、frmsiz 383（768 字节）、48 kHz、每帧 6 块、5.1、bsid 16
        let eac3 = [0x0B, 0x77, 0x01, 0x7F, 0x3F, 16 << 3, 0];
        assert_eq!(format(&ts_packets(3)), Some(Ts));
        // 不足两个包时只看首字节；第二个包错位不是 TS
        assert_eq!(format(&ts_packets(1)), Some(Ts));
        let mut shifted = ts_packets(3);
        shifted[188] = 0;
        assert_eq!(format(&shifted), None);
        for (data, expected) in [(&ADTS[..], Aac), (&mp3, Mp3), (&ac3, Ac3), (&eac3, Eac3)] {
            assert_eq!(format(data), Some(expected));
            // 前面的 ID3 标签可有多个、可带尾部、可很长
            let first = tag(0, &frame(b"TIT2", b"\x03title"), 0);
            let second = tag(0x10, &[], 70 * 1024);
            let tagged = [first.as_slice(), &second, data].concat();
            assert_eq!(
                head(&tagged),
                Some(Head {
                    format: expected,
                    data_start: (first.len() + second.len()) as u64,
                    timestamp: None,
                })
            );
        }
        // 同步字对、帧头不合法：ADTS 的采样率下标 13，MPEG 音频的版本位为保留值 01；ADTS 的 layer 不为 0 不认作 AAC
        let mut reserved_rate = ADTS;
        reserved_rate[2] = reserved_rate[2] & 0xC3 | 13 << 2;
        assert_eq!(format(&reserved_rate), None);
        assert_eq!(format(&[0xFF, 0xEB, 0x90, 0x64]), None);
        let mut layer = ADTS;
        layer[1] |= 0b10;
        assert_ne!(format(&layer), Some(Aac));
        // ID3 之后不是音频、标签超出数据、长度字段最高位为 1、bsid 超出 AC-3 与 E-AC-3 的范围、空
        assert_eq!(format(&[tag(0, &[], 0), b"<html>".to_vec()].concat()), None);
        assert_eq!(format(&tag(0, &[], 20)[..15]), None);
        assert_eq!(format(b"ID3\x04\x00\x00\x00\x00\x00\x80\xFF\xF1"), None);
        assert_eq!(format(&[0x0B, 0x77, 0, 0, 0, 20 << 3]), None);
        assert_eq!(format(&[]), None);
    }

    #[test]
    fn truncation_is_a_partial_packet_frame_or_tag_at_the_end() {
        use crate::frame::testing::{ac3_syncframe, adts_frame};
        let cut = |data: &[u8]| truncated(data, &head(data).unwrap());

        // TS：末尾不足一个包、以同步字起头的是截断；整包结束、末尾跟着填充、只有一个包的不算
        let ts = ts_packets(3);
        assert!(cut(&ts[..400]));
        assert!(cut(&ts[..189]));
        assert!(!cut(&ts));
        assert!(!cut(&[ts.clone(), vec![4; 4]].concat()));
        assert!(!cut(&ts[..100]));

        // ADTS：最后一帧超出数据、帧头不全是截断；整帧结束、末尾跟着填充或 ID3v1 标签的不算
        let frames = adts_frame(1, 3, 2, 20).repeat(3);
        assert!(cut(&frames[..50]));
        assert!(cut(&frames[..43]));
        assert!(!cut(&frames));
        assert!(!cut(&[frames.clone(), vec![2; 2]].concat()));
        let id3v1 = [b"TAG".as_slice(), &[0; 125]].concat();
        assert!(!cut(&[frames.clone(), id3v1].concat()));
        // 截在帧之间的 ID3v2 标签里
        let timed = tag(0, &frame(b"PRIV", &priv_timestamp(1)), 0);
        assert!(cut(&[frames.clone(), timed[..20].to_vec()].concat()));
        assert!(cut(&[frames.clone(), b"ID".to_vec()].concat()));
        // 中途有切不出的字节
        let damaged = [&frames[..20], &[0; 9], &frames[..23]].concat();
        assert!(!cut(&damaged));

        // AC-3：完整的帧之后，11 个 0x0B 的填充不是截断的帧头
        let ac3 = ac3_syncframe(8, 2, false);
        assert!(cut(&ac3[..100]));
        assert!(!cut(&[ac3, vec![0x0B; 11]].concat()));
    }

    #[test]
    fn the_timestamp_is_the_low_33_bits_of_the_first_priv_frame() {
        let other = frame(b"PRIV", b"com.example\0abc");
        let stamp = frame(b"PRIV", &priv_timestamp((1 << 40) | 0x0dac29));
        let first = tag(0, &[other, stamp].concat(), 4);
        let second = tag(0, &frame(b"PRIV", &priv_timestamp(180_000)), 300);
        let data = [first.as_slice(), &second, &ADTS].concat();
        assert_eq!(head(&data).unwrap().timestamp, Some(0x0dac29));
    }

    #[test]
    fn extended_headers_footers_and_v2_3_sizes_are_understood() {
        let stamp = frame(b"PRIV", &priv_timestamp(900_000));
        // v2.4 扩展头：长度 6（含长度字段），1 字节标志数与 1 字节标志
        let extended = [syncsafe_bytes(6).as_slice(), &[1, 0]].concat();
        let data = [
            tag(0x40 | 0x10, &[extended, stamp].concat(), 0),
            ADTS.to_vec(),
        ]
        .concat();
        assert_eq!(head(&data).unwrap().timestamp, Some(900_000));

        // v2.3：帧长度是普通整数
        let data_v3 = priv_timestamp(900_000);
        let v3_frame = [
            b"PRIV".as_slice(),
            &(data_v3.len() as u32).to_be_bytes(),
            &[0, 0],
            &data_v3,
        ]
        .concat();
        let mut v3 = tag(0, &v3_frame, 0);
        v3[3] = 3;
        let data = [v3, ADTS.to_vec()].concat();
        assert_eq!(head(&data).unwrap().timestamp, Some(900_000));
    }

    #[test]
    fn malformed_timestamps_are_none_but_the_format_is_still_read() {
        let timestamp = |tag: Vec<u8>| {
            let head = head(&[tag, ADTS.to_vec()].concat()).unwrap();
            assert_eq!(head.format, Format::Aac);
            head.timestamp
        };
        assert_eq!(timestamp(tag(0, &frame(b"TIT2", b"\x03title"), 10)), None);
        // owner 对而值不是 8 字节
        let short = [TIMESTAMP_OWNER, &[0], &[1, 2, 3]].concat();
        assert_eq!(timestamp(tag(0, &frame(b"PRIV", &short), 0)), None);
        // 帧长度超出标签
        let mut overrun = tag(0, &frame(b"PRIV", &priv_timestamp(1)), 0);
        overrun[17] = 0x7F;
        assert_eq!(timestamp(overrun), None);
        // v2.2 没有 4 字节的帧 ID
        let mut v2_2 = tag(0, &frame(b"PRIV", &priv_timestamp(1)), 0);
        v2_2[3] = 2;
        assert_eq!(timestamp(v2_2), None);
    }

    #[test]
    fn camouflaged_ts_detects_image_prefix_and_rejects_corrupt_ts_or_plain_images() {
        let mut valid_ts = ts_packets(5);
        for pkt in valid_ts.chunks_mut(188) {
            pkt[3] = 0x10; // payload-only adaptation_field_control = 01
        }
        // 848 字节 BMP 伪装头（即使在 848 - 188 = 660 处植入伪造 0x47 + 合法 afc + 随机 PID，也绝不在 660 提前误命中）
        let mut bmp_prefix = vec![0u8; 848];
        bmp_prefix[0] = b'B';
        bmp_prefix[1] = b'M';
        bmp_prefix[848 - 188] = 0x47;
        bmp_prefix[848 - 188 + 1] = 0x05;
        bmp_prefix[848 - 188 + 2] = 0x55;
        bmp_prefix[848 - 188 + 3] = 0x10;
        let bmp_wrapped = [bmp_prefix.as_slice(), &valid_ts].concat();
        assert_eq!(camouflaged_ts_offset(&bmp_wrapped), Some(848));

        // PNG 与 GIF89a（首字节 'G' == 0x47，含恰好 188 字节 GIF 伪装头）均可准确剥离，且小 GIF 图绝不被 read_head 误认作裸 TS
        let png_wrapped = [&b"\x89PNG\r\n\x1a\n"[..], &[0u8; 120], &valid_ts].concat();
        assert_eq!(camouflaged_ts_offset(&png_wrapped), Some(128));
        let gif_wrapped = [&b"GIF89a"[..], &[0u8; 58], &valid_ts].concat();
        assert_eq!(camouflaged_ts_offset(&gif_wrapped), Some(64));
        let gif_188_wrapped = [&b"GIF89a"[..], &[0u8; 182], &valid_ts].concat();
        assert_eq!(head(&gif_188_wrapped), None);
        assert_eq!(camouflaged_ts_offset(&gif_188_wrapped), Some(188));
        let tiny_empty_gif = [&b"GIF89a"[..], &[0u8; 37]].concat();
        assert_eq!(head(&tiny_empty_gif), None);
        assert_eq!(camouflaged_ts_offset(&tiny_empty_gif), None);

        // 首包为孤立 PMT (PID=0x1000, table_id=0x02) 或单帧音频 PES (PID=0x0101)，后接 20 个连续视频包 (PID=0x0100) 时绝不误删首包
        let mut video_run = vec![0u8; 20 * 188];
        for (idx, pkt) in video_run.chunks_mut(188).enumerate() {
            pkt[0] = 0x47;
            pkt[1] = 0x01;
            pkt[2] = 0x00;
            pkt[3] = 0x10 | ((idx as u8) & 0x0f);
        }
        let mut pmt_pkt = vec![0xffu8; 188];
        pmt_pkt[0..5].copy_from_slice(&[0x47, 0x50, 0x00, 0x10, 0x00]); // PID=0x1000, PUSI=1, pointer=0
        pmt_pkt[5..18].copy_from_slice(&[
            0x02, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0xe1, 0x00, 0xf0, 0x00,
            0x12, // section_length=13, program_info_length=0 + CRC start
        ]);
        pmt_pkt[18..21].copy_from_slice(&[0x34, 0x56, 0x78]);
        let bmp_pmt_ts = [bmp_prefix.as_slice(), &pmt_pkt, &video_run].concat();
        assert_eq!(camouflaged_ts_offset(&bmp_pmt_ts), Some(848));

        let mut audio_pes_pkt = vec![0u8; 188];
        audio_pes_pkt[0..8].copy_from_slice(&[0x47, 0x41, 0x01, 0x10, 0x00, 0x00, 0x01, 0xc0]);
        let bmp_audio_pes_ts = [bmp_prefix.as_slice(), &audio_pes_pkt, &video_run].concat();
        assert_eq!(camouflaged_ts_offset(&bmp_audio_pes_ts), Some(848));

        // 纯图片与 HTML 不得误判
        assert_eq!(
            camouflaged_ts_offset(&[&b"GIF89a"[..], &[0u8; 2048]].concat()),
            None
        );
        assert_eq!(
            camouflaged_ts_offset(b"<html><body>404 Not Found</body></html>"),
            None
        );

        // 首字节 0x47 但非 GIF 的损坏 TS（如第 2 包损坏）不得跳过首包掩盖错误
        let mut corrupt_ts = valid_ts.clone();
        corrupt_ts[188] = 0x00;
        assert_eq!(camouflaged_ts_offset(&corrupt_ts), None);

        // 首字节本身损坏（非伪装图片魔数）的 TS 分片亦严禁跳过首包
        let mut corrupt_first_byte = valid_ts;
        corrupt_first_byte[0] = 0x00;
        assert_eq!(camouflaged_ts_offset(&corrupt_first_byte), None);
    }
}
