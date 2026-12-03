//! 只要一段（见 [`crate::Control::clip`]）：各输入从同一时刻起，开头之前的去掉。终点由 [`crate::write::Muxer`] 截。

use std::time::Duration;

use crate::group::{OpenTrack, layout_of, sources};
use crate::input::Input;
use crate::source::{Source, presented_us};
use crate::{Cancel, Clip, Container, Error, Origin, StreamKind, Streams, TrackSegments, init};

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

/// 一条轨开头的几个分片里，第一个能开始解码的视频帧离开头多久；没有这样的帧时为 None，这条轨没有视频时为 0。用于下载一段
/// 之前判断要不要再往前取。
pub fn first_keyframe(
    track: &TrackSegments,
    streams: Streams,
    container: Container,
) -> Result<Option<Duration>, Error> {
    init();
    let at = Origin::Track { group: 0, track: 0 };
    let input = match Input::open(track, at, &Cancel::never()) {
        Ok(input) => input,
        // 一个关键帧都没有时可能连流都探测不出
        Err(Error::OpenInput { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let opened = vec![OpenTrack::new(input, streams, container, at)?];
    let layout = layout_of(&opened, 1)?;
    let mut sources = sources(opened, &layout, &[]);
    let source = &mut sources[0];
    if !source.has_video() {
        return Ok(Some(Duration::ZERO));
    }
    while let Some((packet, mapping)) = source.read_next()? {
        if mapping.kind == StreamKind::Video {
            let first = source.first_us().expect("读到了包");
            let after = presented_us(&packet, mapping) - first;
            return Ok(Some(Duration::from_micros(
                u64::try_from(after).unwrap_or(0),
            )));
        }
    }
    Ok(None)
}

/// 微秒；大到无法表示的按最大值。
pub(crate) fn micros(time: Duration) -> i64 {
    i64::try_from(time.as_micros()).unwrap_or(i64::MAX)
}
