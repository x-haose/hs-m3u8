//! SRT（SubRip）字幕文件的解析，用于导入外部字幕文件。

use crate::Cue;
use crate::webvtt::{Error, WebVtt};

/// 解析一个 SRT 文件（可带 UTF-8 BOM，换行可为 CRLF、CR 或 LF）。
///
/// 按空行分块：首行可以是纯数字序号（忽略），随后须为 `<开始> --> <结束>` 时间行（支持 `,` 或 `.` 分隔毫秒，
/// 其余行作为正文；结尾后的可选定位参数忽略）。结束不晚于开始或格式损坏的块计入 [`WebVtt::skipped`]。
/// 非空文件里既没有合法 cue、也没有时间行标记 `-->` 时报 [`Error::NotSrt`]。
pub fn parse_srt(bytes: &[u8]) -> Result<WebVtt, Error> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::NotUtf8)?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if text.trim().is_empty() {
        return Ok(WebVtt {
            map: None,
            cues: Vec::new(),
            skipped: 0,
        });
    }
    if !text.contains("-->") {
        return Err(Error::NotSrt);
    }
    let mut parsed = WebVtt {
        map: None,
        cues: Vec::new(),
        skipped: 0,
    };
    let mut lines = text.split('\n').peekable();
    loop {
        while lines.next_if(|l| l.trim().is_empty()).is_some() {}
        let Some(first) = lines.next() else { break };
        let (id, timing) = if first.contains("-->") {
            (None, first)
        } else if first.trim().bytes().all(|b| b.is_ascii_digit()) {
            match lines.next_if(|l| l.contains("-->")) {
                Some(timing) => (Some(first.trim().to_owned()), timing),
                None => {
                    while lines.next_if(|l| !l.trim().is_empty()).is_some() {}
                    parsed.skipped += 1;
                    continue;
                }
            }
        } else {
            while lines.next_if(|l| !l.trim().is_empty()).is_some() {}
            parsed.skipped += 1;
            continue;
        };
        let mut payload = Vec::new();
        while let Some(line) = lines.next_if(|l| !l.trim().is_empty()) {
            payload.push(line);
        }
        match srt_timing(timing) {
            Some((start_us, end_us)) if end_us > start_us => parsed.cues.push(Cue {
                start_us,
                end_us,
                id,
                settings: String::new(),
                text: crate::escape_srt_markup(&payload.join("\n")),
            }),
            _ => parsed.skipped += 1,
        }
    }
    if parsed.cues.is_empty() && parsed.skipped > 0 {
        return Err(Error::NotSrt);
    }
    Ok(parsed)
}

/// `<开始> --> <结束>[ <其余>]`；写坏时为 None。
fn srt_timing(line: &str) -> Option<(i64, i64)> {
    let (start, rest) = srt_timestamp(line.trim_start())?;
    let rest = rest.trim_start_matches([' ', '\t']).strip_prefix("-->")?;
    let (end, rest) = srt_timestamp(rest.trim_start_matches([' ', '\t']))?;
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    Some((start, end))
}

/// `<时>:<分>:<秒>,<毫秒>`（兼容 `.` 分隔毫秒，时至少一位，分与秒两位且小于 60，毫秒三位）。
fn srt_timestamp(text: &str) -> Option<(i64, &str)> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let h_len = digits(text);
    if h_len == 0 {
        return None;
    }
    let (hours, rest) = text.split_at(h_len);
    let rest = rest.strip_prefix(':')?;
    if digits(rest) != 2 {
        return None;
    }
    let (minutes, rest) = rest.split_at(2);
    let rest = rest.strip_prefix(':')?;
    if digits(rest) != 2 {
        return None;
    }
    let (seconds, rest) = rest.split_at(2);
    let rest = rest.strip_prefix(',').or_else(|| rest.strip_prefix('.'))?;
    if digits(rest) != 3 {
        return None;
    }
    let (millis, rest) = rest.split_at(3);
    let (minutes, seconds): (i64, i64) = (minutes.parse().ok()?, seconds.parse().ok()?);
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let hours: i64 = hours.parse().ok()?;
    let millis: i64 = millis.parse().ok()?;
    let ms = hours
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60_000 + seconds * 1000 + millis)?;
    Some((ms.checked_mul(1000)?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_srt_with_bom_and_crlf() {
        let srt = "\u{FEFF}1\r\n00:00:01,250 --> 00:00:03,500\r\n<i>第一行</i>\r\n第二行\r\n\r\n\
                   2\r\n01:02:03.400 --> 01:02:05.000 X1:0\r\n末行\r\n";
        let parsed = parse_srt(srt.as_bytes()).unwrap();
        assert_eq!(parsed.map, None);
        assert_eq!(parsed.skipped, 0);
        assert_eq!(parsed.cues.len(), 2);
        assert_eq!(
            (parsed.cues[0].start_us, parsed.cues[0].end_us),
            (1_250_000, 3_500_000)
        );
        assert_eq!(parsed.cues[0].text, "<i>第一行</i>\n第二行");
        assert_eq!(
            (parsed.cues[1].start_us, parsed.cues[1].end_us),
            (3_723_400_000, 3_725_000_000)
        );
        assert_eq!(parsed.cues[1].text, "末行");
    }

    #[test]
    fn rejects_non_srt_and_counts_bad_blocks() {
        assert_eq!(parse_srt(b"not subtitles").unwrap_err(), Error::NotSrt);
        assert_eq!(parse_srt(b"\xff").unwrap_err(), Error::NotUtf8);
        assert!(parse_srt(b"  \n ").unwrap().cues.is_empty());

        let mixed = "1\n00:00:01,000 --> 00:00:02,000\nok\n\n\
                     bad\nblock\n\n\
                     2\n00:00:05,000 --> 00:00:05,000\nzero\n";
        let parsed = parse_srt(mixed.as_bytes()).unwrap();
        assert_eq!(parsed.cues.len(), 1);
        assert_eq!(parsed.cues[0].text, "ok");
        assert_eq!(parsed.skipped, 2);
    }

    #[test]
    fn escapes_literal_angle_brackets_and_ampersands_in_srt_text() {
        let srt = "1\n00:00:01,000 --> 00:00:03,000\n<b>Price < $10 & <3></b>\n";
        let parsed = parse_srt(srt.as_bytes()).unwrap();
        assert_eq!(
            crate::srt_text(&parsed.cues[0].text),
            "<b>Price < $10 & <3></b>"
        );
        assert_eq!(crate::plain_text(&parsed.cues[0].text), "Price < $10 & <3>");
    }
}
