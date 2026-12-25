//! 合并完整文件：核对输入，打开各文件、选流，各自平移到 0，交错写出到临时文件，核对每路流都有包写出，换上输出。

use std::io;
use std::path::{Path, PathBuf};

use crate::chain::ffmpeg_path;
use crate::clip::{self, check_clip};
use crate::ffi::{CodecId, Packet, Rescale};
use crate::group::{OpenTrack, add_unused, layout_of, sources};
use crate::input::Input;
use crate::source::Source;
use crate::subtitles::{self, Lane};
use crate::timing::MICROS;
use crate::write::Muxer;
use crate::{
    Cancel, Container, Control, Error, Label, MediaReport, Merged, Origin, StreamKind, Streams,
    SubtitleCues, SubtitleMode, Unsupported, init, sync,
};

/// 合并完整文件时的一个输入：文件与它贡献的流。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInput {
    pub path: PathBuf,
    /// 要取的流种类，指定的每种都要有（见 [`merge_files`]）
    pub streams: Streams,
}

/// 外部导入的本地音轨文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAudio {
    pub path: PathBuf,
    /// 取流方式（须为纯音频种类，如 `Streams::Audio`、`Streams::AllAudio { video: false }` 等）
    pub streams: Streams,
    pub label: Label,
}

/// 外部导入的本地文本字幕文件（WebVTT、SRT 或 TTML）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubtitle {
    pub path: PathBuf,
    pub label: Label,
    /// 时间偏移，微秒（正值延后，负值提前）；0 不偏移
    pub offset_us: i64,
}

/// 合并时附带的外部音轨与外部字幕集合。
#[derive(Debug, Clone, Copy, Default)]
pub struct ExternalInputs<'a> {
    pub audio: &'a [ExternalAudio],
    pub subtitles: &'a [ExternalSubtitle],
    /// HLS 第 0 组开头在外部输入时间线上的偏移（微秒）；点播 clip 已跳过前置分片时由调用方传入首片在源时间线上的起点，
    /// 使外部音轨与外部字幕与主视频保持同一源时间线同步裁切。
    pub timeline_offset_us: i64,
}

/// 合并完整文件时的字幕处理选项。
#[derive(Debug, Clone, Copy)]
pub struct MergeSubtitles {
    /// 是否保留 `inputs` 已有容器内的文本字幕流（SubRip / mov_text）
    pub keep_existing: bool,
    pub mode: SubtitleMode,
}

impl Default for MergeSubtitles {
    fn default() -> Self {
        MergeSubtitles {
            keep_existing: false,
            mode: SubtitleMode::Omit,
        }
    }
}

/// 把几个完整文件的流原样复制进 `output`（`container` 的格式，MP4 时 moov 前置），写完回读核对每路流的包数并落盘。
/// 先写到同一目录下的临时文件 `<output 的文件名>.part`（已有的同名文件或符号链接先删掉，不顺着链接写到别处），成功
/// 后改名换上 `output`（已有的替换掉）；失败或取消时 `output` 不变、临时文件删掉，进程中途退出时临时文件留着，下次
/// 合并到同一输出时删掉。`output` 与临时文件都不能是某个输入（报 [`Error::OutputIsInput`]）。
///
/// 与 HLS 的合并（见本 crate 的说明）不同之处：
/// - 输入须是普通文件，格式先由 FFmpeg 按开头的内容探测，只收 MP4 一类（含 ftyp、moov、sidx 与各 moof/mdat 连在一个
///   文件里的分段 MP4，及 M4A）、Matroska（含 WebM）、TS 与裸 AAC、MP3，认不出或不收的报 [`Error::FileFormat`]；
///   探测流参数读到 FFmpeg 的默认上限为止。
/// - 每个输入按 [`FileInput::streams`] 选流，指定的每种都要有（否则报
///   [`Error::MissingStream`]），且都要有包写出（否则报 [`Error::EmptyInput`]，视频的包都在第一个关键帧之前时报
///   [`Unsupported::NoKeyframe`]；只取一路流的输入在写出别的内容之前就报）；视频只能来自一个输入，音频可以来自几个。
/// - 各输入的时间线互不相干：每个输入各自平移，起始时刻落在输出的 0 处（同 `ffmpeg -i 视频 -i 音频 -c copy` 的默认
///   做法）。起始时刻取所取各路流里 FFmpeg 给的最早的（第一个包的 PTS，已按容器的编辑列表、MP3 的 Info 帧等去掉编码器
///   的起始延迟）；延迟里的包落在 0 之前，由输出的编辑列表（MP4）或 CodecDelay（Matroska）跳过。不核对时间戳的推进，
///   DTS 的递增照样核对。
/// - 只要一段时（[`Control::clip`]），时刻从平移之后的 0 算起。
/// - 报错以 [`Origin::Input`] 指出是第几个输入；进度的单位为字节（见 [`crate::WriteProgress`]）。
pub fn merge_files(
    inputs: &[FileInput],
    output: &Path,
    container: Container,
    control: &Control,
) -> Result<MediaReport, Error> {
    merge_files_with_subtitles(
        inputs,
        ExternalInputs::default(),
        MergeSubtitles::default(),
        output,
        container,
        control,
    )
    .map(|merged| merged.report)
}

/// 同 [`merge_files_with_subtitles`]，直接写出到调用方已管理的临时路径 `temp`（不额外追加 `.part` 后缀、不改名），
/// 供 `Commit` 原子替换流程复用，避免崩溃时在输出旁残留双层 `.part.part` 孤儿文件；失败时删除 `temp`。
pub fn write_files_with_subtitles(
    inputs: &[FileInput],
    external: ExternalInputs<'_>,
    subtitles: MergeSubtitles,
    temp: &Path,
    container: Container,
    control: &Control,
) -> Result<Merged, Error> {
    init();
    check_clip(control.clip)?;
    if inputs.is_empty() && external.audio.is_empty() {
        return Err(Error::NoInputs);
    }
    let Some(path) = ffmpeg_path(temp) else {
        return Err(Error::NonUtf8Path(temp.to_path_buf()));
    };
    let all_paths: Vec<&Path> = inputs
        .iter()
        .map(|f| f.path.as_path())
        .chain(external.audio.iter().map(|a| a.path.as_path()))
        .chain(external.subtitles.iter().map(|s| s.path.as_path()))
        .collect();
    check_not_input(&all_paths, &[temp])?;
    clear_temp(temp)?;
    let written = write_with_subtitles(inputs, external, subtitles, container, path, control)
        .and_then(|merged| sync(temp).map(|()| merged));
    if written.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    written
}

/// 同 [`merge_files`]，另支持导入带标注的本地外部音轨、本地外部文本字幕（WebVTT / SRT / TTML），以及保留已有输入文件内的
/// 文本字幕流（SubRip / mov_text，自动适配目标容器编码并随 `control.clip` 同步裁切）。
pub fn merge_files_with_subtitles(
    inputs: &[FileInput],
    external: ExternalInputs<'_>,
    subtitles: MergeSubtitles,
    output: &Path,
    container: Container,
    control: &Control,
) -> Result<Merged, Error> {
    init();
    check_clip(control.clip)?;
    if inputs.is_empty() && external.audio.is_empty() {
        return Err(Error::NoInputs);
    }
    let temp = temp_of(output)?;
    let Some(path) = ffmpeg_path(&temp) else {
        return Err(Error::NonUtf8Path(output.to_path_buf()));
    };
    let all_paths: Vec<&Path> = inputs
        .iter()
        .map(|f| f.path.as_path())
        .chain(external.audio.iter().map(|a| a.path.as_path()))
        .chain(external.subtitles.iter().map(|s| s.path.as_path()))
        .collect();
    check_not_input(&all_paths, &[output, &temp])?;
    clear_temp(&temp)?;
    let written = write_with_subtitles(inputs, external, subtitles, container, path, control)
        .and_then(|merged| sync(&temp).map(|()| merged))
        .and_then(|merged| {
            std::fs::rename(&temp, output)
                .map(|()| merged)
                .map_err(|cause| Error::Io {
                    action: "换上",
                    path: output.to_path_buf(),
                    cause,
                })
        });
    if written.is_err() {
        // 已经在报失败的原因；临时文件删不掉时留着，下次合并到同一输出时删掉
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// 输出 `output` 的临时文件：同一目录下的 `<文件名>.part`。
fn temp_of(output: &Path) -> Result<PathBuf, Error> {
    let Some(name) = output.file_name() else {
        return Err(Error::Io {
            action: "创建",
            path: output.to_path_buf(),
            cause: io::Error::new(io::ErrorKind::InvalidInput, "输出路径不以文件名结尾"),
        });
    };
    let mut temp = name.to_os_string();
    temp.push(".part");
    Ok(output.with_file_name(temp))
}

/// 删掉上次留下的临时文件 `temp`：普通文件与符号链接（不跟随）都删；是目录时报错，不动它。
fn clear_temp(temp: &Path) -> Result<(), Error> {
    let failed = |cause| Error::Io {
        action: "删除",
        path: temp.to_path_buf(),
        cause,
    };
    match std::fs::symlink_metadata(temp) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(cause) => Err(failed(cause)),
        Ok(meta) if meta.is_dir() => Err(failed(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "临时文件的位置上是一个目录",
        ))),
        Ok(_) => std::fs::remove_file(temp).map_err(failed),
    }
}

/// `targets`（输出与它的临时文件）都不是某个输入：写临时文件时会截断它，换上输出时会替换它。不存在的不用比；输入
/// 读不到身份的由打开它时报出。
fn check_not_input(inputs: &[&Path], targets: &[&Path]) -> Result<(), Error> {
    for target in targets {
        let Some(target_id) = identity(target).map_err(|cause| Error::Io {
            action: "读取",
            path: target.to_path_buf(),
            cause,
        })?
        else {
            continue;
        };
        for (input, file) in inputs.iter().enumerate() {
            if identity(file).is_ok_and(|id| id.as_ref() == Some(&target_id)) {
                return Err(Error::OutputIsInput {
                    at: Origin::Input(input),
                });
            }
        }
    }
    Ok(())
}

/// 文件的身份，跟随符号链接，不存在时为 None。Unix 上为设备号与 inode，只读属性、不打开文件（FIFO 打开时会阻塞）；
/// Windows 上为卷序列号与文件索引，以不要求读写权限的方式打开取得。
#[cfg(unix)]
fn identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.dev(), meta.ino()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn identity(path: &Path) -> io::Result<Option<same_file::Handle>> {
    match same_file::Handle::from_path(path) {
        Ok(handle) => Ok(Some(handle)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 合并各文件（含可选外部音轨、外部字幕与已有容器内文本字幕）写到 `path`（临时文件），写完回读核对每路流的包数。
fn write_with_subtitles(
    inputs: &[FileInput],
    external: ExternalInputs<'_>,
    subtitles: MergeSubtitles,
    container: Container,
    path: &str,
    control: &Control,
) -> Result<Merged, Error> {
    let cancel = &control.cancel;
    let total_media_inputs = inputs.len() + external.audio.len();
    let mut opened = Vec::with_capacity(total_media_inputs);
    let mut sizes = Vec::with_capacity(total_media_inputs);
    let mut input_labels = Vec::with_capacity(total_media_inputs);
    for (input, file) in inputs.iter().enumerate() {
        let (track, size) = open_file(file, container, input, cancel)?;
        opened.push(track);
        sizes.push(size);
        input_labels.push(Label::default());
    }
    for (idx, ext) in external.audio.iter().enumerate() {
        let (track, size) = open_external_audio(ext, container, inputs.len() + idx, cancel)?;
        opened.push(track);
        sizes.push(size);
        input_labels.push(ext.label.clone());
    }
    let read_subtitles = subtitles.mode != SubtitleMode::Omit;
    let embed_subtitles = subtitles.mode == SubtitleMode::Embed;
    let existing = if read_subtitles && subtitles.keep_existing {
        read_existing_subtitles(inputs, cancel)?
    } else {
        Vec::new()
    };
    let layout = layout_of(&opened, total_media_inputs)?;
    let mut unused = Vec::new();
    add_unused(&mut unused, &opened);
    let label_refs: Vec<&Label> = input_labels.iter().collect();
    let subtitle_labels: Vec<Label> = if embed_subtitles {
        existing
            .iter()
            .map(|(_, label, _)| label.clone())
            .chain(external.subtitles.iter().map(|s| s.label.clone()))
            .collect()
    } else {
        Vec::new()
    };
    let labels_arg = if external.audio.is_empty() {
        None
    } else {
        Some(label_refs.as_slice())
    };
    let mut muxer = Muxer::open(
        path,
        container,
        cancel,
        &opened,
        &layout,
        labels_arg,
        &subtitle_labels,
    )?;
    let media_outputs: usize = layout.iter().map(Vec::len).sum();
    let codec = subtitles::Codec::of(container);
    let mut lanes = Vec::new();
    if read_subtitles {
        for (i, (input_idx, _, _)) in existing.iter().enumerate() {
            lanes.push(Lane::external(
                Origin::Input(*input_idx),
                embed_subtitles.then_some((media_outputs + i, codec)),
            ));
        }
        let base_idx = existing.len();
        for (i, _) in external.subtitles.iter().enumerate() {
            lanes.push(Lane::external(
                Origin::Input(total_media_inputs + i),
                embed_subtitles.then_some((media_outputs + base_idx + i, codec)),
            ));
        }
    }
    let mut sources = sources(opened, &layout, &[]);
    for source in &mut sources {
        start(source)?;
    }
    let origins_us: Vec<i64> = sources
        .iter()
        .take(inputs.len())
        .map(|s| -s.offset_us)
        .collect();
    let mut clip_start_us: i64 = 0;
    if let Some(clip) = control.clip {
        let origins: Vec<i64> = sources.iter().map(|s| -s.offset_us).collect();
        // 从开头起时照样带上 0 之前的编码器起始延迟
        let start = if clip.start.is_zero() {
            0
        } else {
            clip::start(&mut sources, &origins, clip, false)?
        };
        clip_start_us = start;
        for source in &mut sources {
            source.offset_us -= start;
        }
        muxer.clip(clip, start);
    }
    if read_subtitles {
        let clip_end_us = control
            .clip
            .and_then(|c| c.end)
            .map_or(i64::MAX, crate::clip::micros);
        let existing_len = existing.len();
        for (i, (input_idx, _, raw_cues)) in existing.into_iter().enumerate() {
            let origin_us = origins_us.get(input_idx).copied().unwrap_or(0);
            let shifted: Vec<hs_m3u8_subtitle::Cue> = raw_cues
                .into_iter()
                .map(|mut cue| {
                    cue.start_us = cue.start_us.saturating_sub(origin_us);
                    cue.end_us = cue.end_us.saturating_sub(origin_us);
                    cue
                })
                .collect();
            lanes[i].load_cues(shifted, clip_start_us, clip_end_us)?;
        }
        for (i, ext_sub) in external.subtitles.iter().enumerate() {
            lanes[existing_len + i].load_external(ext_sub, clip_start_us, clip_end_us)?;
        }
    }
    // 各输入已报为写完的字节数（见 WriteProgress）
    let mut written = vec![0u64; total_media_inputs];
    muxer.interleave(&mut sources, &mut lanes, |source, packet, _, _| {
        if let Ok(position) = u64::try_from(packet.position()) {
            let done = &mut written[source.at.index()];
            control.progress.add(position.saturating_sub(*done));
            *done = (*done).max(position);
        }
        Ok(())
    })?;
    for (size, done) in sizes.iter().zip(written) {
        control.progress.add(size.saturating_sub(done));
    }
    for lane in &lanes {
        if let Some((output, _)) = lane.output {
            muxer.set_discarded_cues(output, lane.aligned_discarded + lane.packet_discarded);
        }
    }
    check_written(&muxer, &sources)?;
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

/// 从 `inputs` 已有容器里读取 SubRip / mov_text 文本字幕流及其标注（保留原始容器时间戳，由调用方按对应音视频
/// 输入源的实际归零基点 `-source.offset_us` 平移归零）。
fn read_existing_subtitles(
    inputs: &[FileInput],
    cancel: &Cancel,
) -> Result<Vec<(usize, Label, Vec<hs_m3u8_subtitle::Cue>)>, Error> {
    let mut result = Vec::new();
    for (idx, file) in inputs.iter().enumerate() {
        let (mut input, _) = Input::file(&file.path, idx, cancel)?;
        let mut sub_streams: Vec<(
            usize,
            CodecId,
            crate::ffi::Rational,
            Label,
            Vec<hs_m3u8_subtitle::Cue>,
        )> = Vec::new();
        for s in input.context().streams() {
            if s.kind() != Some(StreamKind::Subtitle) {
                continue;
            }
            let id = s.codec_id();
            if id != CodecId::SUBRIP && id != CodecId::MOV_TEXT {
                continue;
            }
            let label = Label {
                language: s.language().filter(|l| !l.eq_ignore_ascii_case("und")),
                name: s.title(),
                default: s.is_default(),
                forced: s.is_forced(),
            };
            sub_streams.push((s.index(), id, s.time_base(), label, Vec::new()));
        }
        if sub_streams.is_empty() {
            continue;
        }
        let at = Origin::Input(idx);
        let mut packet = Packet::empty();
        while input.read(&mut packet, at)? {
            let stream_index = packet.stream();
            let Some((_, codec, tb, _, cues)) =
                sub_streams.iter_mut().find(|(i, ..)| *i == stream_index)
            else {
                continue;
            };
            let Some(pts) = packet.pts().or_else(|| packet.dts()) else {
                continue;
            };
            let dur = packet.duration();
            if dur <= 0 {
                continue;
            }
            let Some(data) = packet.data() else {
                continue;
            };
            let text = match *codec {
                CodecId::SUBRIP => std::str::from_utf8(data)
                    .ok()
                    .map(hs_m3u8_subtitle::escape_srt_markup),
                CodecId::MOV_TEXT => {
                    decode_mov_text(data).map(|s| hs_m3u8_subtitle::escape_plain_text(&s))
                }
                _ => None,
            };
            let Some(text) = text.filter(|t| !t.is_empty()) else {
                continue;
            };
            let start_us = pts.rescale(*tb, MICROS);
            let dur_us = dur.rescale(*tb, MICROS);
            if dur_us > 0 {
                cues.push(hs_m3u8_subtitle::Cue {
                    start_us,
                    end_us: start_us.saturating_add(dur_us),
                    id: None,
                    settings: String::new(),
                    text,
                });
            }
        }
        for (_, _, _, label, cues) in sub_streams {
            result.push((idx, label, cues));
        }
    }
    Ok(result)
}

/// 解码一个 3GPP mov_text（tx3g）样本的 UTF-8 文字；空清屏样本返回 None。
fn decode_mov_text(data: &[u8]) -> Option<String> {
    if data.len() < 2 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([data[0], data[1]]));
    if len == 0 || data.len() < 2 + len {
        return None;
    }
    std::str::from_utf8(&data[2..2 + len])
        .ok()
        .map(str::to_owned)
}

/// 完整媒体文件的流探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStreamsInfo {
    pub has_video: bool,
    pub audio_count: usize,
    /// 文件中可保留的文本字幕流（SubRip / mov_text）标注列表
    pub subtitle_labels: Vec<Label>,
}

/// 探测完整媒体文件 `path` 是否包含视频流、音频流条数及内置文本字幕流标注，供按轨补下使用。
pub fn probe_file_streams(path: &Path) -> Result<FileStreamsInfo, Error> {
    init();
    let (input, _) = Input::file(path, 0, &Cancel::never())?;
    let mut has_video = false;
    let mut audio_count = 0usize;
    let mut subtitle_labels = Vec::new();
    for s in input.context().streams() {
        match s.kind() {
            Some(StreamKind::Video) => has_video = true,
            Some(StreamKind::Audio) => audio_count += 1,
            Some(StreamKind::Subtitle)
                if matches!(s.codec_id(), CodecId::SUBRIP | CodecId::MOV_TEXT) =>
            {
                subtitle_labels.push(Label {
                    language: s.language().filter(|l| !l.eq_ignore_ascii_case("und")),
                    name: s.title(),
                    default: s.is_default(),
                    forced: s.is_forced(),
                });
            }
            _ => {}
        }
    }
    Ok(FileStreamsInfo {
        has_video,
        audio_count,
        subtitle_labels,
    })
}

/// 打开外部导入的本地音轨文件，核对存在音频流。
pub(crate) fn open_external_audio(
    ext: &ExternalAudio,
    container: Container,
    input: usize,
    cancel: &Cancel,
) -> Result<(OpenTrack, u64), Error> {
    open_file(
        &FileInput {
            path: ext.path.clone(),
            streams: ext.streams.clone(),
        },
        container,
        input,
        cancel,
    )
}

/// 为外部音频源读出首个包并将起点归零。
pub(crate) fn start_external(source: &mut Source) -> Result<(), Error> {
    start(source)
}

/// 打开第 `input` 个输入 `file`、选流（见 [`OpenTrack::new`]），另返回文件打开时的字节数。
fn open_file(
    file: &FileInput,
    container: Container,
    input: usize,
    cancel: &Cancel,
) -> Result<(OpenTrack, u64), Error> {
    let at = Origin::Input(input);
    let (opened, size) = Input::file(&file.path, input, cancel)?;
    let track = OpenTrack::new(opened, &file.streams, container, at)?;
    for kind in [StreamKind::Video, StreamKind::Audio] {
        if file.streams.wants(kind) && !track.selected.iter().any(|s| s.desc.shape.kind() == kind) {
            return Err(Error::MissingStream { at, kind });
        }
    }
    Ok((track, size))
}

/// 读出一个输入的第一个包，定下它平移到输出时间线的量：起始时刻（见 [`Source::start_us`]）落在 0。读完了这个输入、
/// 而有要取的流一个包都没有时就报错（见 [`empty_stream`]），不先写出别的输入；几路流来自同一个输入时，其余的要写完
/// 才知道（见 [`check_written`]）。
fn start(source: &mut Source) -> Result<(), Error> {
    if let Some(item) = source.read_next()? {
        source.queue.push_back(item);
    }
    if source.finished {
        for (index, mapping) in source.map.iter().enumerate() {
            let Some(mapping) = mapping else { continue };
            if !source
                .queue
                .iter()
                .any(|(_, queued)| queued.output == mapping.output)
            {
                let before_keyframe = source.dropped[index].before_keyframe;
                return Err(empty_stream(source.at, mapping.kind, before_keyframe));
            }
        }
    }
    source.offset_us = -source.start_us().unwrap_or(0);
    Ok(())
}

/// 各输入要取的每路流都有包写出（见 [`empty_stream`]）。
fn check_written(muxer: &Muxer, sources: &[Source]) -> Result<(), Error> {
    for source in sources {
        for mapping in source.map.iter().flatten() {
            let (written, dropped) = muxer.outcome(mapping.output);
            if written == 0 {
                return Err(empty_stream(
                    source.at,
                    mapping.kind,
                    dropped.before_keyframe,
                ));
            }
        }
    }
    Ok(())
}

/// `at` 处的输入里 `kind` 流没有包写出：视频有 `before_keyframe` 个包在第一个关键帧之前时报
/// [`Unsupported::NoKeyframe`]，其余报 [`Error::EmptyInput`]。
fn empty_stream(at: Origin, kind: StreamKind, before_keyframe: u64) -> Error {
    if kind == StreamKind::Video && before_keyframe > 0 {
        Error::Unsupported(Unsupported::NoKeyframe { at })
    } else {
        Error::EmptyInput { at, kind }
    }
}
