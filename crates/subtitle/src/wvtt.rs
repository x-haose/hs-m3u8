//! fMP4 里的 WebVTT 样本（ISO/IEC 14496-30 的 wvtt）：一个样本是这段时间里显示的各条 cue。

use crate::{Cue, Error};

/// 起止为 `start_us`、`end_us` 的样本 `data` 里的各条 cue。
pub fn wvtt(data: &[u8], start_us: i64, end_us: i64) -> Result<Vec<Cue>, Error> {
    let mut cues = Vec::new();
    for (_, cue) in boxes(data)?.into_iter().filter(|(kind, _)| kind == b"vttc") {
        let parts = boxes(cue)?;
        let text = |wanted: &[u8; 4]| -> Result<Option<String>, Error> {
            let found = parts.iter().find(|(kind, _)| kind == wanted);
            found
                .map(|(_, body)| std::str::from_utf8(body).map(str::to_owned))
                .transpose()
                .map_err(|_| Error::NotUtf8)
        };
        let payload = text(b"payl")?.unwrap_or_default().replace("\r\n", "\n");
        // 空行在 WebVTT 文件里结束一条 cue
        let lines: Vec<&str> = payload.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.is_empty() || end_us <= start_us {
            continue;
        }
        cues.push(Cue {
            start_us,
            end_us,
            id: text(b"iden")?.filter(|id| !id.is_empty() && !id.contains(['\n', '\r'])),
            settings: text(b"sttg")?
                .unwrap_or_default()
                .replace(['\n', '\r'], " "),
            text: lines.join("\n"),
        });
    }
    Ok(cues)
}

/// 一个 box 的类型与内容。
type Part<'a> = ([u8; 4], &'a [u8]);

/// 首尾相接的各 box。
fn boxes(mut data: &[u8]) -> Result<Vec<Part<'_>>, Error> {
    let mut found = Vec::new();
    while let Some((size, rest)) = data.split_first_chunk::<4>() {
        let size = u32::from_be_bytes(*size) as usize;
        let body = size.checked_sub(8).and_then(|len| rest.get(4..4 + len));
        let (Some(body), Some(kind)) = (body, rest.first_chunk()) else {
            return Err(Error::Wvtt);
        };
        found.push((*kind, body));
        data = &data[size..];
    }
    if data.is_empty() {
        Ok(found)
    } else {
        Err(Error::Wvtt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    #[test]
    fn samples_hold_the_cues_on_screen() {
        let cue = [
            boxed(b"iden", b"7"),
            boxed(b"sttg", b"line:0"),
            boxed(b"payl", b"a\n\nb"),
        ];
        let sample = [
            boxed(b"vttc", &cue.concat()),
            boxed(b"vttc", &boxed(b"payl", b"c")),
        ]
        .concat();
        let cues = wvtt(&sample, 1, 2).unwrap();
        let shown: Vec<_> = cues
            .iter()
            .map(|c| (c.id.as_deref(), &c.settings[..], &c.text[..]))
            .collect();
        assert_eq!(shown, [(Some("7"), "line:0", "a\nb"), (None, "", "c")]);
        assert_eq!(wvtt(&boxed(b"vtte", b""), 1, 2), Ok(vec![]));
        assert_eq!(wvtt(&sample[..20], 1, 2), Err(Error::Wvtt));
        assert_eq!(wvtt(b"abc", 1, 2), Err(Error::Wvtt));
    }
}
