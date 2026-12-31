//! 分片与 init 段的内容校验：拦下解密错误、伪装页面、错误响应等不是媒体数据的内容与没写完的内容，不写盘。

use std::collections::HashMap;
use std::io::Cursor;

use hs_m3u8_remux::fmp4::{self, Problem};
use hs_m3u8_remux::standalone::{self, Format};
use url::Url;

use crate::crypto::DecryptError;
use crate::{Error, IntegrityFailure, Unsupported};

/// 取到的内容的格式。
pub(crate) enum Container {
    /// fMP4 的 init 段（按它自己的 trex 核对）
    Fmp4Init,
    /// fMP4 的分片：`trex` 为所用 init 段里各轨的默认样本长度（见 [`fmp4::trex_sample_sizes`]）
    Fmp4 { trex: HashMap<u32, u32> },
    /// 没有 init 段的分片：TS 或打包音频
    Standalone,
    /// 没有 init 段的字幕分片：文本，换成 WebVTT 时核对（见 [`crate::subtitles::to_webvtt`]）
    Text,
}

/// 分片或 init 段内容校验失败的原因。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContentError {
    /// 没写完（见 [`Error::Incomplete`]）
    Incomplete,
    Invalid(IntegrityFailure),
    /// fMP4 从第 `at` 字节起的 moof 用了绝对位置（见 [`Unsupported::Fmp4BaseDataOffset`]）
    BaseDataOffset {
        at: u64,
    },
    /// init 段是 TS（见 [`Unsupported::TsInit`]）
    TsInit,
}

impl ContentError {
    /// 取自 `url` 的数据的失败。
    pub(crate) fn into_error(self, url: &Url) -> Error {
        let url = Box::new(url.clone());
        match self {
            ContentError::Incomplete => Error::Incomplete { url },
            ContentError::Invalid(kind) => Error::Integrity { url, kind },
            ContentError::BaseDataOffset { at } => {
                Error::Unsupported(Unsupported::Fmp4BaseDataOffset { url, at })
            }
            ContentError::TsInit => Error::Unsupported(Unsupported::TsInit(url)),
        }
    }

    /// fMP4 `data` 的结构问题。
    pub(crate) fn of_fmp4(problem: Problem, data: &[u8]) -> ContentError {
        let invalid = ContentError::Invalid;
        match problem {
            Problem::Incomplete => ContentError::Incomplete,
            Problem::BaseDataOffset { at } => ContentError::BaseDataOffset { at },
            Problem::NotFmp4 => invalid(IntegrityFailure::NotFmp4(head(data))),
            Problem::TrailingBytes { at, len } => {
                invalid(IntegrityFailure::Fmp4TrailingBytes { at, len })
            }
            Problem::BoxTooSmall { at, size } => {
                invalid(IntegrityFailure::Fmp4BoxTooSmall { at, size })
            }
            Problem::Malformed { at } => invalid(IntegrityFailure::Fmp4Malformed { at }),
            Problem::OpenBoxTooLarge { at, size } => {
                invalid(IntegrityFailure::Fmp4OpenBoxTooLarge { at, size })
            }
        }
    }
}

/// 校验取到的 `data`：fMP4 的 init 段与分片见 [`fmp4::check`]（init 段按它自己的 trex；不是 fMP4 而是 TS 的 init 段
/// 报不支持），并把长度写 0 的最后一个 box 改写成实际长度（见 [`fmp4::seal`]）；没有 init 段的分片须认得出格式（见
/// [`standalone::read_head`]），对带 BMP/PNG/GIF/JPEG 等前导伪装头的合法 MPEG-TS 自动就地剥离伪装头，截在 TS 包、帧或标签
/// 中间的为没写完（见 [`standalone::truncated`]）；字幕的文本不在这里核对。
pub(crate) fn check(data: &mut Vec<u8>, container: &Container) -> Result<(), ContentError> {
    match container {
        Container::Fmp4Init => {
            let trex = fmp4::trex_sample_sizes(data).map_err(|p| init_problem(p, data))?;
            fmp4::seal(data, &trex).map_err(|p| init_problem(p, data))
        }
        Container::Fmp4 { trex } => {
            fmp4::seal(data, trex).map_err(|p| ContentError::of_fmp4(p, data))
        }
        Container::Text => Ok(()),
        Container::Standalone => match standalone_head(data) {
            Some(found) if standalone::truncated(data, &found) => Err(ContentError::Incomplete),
            Some(_) => Ok(()),
            None => {
                if let Some(offset) = standalone::camouflaged_ts_offset(data) {
                    let ts_head = standalone::Head {
                        format: Format::Ts,
                        data_start: 0,
                        timestamp: None,
                    };
                    if standalone::truncated(&data[offset..], &ts_head) {
                        return Err(ContentError::Incomplete);
                    }
                    data.drain(..offset);
                    return Ok(());
                }
                Err(ContentError::Invalid(
                    IntegrityFailure::UnrecognizedSegment(head(data)),
                ))
            }
        },
    }
}

/// init 段 `data` 的结构问题：不是 fMP4 而是 TS 的节目表的为 [`ContentError::TsInit`]。节目表的 PAT 与 PMT 各占至少
/// 一个包：前两个包的起点都是同步字才认作 TS。
fn init_problem(problem: Problem, data: &[u8]) -> ContentError {
    let ts = data.len() >= 2 * TS_PACKET
        && data[TS_PACKET] == 0x47
        && standalone_head(data).is_some_and(|h| h.format == Format::Ts);
    match problem {
        Problem::NotFmp4 if ts => ContentError::TsInit,
        problem => ContentError::of_fmp4(problem, data),
    }
}

/// TS 包的字节数。
const TS_PACKET: usize = 188;

/// 没有 fMP4 结构的 `data` 开头的信息；认不出格式时为 None（见 [`standalone::read_head`]）。
fn standalone_head(data: &[u8]) -> Option<standalone::Head> {
    standalone::read_head(&mut Cursor::new(data)).expect("读内存不会出错")
}

/// 解密失败的分片或 init 段：解出的明文（密文不足整块时为整块部分，都不去填充）是截断的媒体数据时为没写完，判断同
/// 解密成功时（见 [`check`]）；不是的报原来的错：密文不足整块为长度不对（如源站返回的是错误页面、完整的内容后面多了
/// 字节），填充不合法多为 key 不对。完整的内容之后的填充字节不像 box、TS 包或帧的开头，不会被当成截断。
pub(crate) fn decrypt_failure(error: DecryptError, container: &Container) -> ContentError {
    let (mut plain, otherwise) = match error {
        DecryptError::Padding { plain } => (plain, IntegrityFailure::Padding),
        DecryptError::Unaligned { len, whole } => (whole, IntegrityFailure::CipherLength(len)),
    };
    if check(&mut plain, container) == Err(ContentError::Incomplete) {
        ContentError::Incomplete
    } else {
        ContentError::Invalid(otherwise)
    }
}

/// 开头最多 16 字节的十六进制，用于错误信息。
fn head(data: &[u8]) -> String {
    data.iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_packets(count: usize) -> Vec<u8> {
        let mut data = vec![0u8; 188 * count];
        for packet in data.chunks_mut(188) {
            packet[0] = 0x47;
        }
        data
    }

    #[test]
    fn standalone_segments_must_be_recognized_and_whole() {
        let check = |mut data: Vec<u8>| check(&mut data, &Container::Standalone);
        // 帧头声明帧长 16 字节的 ADTS 帧
        let adts = [&[0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC][..], &[0; 9]].concat();
        assert_eq!(check(ts_packets(3)), Ok(()));
        assert_eq!(check(adts.clone()), Ok(()));
        // 截在包或帧中间
        assert_eq!(
            check(ts_packets(3)[..500].to_vec()),
            Err(ContentError::Incomplete)
        );
        assert_eq!(check(adts[..7].to_vec()), Err(ContentError::Incomplete));

        let mut shifted = ts_packets(3);
        shifted[188] = 0;
        assert!(check(shifted).is_err());
        assert_eq!(
            check(b"<html>".to_vec()),
            Err(ContentError::Invalid(
                IntegrityFailure::UnrecognizedSegment("3c 68 74 6d 6c 3e".into())
            ))
        );
        assert_eq!(
            check(Vec::new()),
            Err(ContentError::Invalid(
                IntegrityFailure::UnrecognizedSegment(String::new())
            ))
        );

        // 伪装 BMP 头包裹的 TS 应自动剥离前导字节；中途截断时仍报 Incomplete 以触发重试
        let mut valid_ts = ts_packets(5);
        for pkt in valid_ts.chunks_mut(188) {
            pkt[3] = 0x10;
        }
        let mut bmp = vec![0u8; 848];
        bmp[0] = b'B';
        bmp[1] = b'M';
        let mut wrapped = [bmp.as_slice(), &valid_ts].concat();
        assert_eq!(super::check(&mut wrapped, &Container::Standalone), Ok(()));
        assert_eq!(wrapped, valid_ts);

        let mut cut_wrapped = [bmp.as_slice(), &valid_ts[..4 * 188 + 50]].concat();
        assert_eq!(
            super::check(&mut cut_wrapped, &Container::Standalone),
            Err(ContentError::Incomplete)
        );
    }

    #[test]
    fn only_a_ts_program_table_is_reported_as_a_ts_init_section() {
        let check = |mut data: Vec<u8>| check(&mut data, &Container::Fmp4Init);
        assert_eq!(check(ts_packets(2)), Err(ContentError::TsInit));
        // 以 0x47 起头而不足两个包（如伪装成 GIF 的错误内容）：不是 fMP4，不当作 TS
        let gif = [&b"GIF89a"[..], &[0; 94]].concat();
        assert!(matches!(
            check(gif),
            Err(ContentError::Invalid(IntegrityFailure::NotFmp4(_)))
        ));
    }

    fn boxed(size: u32, kind: &[u8; 4], payload: usize) -> Vec<u8> {
        [&size.to_be_bytes()[..], kind, &vec![0; payload]].concat()
    }

    #[test]
    fn failed_decryption_is_incomplete_only_when_the_plaintext_is_truncated() {
        let fmp4 = Container::Fmp4 {
            trex: HashMap::new(),
        };
        let standalone = Container::Standalone;
        let unaligned = |whole: Vec<u8>| DecryptError::Unaligned { len: 1000, whole };
        let padding = |plain: Vec<u8>| DecryptError::Padding { plain };
        let unfinished_fmp4 = [boxed(16, b"moof", 8), boxed(40, b"mdat", 0)].concat();
        let unfinished_ts = ts_packets(3)[..400].to_vec();
        // 截在整块处与整块之内都是没写完
        for (plain, container) in [(unfinished_fmp4, &fmp4), (unfinished_ts, &standalone)] {
            assert_eq!(
                decrypt_failure(unaligned(plain.clone()), container),
                ContentError::Incomplete
            );
            assert_eq!(
                decrypt_failure(padding(plain), container),
                ContentError::Incomplete
            );
        }
        // 错误页面、不足一块、完整的 TS 后面跟着填充（多出了字节）
        let page = b"<html>not found</html>".to_vec();
        let padded_ts = [ts_packets(3), vec![4; 4]].concat();
        let invalid = ContentError::Invalid(IntegrityFailure::CipherLength(1000));
        assert_eq!(
            decrypt_failure(unaligned(page.clone()), &standalone),
            invalid
        );
        assert_eq!(decrypt_failure(unaligned(page.clone()), &fmp4), invalid);
        assert_eq!(decrypt_failure(unaligned(Vec::new()), &standalone), invalid);
        assert_eq!(decrypt_failure(unaligned(padded_ts), &standalone), invalid);
        // 填充不合法：key 不对解出的乱码、恰好在包的边界上结束的 TS
        let invalid = ContentError::Invalid(IntegrityFailure::Padding);
        assert_eq!(decrypt_failure(padding(page), &fmp4), invalid);
        assert_eq!(
            decrypt_failure(padding(ts_packets(3)), &standalone),
            invalid
        );
    }
}
