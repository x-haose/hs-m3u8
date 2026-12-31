//! HLS 的合并：核对各不连续段组，逐组打开各轨、按全组共用的偏移平移、交错写出。

use std::path::Path;

use crate::chain::ffmpeg_path;
use crate::clip::{self, check_clip};
use crate::compare::Desc;
use crate::ffi::Rescale;
use crate::files::{ExternalInputs, open_external_audio, start_external};
use crate::group::{add_unused, layout_of, open_group, primed, references_of};
use crate::source::{Source, presented_us};
use crate::subtitles::{self, GroupClip, Lane};
use crate::timing::{MICROS, group_offset, wrap_shifts_us};
use crate::write::Muxer;
use crate::{
    Cancel, Container, Control, DiscontinuityGroup, Error, Label, Merged, Origin, Streams,
    SubtitleCues, SubtitleMode, Track, TrackSegments, Unsupported, WriteProgress, init, sync,
};

/// 把各不连续段组的分片复制进 `output`（`container` 的格式，MP4 时 moov 前置），写完回读核对每路流的包数并落盘。失败
/// 或取消时 `output` 上可能留有写了一半的文件，由调用方删除；已存在的 `output` 会被替换。`tracks[i]` 为第 i 条轨贡献的流
/// 与它的标注。输出流的顺序：各音视频轨的流按轨号依次排开，其后是各字幕轨（封进输出时）。
///
/// 字幕轨（[`Streams::Subtitles`]）不经 FFmpeg 读，不参与组间的偏移；一组里可以没有字幕分片。各组的字幕按
/// X-TIMESTAMP-MAP 对齐到这一组的画面（RFC 8216 3.5：cue 的媒体时刻为 MPEGTS + (cue − LOCAL)，没有映射时本地 0 即媒体
/// 0，33 位回绕按本组起点展开），开始早于本组起点的从起点开始，起止换到 1 毫秒；跨分片重复的 cue 只留一条。未裁切时结束
/// 晚于本组画面的 cue 保持原长，丢掉的计入 [`crate::StreamReport::discarded_cues`] 与 [`SubtitleCues::discarded_cues`]。
/// `subtitles` 定字幕怎样进输出。
pub fn remux(
    tracks: &[Track],
    groups: &[DiscontinuityGroup],
    output: &Path,
    container: Container,
    subtitles: SubtitleMode,
    control: &Control,
) -> Result<Merged, Error> {
    remux_with_external(
        tracks,
        groups,
        ExternalInputs::default(),
        output,
        container,
        subtitles,
        control,
    )
}

/// 同 [`remux`]，另支持导入本地外部音轨与外部文本字幕（与主视频共用同一裁切起点同步裁切，外部音轨排在 HLS 音视频轨之后，
/// 外部字幕排在 HLS 字幕轨之后）。
pub fn remux_with_external(
    tracks: &[Track],
    groups: &[DiscontinuityGroup],
    external: ExternalInputs<'_>,
    output: &Path,
    container: Container,
    subtitles: SubtitleMode,
    control: &Control,
) -> Result<Merged, Error> {
    init();
    check_clip(control.clip)?;
    let streams: Vec<Streams> = tracks.iter().map(|t| t.streams.clone()).collect();
    let groups: Vec<Numbered<'_>> = groups.iter().enumerate().collect();
    validate(&streams, &groups)?;
    let Some(path) = ffmpeg_path(output) else {
        return Err(Error::NonUtf8Path(output.to_path_buf()));
    };
    let merged = write_groups(
        tracks, &groups, external, path, container, subtitles, control,
    )?;
    sync(output)?;
    Ok(merged)
}

/// 核对能否合并进一个 `container` 格式的文件，不写输出，用于下载完全部分片之前尽早发现放不进的内容：各轨只给开头的
/// 分片。打开各组各音视频轨的输入、读到每路流的第一个包，核对编码受支持，视频不来自两条轨，各组的流种类、编码参数与
/// 解码配置与第 0 组相同，给出的分片有时间戳（打包音频与别的轨同组时），E-AC-3 的帧结构（MP4）。字幕轨不核对。
///
/// 只靠开头的分片判断不了的不报，留给合并：FFmpeg 打不开（如只有一两帧的 MP3）或探测不出参数（如开头没有这路流的包）
/// 的组跳过，第 0 组这样时其余各组只核对自身（编码、E-AC-3 的帧结构等），不与第 0 组比较；开头的分片里没有关键帧的组
/// 不核对逐帧的参数，流种类、编码参数与解码配置照样比较。通过不保证合并成功：组内中途的变化、后面的分片缺时间戳、
/// 时间戳不递增等要读到才知道。
///
/// `groups` 的各项为报错时用的组号（合并时这一组的下标）与这一组，按合并的顺序，第一项为第 0 组：可以只核对其中几组，
/// 如直播录制中拿第 0 组与新录到的一组核对。
pub fn check(
    streams: &[Streams],
    groups: &[(usize, &DiscontinuityGroup)],
    container: Container,
) -> Result<(), Error> {
    init();
    validate(streams, groups)?;
    let cancel = Cancel::never();
    let tracks = streams.len();
    // 第 0 组的流布局；它开头的分片预读判断不了（如没有关键帧）时逐包参照留空，流布局与参数照样拿来比较
    let first = match judgeable(open_group(streams, groups[0], None, container, &cancel))? {
        Some(first) => {
            let layout = layout_of(&first, tracks)?;
            let outputs = layout.iter().map(Vec::len).sum();
            let references = match judgeable(primed(first, &layout, &[]))? {
                Some(sources) => references_of(&sources, outputs),
                None => vec![None; outputs],
            };
            Some((layout, references))
        }
        None => None,
    };
    for &numbered in &groups[1..] {
        let layout = first.as_ref().map(|(layout, _)| layout.as_slice());
        judgeable(
            open_group(streams, numbered, layout, container, &cancel).and_then(
                |opened| match &first {
                    Some((layout, references)) => primed(opened, layout, references),
                    None => {
                        let own = layout_of(&opened, tracks)?;
                        primed(opened, &own, &[])
                    }
                },
            ),
        )?;
    }
    Ok(())
}

/// 将各不连续段组按「能否合并进同一 `container` 文件」划分为互容等价类（每个等价类为原组下标列表）。
///
/// 仅当跨组参数/布局/配置不同（`ParamsChanged` / `LayoutChanged` / `ConfigChanged`）时分入新类；
/// 若某组自身编码不被目标容器支持或存在其他不可恢复错误，照常返回该错误，绝不掩盖容器不支持的编码问题。
pub fn compatible_group_classes(
    streams: &[Streams],
    groups: &[(usize, &DiscontinuityGroup)],
    container: Container,
) -> Result<Vec<Vec<usize>>, Error> {
    init();
    validate(streams, groups)?;
    let cancel = Cancel::never();
    let tracks = streams.len();
    type ClassRef = (Vec<Vec<Desc>>, Vec<Option<crate::inband::Inband>>);
    let mut classes: Vec<(Option<ClassRef>, Vec<usize>)> = Vec::new();

    for (pos, &numbered) in groups.iter().enumerate() {
        let mut matched_class = None;
        for (class_idx, (class_ref, _)) in classes.iter().enumerate() {
            let Some((layout, references)) = class_ref.as_ref() else {
                continue;
            };
            let res = judgeable(
                open_group(
                    streams,
                    numbered,
                    Some(layout.as_slice()),
                    container,
                    &cancel,
                )
                .and_then(|opened| primed(opened, layout, references)),
            );
            match res {
                Ok(_) => {
                    matched_class = Some(class_idx);
                    break;
                }
                Err(Error::Unsupported(
                    Unsupported::ParamsChanged { .. }
                    | Unsupported::LayoutChanged { .. }
                    | Unsupported::ConfigChanged { .. },
                )) => continue,
                Err(err) => return Err(err),
            }
        }
        if let Some(class_idx) = matched_class {
            classes[class_idx].1.push(pos);
            continue;
        }
        let opened = judgeable(open_group(streams, numbered, None, container, &cancel))?;
        let class_ref = match opened {
            Some(first) => {
                let layout = layout_of(&first, tracks)?;
                let outputs = layout.iter().map(Vec::len).sum();
                let references = match judgeable(primed(first, &layout, &[]))? {
                    Some(sources) => references_of(&sources, outputs),
                    None => vec![None; outputs],
                };
                Some((layout, references))
            }
            None => None,
        };
        classes.push((class_ref, vec![pos]));
    }
    Ok(classes.into_iter().map(|(_, indices)| indices).collect())
}

/// 一个不连续段组与报错时用的组号。
pub(crate) type Numbered<'a> = (usize, &'a DiscontinuityGroup);

/// 只给开头的分片时判断不了的结果当作没有结果（见 [`check`]）：合并时有整组的数据，同样的问题照常报出。
fn judgeable<T>(result: Result<T, Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(
            Error::OpenInput { .. }
            | Error::Unsupported(Unsupported::ParamsUnknown { .. } | Unsupported::NoKeyframe { .. }),
        ) => Ok(None),
        Err(e) => Err(e),
    }
}

/// 合并 HLS 的各组（及可选的本地外部音轨与外部字幕）写到 `path`，写完回读核对每路流的包数。
fn write_groups(
    tracks: &[Track],
    groups: &[Numbered<'_>],
    external: ExternalInputs<'_>,
    path: &str,
    container: Container,
    mode: SubtitleMode,
    control: &Control,
) -> Result<Merged, Error> {
    let external_audio = external.audio;
    let external_subtitles = external.subtitles;
    let cancel = &control.cancel;
    let embed_subtitles = mode == SubtitleMode::Embed;
    let read_subtitles = mode != SubtitleMode::Omit;
    let streams: Vec<Streams> = tracks.iter().map(|t| t.streams.clone()).collect();
    let hls_first = open_group(&streams, groups[0], None, container, cancel)?;
    let mut ext_first = Vec::with_capacity(external_audio.len());
    for (idx, ext) in external_audio.iter().enumerate() {
        let (opened, _) = open_external_audio(ext, container, idx, cancel)?;
        ext_first.push(opened);
    }
    let hls_layout = layout_of(&hls_first, tracks.len())?;
    let total_media_tracks = tracks.len() + external_audio.len();
    let mut combined_first = Vec::with_capacity(hls_first.len() + ext_first.len());
    combined_first.extend(hls_first);
    combined_first.extend(ext_first);
    let mut combined_layout = hls_layout.clone();
    for ext_open in &combined_first[combined_first.len() - external_audio.len()..] {
        combined_layout.push(ext_open.selected.iter().map(|s| s.desc.clone()).collect());
    }
    let mut unused = Vec::new();
    add_unused(&mut unused, &combined_first);
    let mut labels: Vec<&Label> = tracks.iter().map(|t| &t.label).collect();
    labels.extend(external_audio.iter().map(|e| &e.label));
    let subtitle_tracks: Vec<usize> = (0..tracks.len())
        .filter(|&t| read_subtitles && streams[t] == Streams::Subtitles)
        .collect();
    let mut subtitle_labels: Vec<Label> = if embed_subtitles {
        subtitle_tracks
            .iter()
            .map(|&t| tracks[t].label.clone())
            .chain(external_subtitles.iter().map(|s| s.label.clone()))
            .collect()
    } else {
        Vec::new()
    };
    let codec = subtitles::Codec::of(container);
    let mut muxer = Muxer::open(
        path,
        container,
        cancel,
        &combined_first,
        &combined_layout,
        Some(&labels),
        &subtitle_labels,
    )?;
    subtitle_labels.clear();
    let media_outputs: usize = combined_layout.iter().map(Vec::len).sum();
    let hls_lane_count = subtitle_tracks.len();
    let mut lanes: Vec<Lane> = subtitle_tracks
        .iter()
        .enumerate()
        .map(|(n, &track)| Lane::new(track, embed_subtitles.then_some((media_outputs + n, codec))))
        .collect();
    if read_subtitles {
        for (i, _) in external_subtitles.iter().enumerate() {
            let n = hls_lane_count + i;
            lanes.push(Lane::external(
                Origin::Input(external_audio.len() + i),
                embed_subtitles.then_some((media_outputs + n, codec)),
            ));
        }
    }

    let split_at = combined_first.len() - external_audio.len();
    let ext_opened = combined_first.split_off(split_at);
    let mut sources = primed(combined_first, &hls_layout, &[])?;
    let hls_media_outputs: usize = hls_layout.iter().map(Vec::len).sum();
    let references = references_of(&sources, hls_media_outputs);

    // 打开外部音频源并按各自时间线归零
    let mut ext_sources = Vec::with_capacity(ext_opened.len());
    let mut out_offset = hls_media_outputs;
    for (opened, descs) in ext_opened
        .into_iter()
        .zip(&combined_layout[tracks.len()..total_media_tracks])
    {
        let mut src = crate::group::source_with_offset(opened, out_offset, &[]);
        start_external(&mut src)?;
        out_offset += descs.len();
        ext_sources.push(src);
    }

    let mut clip_start_us: i64 = 0;
    if let Some(clip) = control.clip {
        let wraps = wrap_shifts_us(&sources);
        let leading = clip::leading(&sources);
        let empty = || Error::EmptyGroup { group: groups[0].0 };
        let origin_us = sources[leading].first_us().ok_or_else(empty)? + wraps[leading];
        let origins: Vec<i64> = wraps.iter().map(|wrap| origin_us - wrap).collect();
        clip::start(&mut sources, &origins, clip, groups.len() > 1)?;
        for source in &mut sources {
            source.prime()?;
        }
        let start_us = earliest_us(&sources, &wraps).ok_or_else(empty)?;
        clip_start_us = start_us - origin_us;
        muxer.clip(clip, clip_start_us);
        // 外部音频按主视频在源时间线上的实际裁切起点同步裁切
        let ext_start_us = external.timeline_offset_us.saturating_add(clip_start_us);
        if ext_start_us > 0 {
            let ext_clip = crate::Clip {
                start: std::time::Duration::from_micros(u64::try_from(ext_start_us).unwrap_or(0)),
                end: clip.end.map(|e| {
                    let end_us = external
                        .timeline_offset_us
                        .saturating_add(crate::clip::micros(e));
                    std::time::Duration::from_micros(u64::try_from(end_us).unwrap_or(0))
                }),
            };
            for ext_src in &mut ext_sources {
                let ext_origin = -ext_src.offset_us;
                clip::start(
                    std::slice::from_mut(ext_src),
                    &[ext_origin],
                    ext_clip,
                    false,
                )?;
                ext_src.offset_us -= ext_start_us;
            }
        }
    }

    if read_subtitles {
        let ext_start_us = external.timeline_offset_us.saturating_add(clip_start_us);
        let ext_end_us = control.clip.and_then(|c| c.end).map_or(i64::MAX, |e| {
            external
                .timeline_offset_us
                .saturating_add(crate::clip::micros(e))
        });
        for (i, ext_sub) in external_subtitles.iter().enumerate() {
            lanes[hls_lane_count + i].load_external(ext_sub, ext_start_us, ext_end_us)?;
        }
    }

    let (group, tracks0) = groups[0];
    let last_group = groups.len() == 1;
    let mut group_ctx = GroupWriteCtx {
        muxer: &mut muxer,
        ext_sources: &mut ext_sources,
        lanes: &mut lanes,
        hls_media_outputs,
        hls_lane_count,
        timeline_offset_us: external.timeline_offset_us,
        clip_start_us,
        progress: &control.progress,
    };
    group_ctx.write(group, sources, last_group, &tracks0.tracks)?;
    for (idx, &numbered) in groups[1..].iter().enumerate() {
        let opened = open_group(&streams, numbered, Some(&hls_layout), container, cancel)?;
        add_unused(&mut unused, &opened);
        let sources = primed(opened, &hls_layout, &references)?;
        let is_last = idx + 2 == groups.len();
        group_ctx.write(numbered.0, sources, is_last, &numbered.1.tracks)?;
    }
    for lane in &lanes {
        if let Some((output, _)) = lane.output {
            muxer.set_discarded_cues(output, lane.aligned_discarded + lane.packet_discarded);
        }
    }
    check_written(&muxer, &combined_layout, groups[0].0)?;
    let end_us = muxer.clip_end_us();
    let report = muxer.finish_verified(path, cancel, unused)?;
    Ok(Merged {
        report,
        subtitles: lanes
            .into_iter()
            .map(|lane| SubtitleCues {
                discarded_cues: lane.aligned_discarded,
                cues: lane.into_cues(end_us),
            })
            .collect(),
    })
}

/// 逐组写出时的共享上下文。
struct GroupWriteCtx<'a> {
    muxer: &'a mut Muxer,
    ext_sources: &'a mut Vec<Source>,
    lanes: &'a mut [Lane],
    hls_media_outputs: usize,
    hls_lane_count: usize,
    timeline_offset_us: i64,
    clip_start_us: i64,
    progress: &'a WriteProgress,
}

impl GroupWriteCtx<'_> {
    /// 写出一组（各输入已读到每路流的第一个包）：各输入按回绕对齐（见 [`wrap_shifts_us`]），再按全组共用的偏移平移时间戳，
    /// 字幕轨按同一偏移对齐（见 [`Lane::load_group`]），按 DTS 交错写出，写出前核对时间戳没有往前跳（见
    /// [`Source::check_jump`]）。跨组外部音频与外部字幕同步按时钟交错写出，且不干扰后续 HLS 组的偏移。
    fn write(
        &mut self,
        group: usize,
        mut sources: Vec<Source>,
        is_last_group: bool,
        tracks: &[TrackSegments],
    ) -> Result<(), Error> {
        let wraps = wrap_shifts_us(&sources);
        let (offset_us, reference_us) =
            offset_of(self.muxer, group, &sources, &wraps, self.hls_media_outputs)?;
        for (source, wrap_us) in sources.iter_mut().zip(wraps) {
            source.offset_us = wrap_us + offset_us;
        }
        let group_clip = if self.muxer.clips_start(group) {
            GroupClip {
                active: true,
                timeline_offset_us: self.timeline_offset_us,
                in_group_start_us: self.clip_start_us,
            }
        } else {
            GroupClip::default()
        };
        for lane in self.lanes[..self.hls_lane_count].iter_mut() {
            lane.load_group(
                group,
                &tracks[lane.track],
                reference_us,
                offset_us,
                group_clip,
            )?;
        }
        let hls_count = sources.len();
        let mut all_sources = sources;
        all_sources.append(self.ext_sources);
        // 全组已写出的最大 DTS，输出时间线上的微秒
        let mut clock_us: Option<i64> = None;
        // 各轨已报为写完的文件数（见 [`WriteProgress`]）
        let mut written = vec![0u64; tracks.len()];
        let progress = self.progress;
        self.muxer.interleave_bounded(
            &mut all_sources,
            if is_last_group { None } else { Some(hls_count) },
            self.lanes,
            self.hls_lane_count,
            |source, packet, mapping, dts_us| {
                if matches!(source.at, Origin::Track { .. }) {
                    source.check_jump(packet, mapping, dts_us, clock_us)?;
                    if let Some(segment) = source.segment() {
                        let track = source.at.index();
                        let done = u64::from(tracks[track].init.is_some()) + segment as u64;
                        progress.add(done.saturating_sub(written[track]));
                        written[track] = written[track].max(done);
                    }
                    clock_us = Some(clock_us.map_or(dts_us, |clock| clock.max(dts_us)));
                }
                Ok(())
            },
        )?;
        *self.ext_sources = all_sources.split_off(hls_count);
        for (track, done) in tracks.iter().zip(written) {
            let files = track.segments.len() as u64 + u64::from(track.init.is_some());
            progress.add(files - done);
        }
        Ok(())
    }
}

/// 本组的时间偏移（见 [`group_offset`]）与全组最早的 PTS（输入时间线、已按回绕对齐，微秒），由各输出流本组的首个 DTS
/// 与全组最早的 PTS（各输入加上回绕对齐的量
/// `wraps_us` 之后的输入时间线，微秒，取自各输入已读出的包；队列内同一路流按解码顺序排列）算出。组间余量为最粗的
/// 输出时间基的一个 tick（向上取整到微秒）：换到输出时间基时的舍入不超过半个 tick，因此下一组的首个 DTS 一定大于
/// 上一组的末个 DTS。
fn offset_of(
    muxer: &Muxer,
    group: usize,
    sources: &[Source],
    wraps_us: &[i64],
    hls_media_outputs: usize,
) -> Result<(i64, i64), Error> {
    let mut first_dts_us: Vec<Option<i64>> = vec![None; muxer.outputs()];
    for (source, &wrap_us) in sources.iter().zip(wraps_us) {
        for (packet, mapping) in &source.queue {
            let dts = packet.dts().expect("队列中的包都带 DTS");
            first_dts_us[mapping.output]
                .get_or_insert(dts.rescale(mapping.time_base, MICROS) + wrap_us);
        }
    }
    let min_pts_us = earliest_us(sources, wraps_us).ok_or(Error::EmptyGroup { group })?;
    let (ends_us, last_dts_us): (Vec<_>, Vec<_>) = muxer
        .written_until(Some(hls_media_outputs))
        .into_iter()
        .unzip();
    let offset_us = group_offset(
        &ends_us,
        &last_dts_us,
        &first_dts_us,
        min_pts_us,
        muxer.coarsest_tick_us(),
    );
    Ok((offset_us, min_pts_us))
}

/// 各路音视频流在输出范围内都要有内容，否则报 [`Error::EmptyInput`]：MP4 封装器不写没有包的轨，回读对不上。
fn check_written(muxer: &Muxer, layout: &[Vec<Desc>], group: usize) -> Result<(), Error> {
    let outputs = layout
        .iter()
        .enumerate()
        .flat_map(|(track, descs)| descs.iter().map(move |desc| (track, desc)));
    for (output, (track, desc)) in outputs.enumerate() {
        if muxer.outcome(output).0 == 0 {
            return Err(Error::EmptyInput {
                at: Origin::Track { group, track },
                kind: desc.shape.kind(),
            });
        }
    }
    Ok(())
}

/// 各输入排着的包里最早的呈现时刻，按回绕对齐后的微秒；一个包都没有时为 None。
fn earliest_us(sources: &[Source], wraps_us: &[i64]) -> Option<i64> {
    sources
        .iter()
        .zip(wraps_us)
        .flat_map(|(source, wrap_us)| {
            source
                .queue
                .iter()
                .map(move |(packet, mapping)| presented_us(packet, *mapping) + wrap_us)
        })
        .min()
}

fn validate(streams: &[Streams], groups: &[Numbered<'_>]) -> Result<(), Error> {
    let (_, first) = groups.first().ok_or(Error::NoGroups)?;
    if streams.len() != first.tracks.len() {
        return Err(Error::StreamsCount {
            expected: first.tracks.len(),
            found: streams.len(),
        });
    }
    for &(group, g) in groups {
        if g.tracks.len() != first.tracks.len() {
            return Err(Error::TrackCount {
                group,
                expected: first.tracks.len(),
                found: g.tracks.len(),
            });
        }
        for (track, t) in g.tracks.iter().enumerate() {
            // 字幕轨在一组里可以没有分片：这一组就没有字幕
            if t.segments.is_empty() && streams[track] != Streams::Subtitles {
                return Err(Error::EmptyTrack {
                    at: Origin::Track { group, track },
                });
            }
            let ascending = t.gaps.windows(2).all(|w| w[0] < w[1]);
            if !ascending || t.gaps.iter().any(|&i| i == 0 || i >= t.segments.len()) {
                return Err(Error::InvalidGaps {
                    at: Origin::Track { group, track },
                });
            }
        }
    }
    Ok(())
}
