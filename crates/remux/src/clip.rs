//! 只要一段（见 [`crate::Control::clip`]）：各输入从同一时刻起，开头之前的去掉。终点由 [`crate::write::Muxer`] 截。

use std::time::Duration;

use crate::group::{OpenTrack, layout_of, sources};
use crate::input::Input;
use crate::source::{Source, presented_us};
use crate::{
    Cancel, Clip, Container, Error, Origin, StreamKind, Streams, TrackSegments, Unsupported, init,
};

/// 终点不晚于起点时报 [`Error::EmptyClip`]。
pub(crate) fn check_clip(clip: Option<Clip>) -> Result<(), Error> {
    match clip {
        Some(clip) if clip.is_empty() => Err(Error::EmptyClip),
        _ => Ok(()),
    }
}

/// 有视频的输入，没有时为第一个：由它定起点。
pub(crate) fn leading(sources: &[Source]) -> usize {
    sources.iter().position(Source::has_video).unwrap_or(0)
}

/// 各输入去掉起点之前的包，返回实际的起点离内容开头多久，微秒；`origins_us` 为内容开头在各输入时间线上的时刻。起点见
/// [`Source::seek`]，之前没有能开始解码的帧时为 `clip.start`。内容在 `clip.start` 之前就结束、后面
/// 也没有别的（`more`）时报 [`Error::ClipBeyondEnd`]。
pub(crate) fn start(
    sources: &mut [Source],
    origins_us: &[i64],
    clip: Clip,
    more: bool,
) -> Result<i64, Error> {
    let leading = leading(sources);
    let origin = origins_us[leading];
    let wanted = origin.saturating_add(micros(clip.start));
    let found = sources[leading].seek(wanted)?;
    if let Some(end) = found.ended_us
        && !more
    {
        return Err(Error::ClipBeyondEnd {
            duration: Duration::from_micros(u64::try_from(end - origin).unwrap_or(0)),
        });
    }
    let start = found.start_us.min(wanted) - origin;
    for (source, origin) in sources.iter_mut().zip(origins_us) {
        source.start_from(origin.saturating_add(start));
    }
    Ok(start)
}

/// 一条轨开头的几个分片里有能开始解码、不晚于 `start`（从分片开头算起，容许晚 0.1 秒）的视频帧，或这条轨没有视频。
/// 用于下载一段之前判断要不要再往前取。
pub fn decodable_at(
    track: &TrackSegments,
    streams: Streams,
    container: Container,
    start: Duration,
) -> Result<bool, Error> {
    init();
    let at = Origin::Track { group: 0, track: 0 };
    let opened = Input::open(track, at, &Cancel::never())
        .and_then(|input| OpenTrack::new(input, &streams, container, at));
    let opened = match opened {
        Ok(opened) => vec![opened],
        // 没有关键帧的分片多半也不带参数集，探测不出流或它的参数
        Err(Error::OpenInput { .. } | Error::Unsupported(Unsupported::ParamsUnknown { .. })) => {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let layout = layout_of(&opened, 1)?;
    let mut sources = sources(opened, &layout, &[]);
    let source = &mut sources[0];
    if !source.has_video() {
        return Ok(true);
    }
    while let Some((packet, mapping)) = source.read_next()? {
        if mapping.kind == StreamKind::Video {
            let first = source.first_us().expect("读到了包");
            let after = presented_us(&packet, mapping) - first;
            return Ok(after <= micros(start).saturating_add(TOLERANCE_US));
        }
    }
    Ok(false)
}

/// 晚于起点这么多以内的关键帧当作不晚于它，微秒：音频常比视频早几十毫秒开始，播放列表声明的时长也常取整，起点正好要在一个
/// 关键帧上时不该退回前一个。
pub(crate) const TOLERANCE_US: i64 = 100_000;

/// 微秒；大到无法表示的按最大值。
pub(crate) fn micros(time: Duration) -> i64 {
    i64::try_from(time.as_micros()).unwrap_or(i64::MAX)
}
