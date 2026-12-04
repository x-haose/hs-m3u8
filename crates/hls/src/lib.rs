//! HLS 播放列表解析与规范化（RFC 8216），纯计算，不做网络与文件 IO。
//!
//! 输入播放列表文本和它的最终 URL（跟随重定向之后），输出规范化模型：
//! 每个分片带上已解析为绝对地址的 URI、已定值的 key 与 IV、init 段、字节范围与不连续段序号。
//!
//! 容忍格式上的不规范：BOM、CRLF、空白、属性名与枚举值的大小写、值不加引号、IV 不带 `0x`、
//! 小数形式的 TARGETDURATION、超出 TARGETDURATION 的分片时长、未知标签。
//! 影响语义的标签（KEY、MAP、BYTERANGE、STREAM-INF、MEDIA 等）写坏时报错并给出行号，不静默丢弃。

mod codecs;
mod key;
mod line;
mod master;
mod media;
mod select;

pub use codecs::{CodecKind, codec_family, is_image_subtitle};
pub use key::{RenditionKey, VariantKey};
pub use master::{MasterPlaylist, Rendition, RenditionKind, Resolution, Variant};
pub use media::{
    ByteRange, InitKey, InitSection, MediaPlaylist, PlaylistType, Segment, SegmentKey,
};
pub use select::{
    Preference, RenditionChoice, Renditions, SelectError, SelectedRendition, Selection,
    VariantChoice, VariantOrder, VariantPreference, renditions, select,
};
pub use url::Url;

use line::{LineKind, lines};

/// 解析结果：主播放列表或媒体播放列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playlist {
    Master(MasterPlaylist),
    Media(MediaPlaylist),
}

/// 解析失败：内容不是合法的播放列表、结尾截断，或用了不支持的特性。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Malformed(#[from] Malformed),
    /// 首行是 #EXTM3U，结尾截在多字节字符中间（多为服务器还没写完）：最后一行不完整，不解析。别的编码的完整内容，
    /// 唯一的非 ASCII 字符恰在结尾、又能当 UTF-8 多字节字符的开头时（如 Latin-1 的 `é`），也是这样，分不开
    #[error("播放列表在结尾的字符中间截断")]
    Truncated,
    #[error("第 {line} 行：{what}")]
    Unsupported { line: usize, what: Feature },
}

/// 媒体播放列表用到的、本库不支持的特性。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Feature {
    #[error("EXT-X-KEY：{0}")]
    Encryption(Encryption),
    /// EXT-X-I-FRAMES-ONLY：只有关键帧的播放列表，供快进时预览，不是正常播放的内容（主播放列表里
    /// EXT-X-I-FRAME-STREAM-INF 指向的那种）
    #[error("EXT-X-I-FRAMES-ONLY：只有关键帧的播放列表，不是正常播放的内容")]
    IFramesOnly,
    /// EXT-X-SKIP：增量更新，略去了前面的分片，要与之前拉到的完整播放列表合起来才完整；服务器只在地址里请求了
    /// `_HLS_skip` 时才这样给
    #[error(
        "EXT-X-SKIP：增量更新略去了前面的分片，去掉地址里的 _HLS_skip 参数即可拿到完整的播放列表"
    )]
    DeltaUpdate,
}

/// 内容不是合法的播放列表。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Malformed {
    /// 内容为空或只有空白（如服务器还没写完）
    #[error("播放列表为空")]
    Empty,
    #[error("不是 HLS 播放列表：第一行应为 #EXTM3U")]
    NotAPlaylist,
    /// 首行是 #EXTM3U，但不是 UTF-8 文本（RFC 8216 4.1 要求 UTF-8）；站点用了别的编码时须在解析前转码
    #[error("播放列表不是 UTF-8 文本")]
    NotUtf8,
    #[error("同时含有主播放列表（EXT-X-STREAM-INF）与媒体播放列表（EXTINF）的标签")]
    Mixed,
    #[error("第 {line} 行：{kind}")]
    Syntax { line: usize, kind: SyntaxError },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyntaxError {
    #[error("{tag} 缺少值")]
    MissingValue { tag: &'static str },
    /// 原因；不含属性原文
    #[error("属性列表无法解析：{0}")]
    Attributes(String),
    #[error("{tag} 缺少属性 {name}")]
    MissingAttribute {
        tag: &'static str,
        name: &'static str,
    },
    #[error("{what} 不是有效的数值：{value:?}")]
    Number { what: &'static str, value: String },
    #[error("IV 应为 16 字节的十六进制：{0:?}")]
    Iv(String),
    #[error("分辨率应为 <宽>x<高>：{0:?}")]
    Resolution(String),
    #[error("字节范围应为 <长度>[@<偏移>]：{0:?}")]
    ByteRange(String),
    #[error("字节范围省略了偏移，但上一个分片不是同一资源")]
    ByteRangeWithoutOffset,
    #[error("URI 行之前缺少 {expected}")]
    UriWithoutInfo { expected: &'static str },
    #[error("{tag} 之后缺少 URI 行")]
    InfoWithoutUri { tag: &'static str },
    /// 原因；不含地址原文（常带凭据或令牌）
    #[error("无法解析为 URL：{0}")]
    Url(String),
    #[error("EXT-X-MEDIA 的 TYPE 无法识别：{0:?}")]
    RenditionType(String),
    #[error("EXT-X-MEDIA-SEQUENCE / EXT-X-DISCONTINUITY-SEQUENCE 必须出现在第一个分片之前")]
    SequenceAfterSegments,
    #[error("媒体序号或不连续段序号超出 64 位整数范围")]
    SequenceOverflow,
}

/// 不支持的加密方式。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Encryption {
    #[error("SAMPLE-AES 加密")]
    SampleAes,
    #[error("DRM 加密（KEYFORMAT={keyformat}）")]
    Drm { keyformat: String },
    #[error("未知的加密方式 {0}")]
    Method(String),
}

/// 解析拉到的播放列表内容，须为 UTF-8（RFC 8216 4.1）。不是 UTF-8 时先看首行：不是 `#EXTM3U`（如媒体文件、
/// 图片）报 [`Malformed::NotAPlaylist`] 或 [`Malformed::Empty`]；是的话，只有结尾的字符不完整时报
/// [`Error::Truncated`]，否则报 [`Malformed::NotUtf8`]。带 UTF-16 BOM 的按 UTF-16 看首行。其余同 [`parse`]。
pub fn parse_bytes(body: &[u8], url: &Url) -> Result<Playlist, Error> {
    let e = match std::str::from_utf8(body) {
        Ok(text) => return parse(text, url),
        Err(e) => e,
    };
    if e.error_len().is_none() {
        // 出错的只有结尾那个字符：第一段即之前的全部
        check_header(body.utf8_chunks().next().map_or("", |chunk| chunk.valid()))?;
        return Err(Error::Truncated);
    }
    check_header(
        &decode_utf16(body).unwrap_or_else(|| String::from_utf8_lossy(body).into_owned()),
    )?;
    Err(Malformed::NotUtf8.into())
}

/// 以 UTF-16 BOM 开头的内容按 UTF-16 解码（不成对的代理项换成 U+FFFD）；没有这个 BOM 时为 None。
/// 简化：只认 UTF-16 的 BOM，UTF-32 的内容报 NotAPlaylist（UTF-32LE 的 BOM 以 UTF-16LE 的开头，按 UTF-16 解出的
/// 首行不对）；遇到 UTF-32 的站点时再认它的 BOM。
fn decode_utf16(body: &[u8]) -> Option<String> {
    let from_bytes = match body {
        [0xFE, 0xFF, ..] => u16::from_be_bytes,
        [0xFF, 0xFE, ..] => u16::from_le_bytes,
        _ => return None,
    };
    let units = body.as_chunks().0.iter().map(|&pair| from_bytes(pair));
    Some(
        char::decode_utf16(units)
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

/// 解析播放列表。`url` 为该播放列表的最终 URL（跟随重定向之后），所有相对 URI 按它解析。
pub fn parse(text: &str, url: &Url) -> Result<Playlist, Error> {
    check_header(text)?;
    let mut has_stream_inf = false;
    let mut has_extinf = false;
    for line in lines(text).skip(1) {
        if let LineKind::Tag { name, .. } = &line.kind {
            has_stream_inf |= name == "EXT-X-STREAM-INF";
            has_extinf |= name == "EXTINF";
        }
    }
    match (has_stream_inf, has_extinf) {
        (true, true) => Err(Malformed::Mixed.into()),
        (true, false) => Ok(Playlist::Master(master::parse(text, url)?)),
        (false, _) => media::parse(text, url).map(Playlist::Media),
    }
}

/// 内容不为空，且首行是 `#EXTM3U`。
fn check_header(text: &str) -> Result<(), Malformed> {
    if text.trim_start_matches('\u{FEFF}').trim().is_empty() {
        return Err(Malformed::Empty);
    }
    match lines(text).next() {
        Some(first) if matches!(&first.kind, LineKind::Tag { name, .. } if name == "EXTM3U") => {
            Ok(())
        }
        _ => Err(Malformed::NotAPlaylist),
    }
}

/// 把 `uri` 按 `base` 解析为绝对 URL。
fn resolve(base: &Url, uri: &str) -> Result<Url, SyntaxError> {
    base.join(uri).map_err(|e| SyntaxError::Url(e.to_string()))
}

/// 十进制非负整数。
fn parse_u64(what: &'static str, value: &str) -> Result<u64, SyntaxError> {
    value.trim().parse().map_err(|_| SyntaxError::Number {
        what,
        value: value.to_owned(),
    })
}

/// 十进制非负秒数（整数或小数）换成微秒，第 7 位小数起四舍五入。
fn parse_seconds_us(what: &'static str, value: &str) -> Result<u64, SyntaxError> {
    let bad = || SyntaxError::Number {
        what,
        value: value.to_owned(),
    };
    let value = value.trim();
    let (int, frac) = value.split_once('.').unwrap_or((value, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let int: u64 = if int.is_empty() {
        0
    } else {
        int.parse().map_err(|_| bad())?
    };
    let mut micros = 0u64;
    for (i, digit) in frac.bytes().take(6).enumerate() {
        micros += u64::from(digit - b'0') * 10u64.pow(5 - i as u32);
    }
    if frac.as_bytes().get(6).is_some_and(|&d| d >= b'5') {
        micros += 1;
    }
    int.checked_mul(1_000_000)
        .and_then(|us| us.checked_add(micros))
        .ok_or_else(bad)
}
