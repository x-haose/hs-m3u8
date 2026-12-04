//! 字幕分片一律存成 WebVTT：fMP4 里的 wvtt、stpp 与 TTML 文件在落盘之前换过来，之后的对齐、合并、本地 HLS 只认一种格式。

use hs_m3u8_hls::Segment;
use hs_m3u8_remux::text_samples;
use hs_m3u8_subtitle::{self as subtitle, Cue, parse, ttml, wvtt};

use crate::IntegrityFailure;
use crate::verify::ContentError;

/// 把校验过结构的字幕分片 `data` 换成 WebVTT；`init` 为所用的 init 段（fMP4 的有），`segment` 为它
/// 在清单里的那一项。
pub(crate) fn to_webvtt(
    data: Vec<u8>,
    init: Option<&[u8]>,
    segment: &Segment,
) -> Result<Vec<u8>, ContentError> {
    let invalid = |e| ContentError::Invalid(IntegrityFailure::NotWebVtt(e));
    let data = match init {
        Some(init) => {
            let cues = fmp4_cues(init, &data)?;
            subtitle::webvtt(&cues).into_bytes()
        }
        None => match xml(&data) {
            Some(text) => {
                let mut cues = ttml(text).map_err(invalid)?;
                // 没写何时结束的到这个分片的结尾
                let end_us = i64::try_from(segment.duration_us).unwrap_or(i64::MAX - 1);
                for cue in cues.iter_mut().filter(|c| c.end_us == i64::MAX) {
                    cue.end_us = end_us;
                }
                cues.retain(|c| c.end_us > c.start_us);
                subtitle::webvtt(&cues).into_bytes()
            }
            None => data,
        },
    };
    let offset_us = segment.local_offset_us;
    let parsed = parse(&data).map_err(invalid)?;
    if offset_us == 0 || parsed.map.is_some() {
        return Ok(data);
    }
    // 本地 0 即媒体时间线上的 offset_us：写在头部，同 HLS 的分段 WebVTT
    let ticks = offset_us.unsigned_abs() / 100 * 9;
    let (mpegts, local_us) = if offset_us > 0 {
        (ticks, 0)
    } else {
        (0, -offset_us)
    };
    let map = subtitle::timestamp_map(mpegts, local_us);
    let end = data.iter().position(|b| matches!(b, b'\n' | b'\r'));
    let (signature, rest) = data.split_at(end.unwrap_or(data.len()));
    Ok([signature, b"\n", map.as_bytes(), rest].concat())
}

/// 是 XML 的文本（TTML）时为它。
fn xml(data: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(data).ok()?;
    let text = text.trim_start_matches('\u{FEFF}').trim_start();
    text.starts_with('<').then_some(text)
}

/// fMP4 分片里的 cue：样本是 XML 的为 stpp（其中的时刻就在媒体时间线上），其余为 wvtt。wvtt 里跨几个样本的一条 cue 在各样本
/// 里各有一份，接成一条。
fn fmp4_cues(init: &[u8], segment: &[u8]) -> Result<Vec<Cue>, ContentError> {
    let invalid = |e| ContentError::Invalid(IntegrityFailure::NotWebVtt(e));
    let samples = text_samples(init, segment).map_err(|p| ContentError::of_fmp4(p, segment))?;
    let mut cues: Vec<Cue> = Vec::new();
    for sample in samples {
        let (start_us, end_us) = (sample.start_us, sample.end_us);
        let found = match xml(sample.data) {
            Some(text) => ttml(text).map(|mut found| {
                // 只在样本显示的这段时间里有效
                for cue in &mut found {
                    cue.start_us = cue.start_us.max(start_us);
                    cue.end_us = cue.end_us.min(end_us);
                }
                found.retain(|c| c.end_us > c.start_us);
                found
            }),
            None => wvtt(sample.data, start_us, end_us),
        };
        cues.extend(found.map_err(invalid)?);
    }
    subtitle::dedup(&mut cues);
    Ok(cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    fn full(kind: &[u8; 4], fields: &[u32]) -> Vec<u8> {
        let body: Vec<u8> = fields.iter().flat_map(|f| f.to_be_bytes()).collect();
        boxed(kind, &body)
    }

    /// 时间基为毫秒的字幕轨。
    fn init() -> Vec<u8> {
        let mdia = boxed(b"mdia", &full(b"mdhd", &[0, 0, 0, 1000, 0]));
        let trak = boxed(b"trak", &[full(b"tkhd", &[0, 0, 0, 1]), mdia].concat());
        let mvex = boxed(b"mvex", &full(b"trex", &[0, 1, 1, 0, 0, 0]));
        boxed(b"moov", &[trak, mvex].concat())
    }

    /// 从 `start_ms` 起的各样本：时长（毫秒）与内容。
    fn segment(start_ms: u32, samples: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let moof = |offset: u32| {
            let mut trun = vec![0x301, samples.len() as u32, offset];
            for (duration, data) in samples {
                trun.extend([*duration, data.len() as u32]);
            }
            let traf = [
                full(b"tfhd", &[0x02_0000, 1]),
                full(b"tfdt", &[0, start_ms]),
                full(b"trun", &trun),
            ];
            boxed(b"moof", &boxed(b"traf", &traf.concat()))
        };
        let data: Vec<u8> = samples.iter().flat_map(|(_, data)| data.clone()).collect();
        let offset = moof(0).len() as u32 + 8;
        [moof(offset), boxed(b"mdat", &data)].concat()
    }

    /// 10 秒的字幕分片。
    fn listed(local_offset_us: i64) -> Segment {
        Segment {
            sequence: 0,
            uri: hs_m3u8_hls::Url::parse("https://example.com/s").unwrap(),
            duration_us: 10_000_000,
            byte_range: None,
            discontinuity: 0,
            key: None,
            init: None,
            gap: false,
            local_offset_us,
        }
    }

    fn converted(data: Vec<u8>, init: Option<&[u8]>, offset_us: i64) -> String {
        String::from_utf8(to_webvtt(data, init, &listed(offset_us)).unwrap()).unwrap()
    }

    /// 跨样本的 cue 接成一条；空的样本没有 cue。
    #[test]
    fn webvtt_samples_become_cues() {
        let cue = boxed(b"vttc", &boxed(b"payl", b"a"));
        let samples = [(500, cue.clone()), (1000, cue), (500, boxed(b"vtte", b""))];
        assert_eq!(
            converted(segment(2000, &samples), Some(&init()), 0),
            "WEBVTT\n\n00:00:02.000 --> 00:00:03.500\na\n\n"
        );
    }

    #[test]
    fn ttml_becomes_webvtt_in_samples_and_files() {
        let ttml = b"<tt><body><p begin=\"2s\" end=\"3s\">a</p></body></tt>".to_vec();
        let expected = "WEBVTT\n\n00:00:02.000 --> 00:00:03.000\na\n\n";
        let fmp4 = segment(2000, &[(2000, ttml.clone())]);
        assert_eq!(converted(fmp4, Some(&init()), 0), expected);
        assert_eq!(converted(ttml, None, 0), expected);
        // 没写时间的：样本里的为样本显示的时间，文件里的到分片结尾
        let untimed = b"<tt><body><p>a</p></body></tt>".to_vec();
        let fmp4 = segment(2000, &[(1000, untimed.clone())]);
        assert_eq!(converted(fmp4, Some(&init()), 0), expected);
        assert!(converted(untimed, None, 0).contains("00:00:00.000 --> 00:00:10.000"));
    }

    /// 时刻 0 在媒体时间线上的位置写进头部；来源自己写了的不动。
    #[test]
    fn offsets_are_written_as_a_timestamp_map() {
        let text = "WEBVTT - x\r\n\r\n00:01.000 --> 00:02.000\r\na\r\n";
        let mapped = |offset| converted(text.into(), None, offset);
        assert!(mapped(0) == text);
        let later = "WEBVTT - x\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:900000\r\n\r\n";
        assert!(mapped(10_000_000).starts_with(later));
        let earlier = "WEBVTT - x\nX-TIMESTAMP-MAP=LOCAL:00:00:10.000,MPEGTS:0\r\n";
        assert!(mapped(-10_000_000).starts_with(earlier));
        let own = mapped(10_000_000);
        assert_eq!(converted(own.clone().into(), None, 5), own);
    }

    #[test]
    fn other_content_is_rejected() {
        let failed =
            |data: &[u8], init: Option<&[u8]>| to_webvtt(data.to_vec(), init, &listed(0)).is_err();
        assert!(failed(b"<html>not found</html>", None));
        assert!(failed(b"not found", None));
        assert!(failed(&segment(0, &[(1, b"abc".to_vec())]), Some(&init())));
    }
}
