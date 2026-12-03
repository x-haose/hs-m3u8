//! 只要一段（见 [`crate::Control::clip`]）：各输入从同一时刻起，开头之前的去掉。终点由 [`crate::write::Muxer`] 截。

use std::time::Duration;

use crate::source::Source;
use crate::{Clip, Error};

/// 终点不晚于起点时报 [`Error::EmptyClip`]。
pub(crate) fn check_clip(clip: Option<Clip>) -> Result<(), Error> {
    match clip {
        Some(Clip {
            start,
            end: Some(end),
        }) if end <= start => Err(Error::EmptyClip),
        _ => Ok(()),
    }
}

/// 各输入去掉起点之前的包，返回实际的起点离内容开头多久，微秒；`origins_us` 为内容开头在各输入时间线上的时刻。起点由有
/// 视频的输入定，没有时由第一个输入定（见 [`Source::seek`]）。
pub(crate) fn start(sources: &mut [Source], origins_us: &[i64], clip: Clip) -> Result<i64, Error> {
    let leading = sources.iter().position(Source::has_video).unwrap_or(0);
    let origin = origins_us[leading];
    let start = sources[leading]
        .seek(origin.saturating_add(micros(clip.start)))?
        .map_err(|end| Error::ClipBeyondEnd {
            duration: Duration::from_micros(u64::try_from(end - origin).unwrap_or(0)),
        })?
        - origin;
    for (source, origin) in sources.iter_mut().zip(origins_us) {
        source.start_from(origin.saturating_add(start));
    }
    Ok(start)
}

/// 微秒；大到无法表示的按最大值。
pub(crate) fn micros(time: Duration) -> i64 {
    i64::try_from(time.as_micros()).unwrap_or(i64::MAX)
}
