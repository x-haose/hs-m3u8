//! 写出：按第 0 组（或各完整文件）建立输出流，交错写出平移到输出时间线上的包，写尾，回读核对包数。两种合并的
//! 编排见 [`crate::hls`] 与 [`crate::files`]。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::chain::{self, Halt, SegmentChain};
use crate::clip::micros;
use crate::compare::Desc;
use crate::error::file_error;
use crate::ffi::{
    CodecId, Dictionary, OpenFailure, OutputFile, Packet, Rational, Rescale, Rounding,
};
use crate::group::OpenTrack;
use crate::source::{Dropped, Mapping, Source};
use crate::subtitles::{self, Lane};
use crate::timing::{MICROS, SampleClock, retime};
use crate::{
    Cancel, Clip, Container, Error, FfmpegError, Label, MediaReport, Origin, Shape, StreamKind,
    StreamReport, Unsupported, UnusedStream,
};

/// 一路输出流：第 0 组决定其编码参数，写出过程中累计统计。`_us` 结尾的时刻为输出时间线上的微秒。
struct OutStream {
    shape: Shape,
    /// mov_text：回读时不数封装器自己补的清屏空样本（见 [`count_packets`]）
    blank_samples: bool,
    /// 见 [`StreamReport::discarded_cues`]；字幕写完后由调用方计入
    discarded_cues: u64,
    /// 写头之后由封装器确定
    time_base: Rational,
    written: u64,
    dropped: Dropped,
    start_us: Option<i64>,
    end_us: Option<i64>,
    last_dts_us: Option<i64>,
    /// 写出的上一个包的 DTS，输出时间基
    last_dts: Option<i64>,
    /// 音频的输入时间基比采样点粗时按采样点接续（见 [`SampleClock`]），遇到这样的输入时建立
    clock: Option<SampleClock>,
}

impl OutStream {
    fn report(self) -> StreamReport {
        StreamReport {
            shape: self.shape,
            packets: self.written,
            skipped_without_dts: self.dropped.without_dts,
            skipped_before_keyframe: self.dropped.before_keyframe,
            discarded_corrupt_bytes: self.dropped.corrupt_bytes,
            discarded_cues: self.discarded_cues,
            duration: match (self.start_us, self.end_us) {
                (Some(start), Some(end)) => {
                    Duration::from_micros(u64::try_from(end - start).unwrap_or(0))
                }
                _ => Duration::ZERO,
            },
        }
    }
}

/// 正在写的输出：已建好输出流、写完头。
pub(crate) struct Muxer {
    file: OutputFile,
    container: Container,
    outs: Vec<OutStream>,
    clip: Option<Cut>,
}

/// 只要的一段（见 [`crate::Control::clip`]），微秒。
struct Cut {
    /// 起点离内容开头多久
    start_us: i64,
    /// 终点，输出时间线上的；到结尾为 [`i64::MAX`]
    end_us: i64,
}

impl Muxer {
    /// 以 `container` 的格式打开输出，按第 0 组（或各完整文件）`first`（各轨选中的流为 `layout`）建立音视频输出流，其后
    /// 为 `subtitle_labels` 里各条字幕流的字幕流，写上 `labels`（按轨号；合并完整文件时按输入提供，None 时沿用各流自带标注）并写头。
    pub(crate) fn open(
        path: &str,
        container: Container,
        cancel: &Cancel,
        first: &[OpenTrack],
        layout: &[Vec<Desc>],
        labels: Option<&[&Label]>,
        subtitle_labels: &[Label],
    ) -> Result<Muxer, Error> {
        let mut file = OutputFile::open(path, container, cancel)
            .map_err(|failure| open_error(failure, path, cancel))?;
        add_streams(&mut file, container, first)?;
        let codec = subtitles::Codec::of(container);
        for _ in subtitle_labels {
            let out = file.add_stream().map_err(Error::Mux)?;
            set_subtitle_parameters(&mut file, out, codec);
            file.set_time_base(out, SUBTITLE_TIME_BASE);
        }
        let outputs: Vec<Label> = layout
            .iter()
            .enumerate()
            .flat_map(|(track, descs)| {
                let mut audio_seen = false;
                descs.iter().map(move |desc| {
                    let mut label = desc.label.clone();
                    if let Some(labels) = labels
                        && let Some(declared) = labels.get(track)
                        && !audio_seen
                    {
                        label.language = declared.language.clone().or(label.language);
                        label.name = declared.name.clone().or(label.name);
                        label.default |= declared.default;
                        label.forced |= declared.forced;
                    }
                    audio_seen |= desc.shape.kind() == StreamKind::Audio;
                    label
                })
            })
            .chain(subtitle_labels.iter().cloned())
            .collect();
        label_streams(&mut file, container, &outputs);
        write_header(&mut file, container)?;
        let media_outputs: usize = layout.iter().map(Vec::len).sum();
        for n in 0..subtitle_labels.len() {
            let tb = file
                .stream(media_outputs + n)
                .expect("输出流已创建")
                .time_base();
            assert_eq!(
                tb, SUBTITLE_TIME_BASE,
                "链接的 FFmpeg 的 matroska 与 mov 封装器沿用字幕流设的时间基"
            );
        }
        let shapes =
            layout
                .iter()
                .flatten()
                .map(|desc| desc.shape)
                .chain(subtitle_labels.iter().map(|_| Shape::Subtitle {
                    codec: codec.name(),
                }));
        let outs: Vec<OutStream> = shapes
            .enumerate()
            .map(|(out, shape)| OutStream {
                shape,
                blank_samples: matches!(shape, Shape::Subtitle { .. })
                    && codec == subtitles::Codec::MovText,
                discarded_cues: 0,
                time_base: file.stream(out).expect("输出流已创建").time_base(),
                written: 0,
                dropped: Dropped::default(),
                start_us: None,
                end_us: None,
                last_dts_us: None,
                last_dts: None,
                clock: None,
            })
            .collect();
        Ok(Muxer {
            file,
            container,
            outs,
            clip: None,
        })
    }

    /// 只写 `clip`，它实际从内容开头之后 `start_us`（微秒）起；写出之前调用。
    pub(crate) fn clip(&mut self, clip: Clip, start_us: i64) {
        self.clip = Some(Cut {
            start_us,
            end_us: clip.end.map_or(i64::MAX, |end| micros(end) - start_us),
        });
    }

    /// 第 `group` 组的开头是只要的一段的开头。
    pub(crate) fn clips_start(&self, group: usize) -> bool {
        group == 0 && self.clip.is_some()
    }

    /// 输出时间线上写到哪里为止，微秒；到结尾为 [`i64::MAX`]。
    pub(crate) fn clip_end_us(&self) -> i64 {
        self.clip.as_ref().map_or(i64::MAX, |cut| cut.end_us)
    }

    /// 输出流 `output` 写出的包数与读到而没有写出的部分（各输入读完后才是全部）。
    pub(crate) fn outcome(&self, output: usize) -> (u64, Dropped) {
        let o = &self.outs[output];
        (o.written, o.dropped)
    }

    /// 输出流的路数。
    pub(crate) fn outputs(&self) -> usize {
        self.outs.len()
    }

    /// 各路输出流已写出部分的最晚结束时刻与上一个包的 DTS，输出时间线上的微秒；还没写出时、字幕流（不参与组间的偏移，
    /// 字幕跟着画面走）为 None。`only_first` 为 `Some(n)` 时忽略超出前 `n` 路的输出流（排除跨组外部音频流对 HLS 组间偏移的干扰）。
    pub(crate) fn written_until(
        &self,
        only_first: Option<usize>,
    ) -> Vec<(Option<i64>, Option<i64>)> {
        let limit = only_first.unwrap_or(self.outs.len());
        self.outs
            .iter()
            .enumerate()
            .map(|(idx, o)| {
                if idx >= limit || o.shape.kind() == StreamKind::Subtitle {
                    (None, None)
                } else {
                    (o.end_us, o.last_dts_us)
                }
            })
            .collect()
    }

    /// 音视频输出流里最粗的时间基的一个 tick，向上取整到微秒：换到输出时间基时的舍入不超过它的一半。
    pub(crate) fn coarsest_tick_us(&self) -> i64 {
        self.outs
            .iter()
            .filter(|o| o.shape.kind() != StreamKind::Subtitle)
            .map(|o| 1i64.rescale_with(o.time_base, MICROS, Rounding::Up))
            .max()
            .expect("至少有一路输出流")
    }

    /// 按加上各输入 [`Source::offset_us`] 之后的 DTS 交错写出各输入的包与各字幕轨的待写队列（`lanes`，合并完整文件时为空）里封进
    /// 输出的字幕包，直到都写完，时刻相同时先写音视频；`before` 在每个音视频包写出之前调用，参数为它所在的输入、包、映射
    /// 与输出时间线上的 DTS（微秒），返回错误时中止。读完后把各输入丢弃的包计入输出流。只要一段时（见 [`Muxer::clip`]）到终
    /// 点为止。
    pub(crate) fn interleave(
        &mut self,
        sources: &mut [Source],
        lanes: &mut [Lane],
        before: impl FnMut(&mut Source, &Packet, Mapping, i64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.interleave_bounded(sources, None, lanes, lanes.len(), before)
    }

    /// 同 [`Muxer::interleave`]，当 `primary_count` 为 `Some(n)` 时，只交错写出直到前 `n` 个主输入全部读完（或到终点），
    /// 保留后续跨组外部输入的剩余包留待下一组继续交错；`primary_lanes` 之前的字幕轨在本组结束时排空，之后的外部字幕轨
    /// 仅写出起点不晚于本组主输出最晚时刻的包，剩余留待后续组按时钟交错写出。
    pub(crate) fn interleave_bounded(
        &mut self,
        sources: &mut [Source],
        primary_count: Option<usize>,
        lanes: &mut [Lane],
        primary_lanes: usize,
        mut before: impl FnMut(&mut Source, &Packet, Mapping, i64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let end_us = self.clip_end_us();
        let primary_limit = primary_count.unwrap_or(sources.len());
        // 各输入里还没到终点的输出流：同一文件里各路流的包先后交错，都到了才停
        let mut open: Vec<usize> = sources
            .iter()
            .flat_map(|s| s.map.iter().flatten().map(|m| m.output))
            .collect();
        loop {
            for source in sources.iter_mut() {
                if source.queue.is_empty()
                    && !source.finished
                    && let Some(item) = source.read_next()?
                {
                    source.queue.push_back(item);
                }
            }
            if primary_count.is_some()
                && sources[..primary_limit]
                    .iter()
                    .all(|s| s.front_dts_us().is_none())
            {
                let primary_end_us = sources[..primary_limit]
                    .iter()
                    .flat_map(|s| s.map.iter().flatten().map(|m| m.output))
                    .filter_map(|o| self.outs[o].end_us)
                    .max()
                    .unwrap_or(0);
                // 本组主输入已全部读完：排空本组 HLS 字幕轨，外部字幕仅写出起点不超过本组结束时刻的包
                while let Some((l, _)) = lanes
                    .iter()
                    .enumerate()
                    .filter(|(_, lane)| lane.output.is_some())
                    .filter_map(|(l, lane)| {
                        let us = lane.front_us()?;
                        (l < primary_lanes || us <= primary_end_us).then_some((l, us))
                    })
                    .min_by_key(|&(_, us)| us)
                {
                    let lane = &mut lanes[l];
                    let mut packet = lane
                        .queue
                        .pop_front()
                        .expect("front_us 只指向有待写包的通道");
                    let (output, _) = lane.output.expect("只挑封进输出的通道");
                    let at = lane.at();
                    let left = (end_us - packet.start_us) / subtitles::TICK_US * subtitles::TICK_US;
                    packet.duration_us = packet.duration_us.min(left);
                    if packet.duration_us > 0 {
                        self.write_subtitle(packet, output, at)?;
                    }
                }
                break;
            }
            let next = sources
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.front_dts_us().map(|dts| (i, dts)))
                .min_by_key(|&(_, dts)| dts);
            let subtitle = lanes
                .iter()
                .enumerate()
                .filter(|(_, lane)| lane.output.is_some())
                .filter_map(|(l, lane)| lane.front_us().map(|us| (l, us)))
                .min_by_key(|&(_, us)| us);
            if let Some((l, start_us)) = subtitle
                && next.is_none_or(|(_, dts_us)| start_us < dts_us)
            {
                let lane = &mut lanes[l];
                let mut packet = lane
                    .queue
                    .pop_front()
                    .expect("front_us 只指向有待写包的通道");
                let (output, _) = lane.output.expect("只挑封进输出的通道");
                let at = lane.at();
                // 换到字幕流的时间基，见 subtitles::TICK_US
                let left = (end_us - packet.start_us) / subtitles::TICK_US * subtitles::TICK_US;
                packet.duration_us = packet.duration_us.min(left);
                if packet.duration_us > 0 {
                    self.write_subtitle(packet, output, at)?;
                }
                continue;
            }
            let Some((i, dts_us)) = next else { break };
            let source = &mut sources[i];
            let (packet, mapping) = source.queue.pop_front().expect("next 只指向有待写包的输入");
            if dts_us >= end_us {
                open.retain(|&output| output != mapping.output);
                if open.is_empty() {
                    break;
                }
                continue;
            }
            before(source, &packet, mapping, dts_us)?;
            let (at, offset_us) = (source.at, source.offset_us);
            self.write_packet(packet, mapping, at, offset_us)?;
        }
        self.add_dropped(&sources[..primary_limit]);
        if primary_count.is_none() {
            self.add_dropped(&sources[primary_limit..]);
        }
        Ok(())
    }

    /// 各输入读完：它们丢弃的包计入对应的输出流。
    fn add_dropped(&mut self, sources: &[Source]) {
        for source in sources {
            for (mapping, dropped) in source.map.iter().zip(&source.dropped) {
                if let Some(mapping) = mapping {
                    let total = &mut self.outs[mapping.output].dropped;
                    total.without_dts += dropped.without_dts;
                    total.corrupt_bytes += dropped.corrupt_bytes;
                    total.before_keyframe += dropped.before_keyframe;
                }
            }
        }
    }

    /// 把 `at` 处的输入的包平移 `offset_us`（微秒）到输出时间线上、写出。
    fn write_packet(
        &mut self,
        mut packet: Packet,
        mapping: Mapping,
        at: Origin,
        offset_us: i64,
    ) -> Result<(), Error> {
        if self.file.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let out = mapping.output;
        let o = &mut self.outs[out];
        let t = retime(&mut packet, mapping.time_base, o.time_base, offset_us);
        if let Some((rate, frame)) = mapping.frames
            && SampleClock::applies(mapping.time_base, o.time_base, rate)
        {
            let clock = o.clock.get_or_insert_with(|| SampleClock::new(rate, frame));
            let placed = clock.place(t.dts_us, mapping.time_base);
            let dts = clock.to(placed, o.time_base);
            let shift = dts - packet.dts().expect("retime 设了 DTS");
            packet.set_dts(Some(dts));
            packet.set_pts(packet.pts().map(|pts| pts + shift));
        }
        // 每路流的 DTS 在输出时间基下须递增：MP4 严格递增（同一条轨不能有两个样本同时解码），Matroska 的时间基为 1 毫秒，
        // 换算后相等的不算（链接的 FFmpeg 对带 AVFMT_TS_NONSTRICT 的封装器同样只拦往回跳的）。FFmpeg 的 MP4 封装器遇到
        // 不递增的只报「参数不合法」，上一个为 0 时还不查，这里一律拦下；组间的偏移保证跨组递增，不递增只会出在组内
        let dts = packet.dts().expect("retime 设了 DTS");
        let strict = self.container == Container::Mp4;
        if o.last_dts
            .is_some_and(|last| dts < last || (strict && dts == last))
        {
            return Err(Error::Unsupported(Unsupported::DtsNotIncreasing {
                at,
                kind: o.shape.kind(),
            }));
        }
        o.last_dts = Some(dts);
        o.start_us = Some(o.start_us.map_or(t.pts_us, |s| s.min(t.pts_us)));
        o.end_us = Some(o.end_us.map_or(t.end_us, |e| e.max(t.end_us)));
        o.last_dts_us = Some(t.dts_us);
        packet.set_position(-1);
        packet.set_stream(out);
        if let Err(e) = self.file.write_interleaved(&mut packet) {
            return Err(write_error(&self.file, e));
        }
        self.outs[out].written += 1;
        Ok(())
    }

    /// 把字幕包写到输出流 `out`；`at` 只用于报错时指出轨道。
    fn write_subtitle(
        &mut self,
        subtitle: subtitles::Packet,
        out: usize,
        at: Origin,
    ) -> Result<(), Error> {
        if self.file.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let o = &mut self.outs[out];
        let mut packet = Packet::copy(&subtitle.data);
        let dts = subtitle.start_us.rescale(MICROS, o.time_base);
        let duration = subtitle.duration_us.rescale(MICROS, o.time_base);
        // 字幕轨的待写包的时刻都在 1 毫秒的网格上，换到写头后的时间基（见 open 里的核对）不舍入，且起点不往回走（MP4 严格递增）
        let strict = self.container == Container::Mp4;
        assert!(
            o.last_dts
                .is_none_or(|last| dts > last || (!strict && dts == last)),
            "{at}的字幕包起点往回走了：生成字幕包时保证不会（见 subtitles 模块）"
        );
        packet.set_dts(Some(dts));
        packet.set_pts(Some(dts));
        packet.set_duration(duration);
        packet.set_key();
        packet.set_stream(out);
        o.last_dts = Some(dts);
        o.start_us = Some(
            o.start_us
                .map_or(subtitle.start_us, |s| s.min(subtitle.start_us)),
        );
        let end_us = subtitle.start_us + subtitle.duration_us;
        o.end_us = Some(o.end_us.map_or(end_us, |e| e.max(end_us)));
        o.last_dts_us = Some(subtitle.start_us);
        if let Err(e) = self.file.write_interleaved(&mut packet) {
            return Err(write_error(&self.file, e));
        }
        self.outs[out].written += 1;
        Ok(())
    }

    /// 字幕流 `output` 在对齐与生成包时丢掉的 cue 数（见 [`StreamReport::discarded_cues`]）。
    pub(crate) fn set_discarded_cues(&mut self, output: usize, cues: u64) {
        self.outs[output].discarded_cues = cues;
    }

    /// 写尾（MP4 的 moov 前置时在这里把数据整体后移，FFmpeg 读写文件时同样轮询取消），关闭输出并检查关闭的结果，再回读
    /// `path` 核对每路流的包数。`unused` 为输入里没进输出的流（见 [`MediaReport::unused`]）。
    pub(crate) fn finish_verified(
        mut self,
        path: &str,
        cancel: &Cancel,
        unused: Vec<UnusedStream>,
    ) -> Result<MediaReport, Error> {
        if let Err(e) = self.file.write_trailer() {
            return Err(write_error(&self.file, e));
        }
        if let Err(e) = self.file.close() {
            return Err(close_error(&self.file, e));
        }
        verify(Path::new(path), &self.outs, cancel)?;
        let written_us = self.outs.iter().filter_map(|o| o.end_us).max().unwrap_or(0);
        let clip = self.clip.map(|cut| {
            let time = |us: i64| Duration::from_micros(u64::try_from(us).unwrap_or(0));
            Clip {
                start: time(cut.start_us),
                end: Some(time(cut.start_us + written_us)),
            }
        });
        Ok(MediaReport {
            streams: self.outs.into_iter().map(OutStream::report).collect(),
            unused,
            clip,
        })
    }
}

/// 打开输出 `path` 失败：取消了为 [`Error::Cancelled`]；创建文件时的 errno 型错误为 [`Error::Io`]；其余为
/// [`Error::OpenOutput`]。
fn open_error(failure: OpenFailure, path: &str, cancel: &Cancel) -> Error {
    let cause = match failure {
        OpenFailure::Muxer(cause) => cause,
        OpenFailure::File(_) if cancel.is_cancelled() => return Error::Cancelled,
        OpenFailure::File(cause) => {
            if let Some(cause) = file_error(&cause) {
                return Error::Io {
                    action: "创建",
                    path: PathBuf::from(path),
                    cause,
                };
            }
            cause
        }
    };
    Error::OpenOutput {
        path: PathBuf::from(path),
        cause,
    }
}

/// FFmpeg 写输出 `file` 时的错误：取消了为 [`Error::Cancelled`]；输出的读写上下文记着写文件的错误（如盘满）为
/// [`Error::Io`]；其余为封装器的错误 [`Error::Mux`]。
fn write_error(file: &OutputFile, error: FfmpegError) -> Error {
    if file.cancel.is_cancelled() {
        return Error::Cancelled;
    }
    match file.io_error().and_then(|written| file_error(&written)) {
        Some(cause) => Error::Io {
            action: "写入",
            path: file.path.clone(),
            cause,
        },
        None => Error::Mux(error),
    }
}

/// 关闭输出 `file` 时的错误（见 [`OutputFile::close`]）：取消了为 [`Error::Cancelled`]；errno 型的为 [`Error::Io`]；
/// 其余为 [`Error::Mux`]。
fn close_error(file: &OutputFile, error: FfmpegError) -> Error {
    if file.cancel.is_cancelled() {
        return Error::Cancelled;
    }
    match file_error(&error) {
        Some(cause) => Error::Io {
            action: "关闭",
            path: file.path.clone(),
            cause,
        },
        None => Error::Mux(error),
    }
}

/// 按第 0 组（或各完整文件）选中的流建立输出流，创建顺序即输出流下标（见 [`crate::group::layout_of`]）。编码参数照
/// 输入流复制；编码标签除 MP4 里的 HEVC 标 `hvc1`（QuickTime/Safari 不播 `hev1`）外置 0，由封装器按编码选择：从输入
/// 复制来的标签（如 MP4 的 `mp4a`）可能不在另一种封装器的标签表里，写头时报不兼容。
fn add_streams(
    file: &mut OutputFile,
    container: Container,
    first: &[OpenTrack],
) -> Result<(), Error> {
    for t in first {
        for s in &t.selected {
            let stream = t
                .input
                .context()
                .stream(s.index)
                .expect("select 返回的下标有效");
            let out = file.add_stream().map_err(Error::Mux)?;
            file.copy_parameters(out, stream).map_err(Error::Mux)?;
            let tag = if container == Container::Mp4 && s.id == CodecId::HEVC {
                u32::from_le_bytes(*b"hvc1")
            } else {
                0
            };
            file.set_codec_tag(out, tag);
        }
    }
    Ok(())
}

/// 把新建的输出流 `out` 设成本库生成的字幕流：SubRip 不带解码配置；mov_text 带 tx3g 的样本描述
/// （[`hs_m3u8_subtitle::MOV_TEXT_SAMPLE_ENTRY`]），封装器原样写进样本项。
fn set_subtitle_parameters(file: &mut OutputFile, out: usize, codec: subtitles::Codec) {
    match codec {
        subtitles::Codec::Subrip => file.set_subtitle_parameters(out, CodecId::SUBRIP, &[]),
        subtitles::Codec::MovText => file.set_subtitle_parameters(
            out,
            CodecId::MOV_TEXT,
            &hs_m3u8_subtitle::MOV_TEXT_SAMPLE_ENTRY,
        ),
    }
}

/// 字幕流的时间基，一个 tick 为 [`subtitles::TICK_US`]。
const SUBTITLE_TIME_BASE: Rational = Rational(1, 1000);

/// 标注按输出流顺序。每类流里都没有标默认时，第一路视频与第一路音频为默认。
fn label_streams(file: &mut OutputFile, container: Container, labels: &[Label]) {
    let kinds: Vec<Option<StreamKind>> = (0..file.nb_streams())
        .map(|index| file.stream(index).expect("下标在流数以内").kind())
        .collect();
    let flagged = |kind: Option<StreamKind>| {
        kinds
            .iter()
            .zip(labels)
            .any(|(&k, label)| k == kind && label.default)
    };
    let mut first_seen: Vec<Option<StreamKind>> = Vec::new();
    for (index, (&kind, label)) in kinds.iter().zip(labels).enumerate() {
        let first = !first_seen.contains(&kind);
        if first {
            first_seen.push(kind);
        }
        let default =
            label.default || (first && kind != Some(StreamKind::Subtitle) && !flagged(kind));
        let mut metadata = Dictionary::new();
        let code = label
            .language
            .as_deref()
            .and_then(crate::iso639::iso639_2)
            .map_or("und", |(bibliographic, terminology)| match container {
                Container::Matroska => bibliographic,
                Container::Mp4 => terminology,
            });
        metadata.set("language", code);
        if let Some(title) = label.name.as_deref().or(label.language.as_deref()) {
            metadata.set("title", title);
        }
        file.set_metadata(index, metadata);
        file.set_disposition(index, default, label.forced);
    }
}

/// 写头（MP4 的 moov 前置）；封装器不认识的选项视为错误。
fn write_header(file: &mut OutputFile, container: Container) -> Result<(), Error> {
    let mut options = Dictionary::new();
    if container == Container::Mp4 {
        options.set("movflags", "+faststart");
    }
    file.write_header(&mut options)
        .map_err(|e| write_error(file, e))?;
    let rejected = options.entries();
    if rejected.is_empty() {
        Ok(())
    } else {
        Err(Error::RejectedOptions(rejected))
    }
}

/// 回读输出，核对每路流的包数与写入的一致。
fn verify(path: &Path, outs: &[OutStream], cancel: &Cancel) -> Result<(), Error> {
    let blanks: Vec<bool> = outs.iter().map(|o| o.blank_samples).collect();
    let found = count_packets(path, &blanks, cancel)?;
    if found.len() != outs.len() {
        return Err(Error::VerifyStreams {
            expected: outs.len(),
            found: found.len(),
        });
    }
    for (stream, (o, &found)) in outs.iter().zip(&found).enumerate() {
        if o.written != found {
            return Err(Error::VerifyPackets {
                stream,
                written: o.written,
                found,
            });
        }
    }
    Ok(())
}

/// 回读文件，按流下标统计包数；`skip_blank[i]` 为真的流（mov_text）不数清屏的空样本：链接的 FFmpeg 的 movenc 在字幕样本
/// 之间与末尾自己补上（mov_write_packet 与 mov_write_trailer），补几个取决于各路流的包的先后，本库写出的都有文字。经分
/// 片链读（见 [`crate::chain`]）：读文件出错照原样报为 [`Error::Io`]，取消为 [`Error::Cancelled`]，其余为
/// [`Error::Reread`]（输出本身读不懂）。
fn count_packets(path: &Path, skip_blank: &[bool], cancel: &Cancel) -> Result<Vec<u64>, Error> {
    let file_failed = |cause| Error::Io {
        action: "回读",
        path: path.to_path_buf(),
        cause,
    };
    let len = std::fs::metadata(path).map_err(file_failed)?.len();
    let (chain, failure) = SegmentChain::new(vec![(path.to_path_buf(), 0..len)], cancel.clone())
        .map_err(|(_, cause)| file_failed(cause))?;
    let halted = |halt| match halt {
        Halt::Stopped(stopped) => stopped.into_error("回读"),
        Halt::Ffmpeg(cause) => Error::Reread {
            path: path.to_path_buf(),
            cause,
        },
    };
    let mut ictx = chain::open(chain, &failure, None).map_err(halted)?;
    let mut counts = vec![0u64; ictx.nb_streams()];
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut packet = Packet::empty();
        if !chain::read(&mut ictx, &failure, &mut packet).map_err(halted)? {
            return Ok(counts);
        }
        // 回读出的流比写出的多时没有这一项，照常计数，由 verify 报流数不符
        let blank = skip_blank.get(packet.stream()).is_some_and(|&skip| skip)
            && packet
                .data()
                .is_none_or(|data| data.iter().all(|&b| b == 0) && data.len() <= 2);
        if !blank {
            counts[packet.stream()] += 1;
        }
    }
}
