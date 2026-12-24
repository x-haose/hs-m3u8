//! 本地 HLS 输出：任务目录中已解密的分片原样放进一个可直接播放的目录，不经 FFmpeg。
//!
//! ```text
//! index.m3u8              入口：单轨时为媒体播放列表；有独立音频或字幕时为主播放列表
//! <轨道>/index.m3u8        多轨时这条轨的媒体播放列表
//! <轨道>/<n>.<扩展名>       分片，n 为这条轨里的播放顺序（从 0 起）；扩展名见 extension，字幕为 vtt
//! <轨道>/init-<指纹>.mp4    fMP4 的 init 段，文件名同任务目录
//! ```
//!
//! 先在准备目录里备齐，最后改名为目标目录。只放各轨都有的不连续段组（与 MP4 相同），组与组之间加
//! EXT-X-DISCONTINUITY；组内缺失的分片不标出，保留原时间戳，与 MP4 一致：缺失往往只在一条轨上，只给一条轨
//! 加不连续标记会让各轨的不连续段编号对不上（RFC 8216 6.2.4 要求各轨一致）。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use hs_m3u8_hls::RenditionKind;
use hs_m3u8_remux::standalone::{self, Format};
use hs_m3u8_remux::{Streams, fmp4};
use tokio_util::sync::CancellationToken;

use super::GroupTrack;
use super::commit::Occupant;
use crate::entries::{self, is_canonical_number};
use crate::error::{corrupt_fmp4, io_error};
use crate::ident::Fingerprint;
use crate::selection::SelectionRecord;
use crate::{Error, HlsUnsupported, Unsupported, WorkDirProblem};

const INDEX: &str = "index.m3u8";

/// fMP4 分片的扩展名。
const FMP4: &str = "m4s";

/// 字幕分片（WebVTT）的扩展名。
const VTT: &str = "vtt";

/// 字幕轨在一组里没有分片时补的分片：只有文件头的 WebVTT。
const BLANK_VTT: &str = "WEBVTT\n";

/// 没有 init 段的分片的扩展名，与 FFmpeg 识别出的格式对应：FFmpeg 读 HLS 时核对分片的扩展名与识别出的格式
/// （`extension_picky`，默认开启），不一致即拒绝。
fn extension(format: Format) -> &'static str {
    match format {
        Format::Ts => "ts",
        Format::Aac => "aac",
        Format::Mp3 => "mp3",
        Format::Ac3 => "ac3",
        Format::Eac3 => "eac3",
    }
}

/// HLS 输出路径上已有的目录 `dir` 是什么：全是本库写出的文件的是输出，没有内容的是空目录（系统自动生成的元数据
/// 文件都不算，见 [`entries::Entry::is_system_file`]），有别的文件的是别的东西。
pub(super) fn occupant(dir: &Path) -> Result<Occupant, Error> {
    if !written_by_us(dir)? {
        Ok(Occupant::Other)
    } else if entries::is_empty(dir)? {
        Ok(Occupant::EmptyDir)
    } else {
        Ok(Occupant::Output)
    }
}

/// 本地 HLS 能否写出这些内容：见 [`check_layout`]；多轨时主播放列表必须写码率，某条轨（字幕轨含补的空分片）的分片声明的
/// 时长都为 0（算不出峰值码率，见 [`TrackFiles::peak_bps`]）而来源也没写时报 [`HlsUnsupported::BandwidthUnknown`]。只看
/// 声明，在合并之前判定。`streams` 为各轨的取流方式。
pub(super) fn check_content(
    streams: &[Streams],
    groups: &[Vec<GroupTrack>],
    selection: Option<&SelectionRecord>,
) -> Result<(), Error> {
    let has_init: Vec<Vec<bool>> = groups
        .iter()
        .map(|g| g.iter().map(|t| t.init.is_some()).collect())
        .collect();
    check_layout(&has_init)?;
    // 字幕轨在一组里没有分片时补的空分片用第 0 条轨这一组的声明时长（见 fill），同样算得出码率
    let measurable = (0..streams.len()).all(|track| {
        groups.iter().any(|g| {
            let own = g[track].segments.iter().any(|s| s.duration_us > 0);
            let blank = streams[track] == Streams::Subtitles
                && g[track].segments.is_empty()
                && g[0].segments.iter().any(|s| s.duration_us > 0);
            own || blank
        })
    });
    let source = selection.and_then(|s| s.variant.bandwidth);
    if streams.len() > 1 && !measurable && source.is_none() {
        return Err(Error::Unsupported(Unsupported::Hls(
            HlsUnsupported::BandwidthUnknown,
        )));
    }
    Ok(())
}

/// 本地 HLS 能否表示这些组：`has_init[g][t]` 为第 g 组第 t 条轨是否有 init 段。EXT-X-MAP 一直作用到下一个
/// EXT-X-MAP，没有 init 段的组排在有的组后面时，播放器会把前面的 init 段用在它上面；反过来（先 TS 后 fMP4）可以。
/// 点播的播放列表本身也是这样解析的，不会出现这种排列，只有直播跨会话续录时服务器换了格式才会。
fn check_layout(has_init: &[Vec<bool>]) -> Result<(), Error> {
    let tracks = has_init.first().map_or(0, Vec::len);
    for track in 0..tracks {
        let mut fmp4_seen = false;
        for group in has_init {
            fmp4_seen |= group[track];
            if fmp4_seen && !group[track] {
                return Err(Error::Unsupported(Unsupported::Hls(
                    HlsUnsupported::MixedInit { track },
                )));
            }
        }
    }
    Ok(())
}

/// 在准备目录 `stage`（还不存在，上级已建出）里备齐 HLS 输出；`work_dir` 为分片所在的任务目录，用于
/// 报告目录内容无法识别。各组各轨的 init 段（已放过的照样算）与分片每放好一个以 1 调用 `placed`。失败或取消（每放一个
/// 文件前检查）时 `stage` 里可能留有备了一半的内容，由调用方删除。
pub(super) fn stage(
    stage: &Path,
    work_dir: &Path,
    streams: &[Streams],
    groups: &[Vec<GroupTrack>],
    selection: Option<&SelectionRecord>,
    cancel: &CancellationToken,
    placed: &dyn Fn(usize),
) -> Result<(), Error> {
    fs::create_dir(stage).map_err(io_error("创建", stage))?;
    fill(stage, work_dir, streams, groups, selection, cancel, placed)
}

/// 在 `stage` 里放好各轨的分片、init 段与播放列表；`placed` 见 [`stage`]。
fn fill(
    stage: &Path,
    work_dir: &Path,
    streams: &[Streams],
    groups: &[Vec<GroupTrack>],
    selection: Option<&SelectionRecord>,
    cancel: &CancellationToken,
    placed: &dyn Fn(usize),
) -> Result<(), Error> {
    // 各组的声明时长（第 0 条轨，即变体的），字幕轨在一组里没有分片时用它补一个空分片
    let durations: Vec<u64> = groups
        .iter()
        .map(|g| g[0].segments.iter().map(|s| s.duration_us).sum())
        .collect();
    let mut tracks = Vec::with_capacity(streams.len());
    for (track, kind) in streams.iter().enumerate() {
        let dir = stage.join(track.to_string());
        fs::create_dir(&dir).map_err(io_error("创建", &dir))?;
        let blank = (*kind == Streams::Subtitles).then_some(durations.as_slice());
        tracks.push(fill_track(
            &dir,
            work_dir,
            track,
            blank,
            groups.iter().map(|g| &g[track]),
            cancel,
            placed,
        )?);
    }
    let selection = match (&tracks[..], selection) {
        ([only], _) => return write_file(&stage.join(INDEX), &media_playlist(&only.groups, "0/")),
        (_, Some(selection)) => selection,
        (tracks, None) => panic!(
            "多条轨只来自主播放列表（独立的音频与字幕）：{} 条，没有选轨",
            tracks.len()
        ),
    };
    for (track, written) in tracks.iter().enumerate() {
        let path = stage.join(track.to_string()).join(INDEX);
        write_file(&path, &media_playlist(&written.groups, ""))?;
    }
    // RFC 8216 4.3.4.2：BANDWIDTH 是任一种可播放的组合（变体加每组里的一条）的分片峰值码率之和的上限，取变体加各组
    // 里最大的；算不出时用来源写的，它同样是上限
    let peak = |range: std::ops::Range<usize>| {
        tracks[range]
            .iter()
            .map(|t| t.peak_bps)
            .try_fold(0u64, |max, peak| peak.map(|p| max.max(p)))
    };
    let audio = 1..1 + selection.audio.len();
    let subtitles = audio.end..tracks.len();
    let bandwidth = tracks[0]
        .peak_bps
        .zip(peak(audio))
        .zip(peak(subtitles.clone()))
        .map(|((v, a), s)| v.saturating_add(a).saturating_add(s))
        .or(selection.variant.bandwidth)
        .expect("写出前已确认算得出码率（check_content）");
    write_file(&stage.join(INDEX), &master_playlist(selection, bandwidth))
}

/// 一条轨放进 HLS 目录的内容。
struct TrackFiles {
    /// 各组在播放列表中的内容（地址相对于轨道目录）
    groups: Vec<PlaylistGroup>,
    /// 分片的峰值码率（字节数 × 8 ÷ 声明时长，向上取整），bit/s；没有声明时长大于 0 的分片时为 None
    peak_bps: Option<u64>,
}

/// 放好第 `track` 条轨各组的分片与 init 段；`placed` 见 [`stage`]。字幕轨的 `blank` 为各组的声明时长：一组里没有字幕
/// 分片时放一个只有文件头的 WebVTT 分片占住这段时长，各 rendition 的不连续段才对得上（RFC 8216 6.2.4）；音视频轨为
/// None。字幕分片照来源的 EXTINF 写，一组字幕的时长可以与画面的不同，播放器按不连续段与 X-TIMESTAMP-MAP 对齐。
fn fill_track<'a>(
    dir: &Path,
    work_dir: &Path,
    track: usize,
    blank: Option<&[u64]>,
    groups: impl Iterator<Item = &'a GroupTrack>,
    cancel: &CancellationToken,
    placed: &dyn Fn(usize),
) -> Result<TrackFiles, Error> {
    let cancellable_place = |src: &Path, dst: &Path| {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        super::place(src, dst)
    };
    let mut placed_inits = HashSet::new();
    let mut written = TrackFiles {
        groups: Vec::new(),
        peak_bps: None,
    };
    let mut index = 0usize;
    for (group_index, group) in groups.enumerate() {
        let (init, mut content) = match &group.init {
            Some(path) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .expect("init 段文件名由本库按指纹生成")
                    .to_owned();
                let trex = checked_init(path, work_dir)?;
                if placed_inits.insert(name.clone()) {
                    cancellable_place(path, &dir.join(&name))?;
                }
                placed(1);
                (Some(name), Content::Fmp4(trex))
            }
            None if blank.is_some() => (None, Content::WebVtt),
            None => (None, Content::Standalone(None)),
        };
        if let Some(durations) = blank
            && group.segments.is_empty()
        {
            let name = format!("{index}.{VTT}");
            write_file(&dir.join(&name), BLANK_VTT)?;
            if let Some(bps) = bits_per_second(BLANK_VTT.len() as u64, durations[group_index]) {
                written.peak_bps = Some(written.peak_bps.map_or(bps, |peak| peak.max(bps)));
            }
            written.groups.push(PlaylistGroup {
                init: None,
                segments: vec![(name, durations[group_index])],
            });
            index += 1;
            continue;
        }
        let mut segments = Vec::with_capacity(group.segments.len());
        for segment in &group.segments {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let ext = content.check(&segment.path, work_dir, group_index, track)?;
            let name = format!("{index}.{ext}");
            let len = super::place(&segment.path, &dir.join(&name))?;
            placed(1);
            if let Some(bps) = bits_per_second(len, segment.duration_us) {
                written.peak_bps = Some(written.peak_bps.map_or(bps, |peak| peak.max(bps)));
            }
            segments.push((name, segment.duration_us));
            index += 1;
        }
        written.groups.push(PlaylistGroup { init, segments });
    }
    Ok(written)
}

/// 一组里一条轨的分片放进本地 HLS 之前怎样核对。落盘前都核对过，认不出或结构不对即任务目录里的文件被改动过，报任务
/// 目录损坏。
enum Content {
    /// 没有 init 段：各分片认得出格式（见 [`standalone::read_head`]）；为组里第一个分片的格式，还没核对过分片时为
    /// None。之后的与它不同为来源在组内换了格式，报 [`HlsUnsupported::FormatChangedInGroup`]
    Standalone(Option<Format>),
    /// fMP4：分片结构完整（见 [`fmp4::check`]），值为组的 init 段里各轨的默认样本长度
    Fmp4(HashMap<u32, u32>),
    /// 字幕：WebVTT 文本（见 [`hs_m3u8_subtitle::parse`]）
    WebVtt,
}

impl Content {
    /// 核对第 `group` 组第 `track` 条轨的分片 `path`，返回它在本地 HLS 里的扩展名（见 [`extension`]）。
    fn check(
        &mut self,
        path: &Path,
        work_dir: &Path,
        group: usize,
        track: usize,
    ) -> Result<&'static str, Error> {
        match self {
            Content::Fmp4(trex) => {
                let mut file = File::open(path).map_err(io_error("读取", path))?;
                fmp4::check_from(&mut file, trex)
                    .map_err(io_error("读取", path))?
                    .map_err(|problem| corrupt_fmp4(work_dir, path, problem))?;
                Ok(FMP4)
            }
            Content::WebVtt => {
                let bytes = fs::read(path).map_err(io_error("读取", path))?;
                hs_m3u8_subtitle::parse(&bytes).map_err(|cause| Error::WorkDir {
                    path: work_dir.to_path_buf(),
                    problem: WorkDirProblem::Corrupt(format!(
                        "字幕分片 {} 无法解析：{cause}",
                        path.display()
                    )),
                })?;
                Ok(VTT)
            }
            Content::Standalone(first) => {
                let format = sniff(path, work_dir)?;
                if *first.get_or_insert(format) != format {
                    return Err(Error::Unsupported(Unsupported::Hls(
                        HlsUnsupported::FormatChangedInGroup { group, track },
                    )));
                }
                Ok(extension(format))
            }
        }
    }
}

/// 核对 fMP4 的 init 段 `path` 的结构（见 [`fmp4::check`]），返回其中各轨的默认样本长度。
fn checked_init(path: &Path, work_dir: &Path) -> Result<HashMap<u32, u32>, Error> {
    let init = fs::read(path).map_err(io_error("读取", path))?;
    let corrupt = |problem| corrupt_fmp4(work_dir, path, problem);
    let trex = fmp4::trex_sample_sizes(&init).map_err(corrupt)?;
    fmp4::check(&init, &trex).map_err(corrupt)?;
    Ok(trex)
}

/// `len` 字节、声明时长 `duration_us` 微秒的分片的码率，bit/s，向上取整；时长为 0 时为 None。
fn bits_per_second(len: u64, duration_us: u64) -> Option<u64> {
    let bits = u128::from(len) * 8 * 1_000_000;
    let duration = u128::from(duration_us);
    (duration > 0).then(|| u64::try_from(bits.div_ceil(duration)).unwrap_or(u64::MAX))
}

/// 没有 init 段的分片的格式（见 [`standalone::read_head`]）。
fn sniff(path: &Path, work_dir: &Path) -> Result<Format, Error> {
    let head = File::open(path)
        .and_then(|mut file| standalone::read_head(&mut file))
        .map_err(io_error("读取", path))?;
    head.map(|h| h.format)
        .ok_or_else(|| super::unrecognized_segment(work_dir, path))
}

/// 写文本文件并落盘。
pub(super) fn write_file(path: &Path, text: &str) -> Result<(), Error> {
    File::create(path)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            file.sync_all()
        })
        .map_err(io_error("写入", path))
}

/// 媒体播放列表中的一个不连续段组：init 段与分片的文件名，以及分片的声明时长（微秒）。
struct PlaylistGroup {
    init: Option<String>,
    segments: Vec<(String, u64)>,
}

/// 点播的媒体播放列表；`prefix` 加在每个文件名前，构成相对于播放列表的地址。
///
/// 版本 6 是非 I 帧播放列表使用 EXT-X-MAP 所要求的（RFC 8216 7）。TARGETDURATION 取各分片时长四舍五入到整数秒
/// 后的最大值（RFC 8216 4.3.3.1）。时长按微秒精确写出。
fn media_playlist(groups: &[PlaylistGroup], prefix: &str) -> String {
    let target = groups
        .iter()
        .flat_map(|g| &g.segments)
        .map(|&(_, us)| us / 1_000_000 + u64::from(us % 1_000_000 >= 500_000))
        .max()
        .unwrap_or(0);
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    for (i, group) in groups.iter().enumerate() {
        if i > 0 {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        if let Some(init) = &group.init {
            text.push_str(&format!("#EXT-X-MAP:URI=\"{prefix}{init}\"\n"));
        }
        for (name, us) in &group.segments {
            let (seconds, micros) = (us / 1_000_000, us % 1_000_000);
            text.push_str(&format!("#EXTINF:{seconds}.{micros:06},\n{prefix}{name}\n"));
        }
    }
    text + "#EXT-X-ENDLIST\n"
}

/// 多轨时的主播放列表：第 0 条轨为变体，其后依次是各独立音频（组 `audio`）、各字幕（组 `subs`）的 rendition，轨号即目录
/// 名。BANDWIDTH 为 `bandwidth`，分辨率与编码照抄来源（来源没写的也不写）。名称与语言照抄来源，带有引号或换行（带引号的
/// 字符串里不允许）时不用：没有可用的名称时名称为语言，再没有时为 `audio<n>` 或 `subs<n>`（n 为组里第几条，从 1 起；
/// NAME 在组里须唯一，RFC 8216 4.3.4.1.1）。默认的为来源标了 DEFAULT 的，音频组里都没标时为第一条；字幕另写 FORCED
/// 与 AUTOSELECT。
fn master_playlist(selection: &SelectionRecord, bandwidth: u64) -> String {
    let quotable = |text: &&str| !text.contains(['"', '\r', '\n']);
    let mut media = String::new();
    let mut track = 1;
    let groups = [
        (RenditionKind::Audio, "AUDIO", "audio", &selection.audio),
        (
            RenditionKind::Subtitles,
            "SUBTITLES",
            "subs",
            &selection.subtitles,
        ),
    ];
    for (kind, tag, group, renditions) in groups {
        let any_default = renditions.iter().any(|r| r.default);
        let mut names: Vec<String> = Vec::new();
        for (n, rendition) in renditions.iter().enumerate() {
            let language = rendition.language.as_deref().filter(quotable);
            let mut name = rendition
                .name
                .as_deref()
                .filter(quotable)
                .or(language)
                .map_or_else(|| format!("{group}{}", n + 1), str::to_owned);
            if names.contains(&name) {
                name = format!("{name} ({})", n + 1);
            }
            names.push(name.clone());
            let default =
                rendition.default || (kind == RenditionKind::Audio && !any_default && n == 0);
            let yes = |flag: bool| if flag { "YES" } else { "NO" };
            media.push_str(&format!(
                "#EXT-X-MEDIA:TYPE={tag},GROUP-ID=\"{group}\",NAME=\"{name}\""
            ));
            if let Some(language) = language {
                media.push_str(&format!(",LANGUAGE=\"{language}\""));
            }
            media.push_str(&format!(",DEFAULT={},AUTOSELECT=YES", yes(default)));
            if kind == RenditionKind::Subtitles {
                media.push_str(&format!(",FORCED={}", yes(rendition.forced)));
            }
            media.push_str(&format!(",URI=\"{track}/index.m3u8\"\n"));
            track += 1;
        }
    }

    let variant = &selection.variant;
    let mut attributes = Vec::new();
    attributes.push(format!("BANDWIDTH={bandwidth}"));
    if let Some(r) = variant.resolution {
        attributes.push(format!("RESOLUTION={}x{}", r.width, r.height));
    }
    let codecs = variant.codecs.join(",");
    if !codecs.is_empty() && quotable(&codecs.as_str()) {
        attributes.push(format!("CODECS=\"{codecs}\""));
    }
    if !selection.audio.is_empty() {
        attributes.push("AUDIO=\"audio\"".to_owned());
    }
    if !selection.subtitles.is_empty() {
        attributes.push("SUBTITLES=\"subs\"".to_owned());
    }
    format!(
        "#EXTM3U\n{media}#EXT-X-STREAM-INF:{}\n0/index.m3u8\n",
        attributes.join(",")
    )
}

/// 目录里是否全是本库写出的 HLS 文件（空目录也算，系统自动生成的元数据文件不算），即删掉它不会丢别人的文件。
/// 不跟随符号链接：符号链接不是本库写出的。
fn written_by_us(dir: &Path) -> Result<bool, Error> {
    for entry in entries::list(dir)? {
        let ours = match entry.name.to_str() {
            Some(INDEX) => entry.kind.is_file(),
            Some(name) if is_canonical_number(name) && entry.kind.is_dir() => {
                track_written_by_us(&entry.path)?
            }
            _ => entry.is_system_file(),
        };
        if !ours {
            return Ok(false);
        }
    }
    Ok(true)
}

fn track_written_by_us(dir: &Path) -> Result<bool, Error> {
    Ok(entries::list(dir)?.iter().all(|entry| {
        let ours = entry.kind.is_file() && entry.name.to_str().is_some_and(is_track_file_name);
        ours || entry.is_system_file()
    }))
}

/// 轨道目录里本库写出的文件名：`index.m3u8`、`init-<指纹>.mp4`、`<n>.<扩展名>`。
fn is_track_file_name(name: &str) -> bool {
    if name == INDEX {
        return true;
    }
    if let Some(fingerprint) = name
        .strip_prefix("init-")
        .and_then(|n| n.strip_suffix(".mp4"))
    {
        return Fingerprint::parse(fingerprint).is_some();
    }
    name.split_once('.').is_some_and(|(n, ext)| {
        is_canonical_number(n)
            && (ext == FMP4 || ext == VTT || Format::ALL.into_iter().any(|f| extension(f) == ext))
    })
}

#[cfg(test)]
mod tests {
    use hs_m3u8_hls::{Playlist, RenditionKey, Resolution, Url, VariantKey, parse};

    use super::*;
    use crate::selection::{RenditionRecord, VariantRecord};

    fn url() -> Url {
        Url::parse("file:///out/index.m3u8").unwrap()
    }

    #[test]
    fn media_playlist_round_trips_through_the_parser() {
        let groups = [
            PlaylistGroup {
                init: Some("init-0123456789abcdef.mp4".into()),
                segments: vec![("0.m4s".into(), 6_006_000), ("1.m4s".into(), 2_499_999)],
            },
            PlaylistGroup {
                init: Some("init-00000000000000ff.mp4".into()),
                segments: vec![("2.m4s".into(), 6_500_000)],
            },
        ];
        let text = media_playlist(&groups, "0/");
        let Ok(Playlist::Media(media)) = parse(&text, &url()) else {
            panic!("应为媒体播放列表：{text}");
        };
        // 6.5 秒四舍五入为 7
        assert_eq!(media.target_duration_us, Some(7_000_000));
        assert!(media.ended);
        let seen: Vec<(&str, u64, u64, &str)> = media
            .segments
            .iter()
            .map(|s| {
                let init = s.init.as_ref().unwrap().uri.path();
                (s.uri.path(), s.duration_us, s.discontinuity, init)
            })
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "/out/0/0.m4s",
                    6_006_000,
                    0,
                    "/out/0/init-0123456789abcdef.mp4"
                ),
                (
                    "/out/0/1.m4s",
                    2_499_999,
                    0,
                    "/out/0/init-0123456789abcdef.mp4"
                ),
                (
                    "/out/0/2.m4s",
                    6_500_000,
                    1,
                    "/out/0/init-00000000000000ff.mp4"
                ),
            ]
        );
    }

    fn selection(name: Option<&str>, language: Option<&str>, codecs: &[&str]) -> SelectionRecord {
        SelectionRecord {
            variant: VariantRecord {
                key: VariantKey::Stable {
                    id: "v".into(),
                    audio_group: Some("source-group".into()),
                    occurrence: 0,
                },
                bandwidth: Some(2_000_000),
                resolution: Some(Resolution {
                    width: 1280,
                    height: 720,
                }),
                codecs: codecs.iter().map(|c| (*c).to_owned()).collect(),
            },
            muxed_audio: false,
            embedded_audio: Vec::new(),
            audio: vec![rendition("a", name, language, false)],
            subtitles: Vec::new(),
        }
    }

    fn rendition(
        id: &str,
        name: Option<&str>,
        language: Option<&str>,
        forced: bool,
    ) -> RenditionRecord {
        RenditionRecord {
            key: RenditionKey::Stable {
                id: id.into(),
                occurrence: 0,
            },
            name: name.map(str::to_owned),
            language: language.map(str::to_owned),
            default: false,
            forced,
        }
    }

    /// 两条音频、两条字幕：轨号即目录，音频都没标默认时第一条为默认，同名的加序号，字幕写 FORCED。
    #[test]
    fn master_playlist_lists_every_rendition() {
        let mut record = selection(Some("English"), Some("en"), &["avc1.64001f"]);
        record
            .audio
            .push(rendition("b", Some("English"), Some("en"), false));
        record.subtitles = vec![
            rendition("s1", None, Some("zh-Hans"), false),
            rendition("s2", None, None, true),
        ];
        let text = master_playlist(&record, 1);
        let Ok(Playlist::Master(master)) = parse(&text, &url()) else {
            panic!("应为主播放列表：{text}");
        };
        assert_eq!(master.variants[0].subtitles.as_deref(), Some("subs"));
        // (组, 名称, 语言, 默认, 强制, 地址的路径)
        type Row<'a> = (&'a str, &'a str, Option<&'a str>, bool, bool, &'a str);
        let seen: Vec<Row<'_>> = master
            .renditions
            .iter()
            .map(|r| {
                (
                    r.group.as_str(),
                    r.name.as_deref().unwrap(),
                    r.language.as_deref(),
                    r.default,
                    r.forced,
                    r.uri.as_ref().unwrap().path(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (
                    "audio",
                    "English",
                    Some("en"),
                    true,
                    false,
                    "/out/1/index.m3u8"
                ),
                (
                    "audio",
                    "English (2)",
                    Some("en"),
                    false,
                    false,
                    "/out/2/index.m3u8"
                ),
                (
                    "subs",
                    "zh-Hans",
                    Some("zh-Hans"),
                    false,
                    false,
                    "/out/3/index.m3u8"
                ),
                ("subs", "subs2", None, false, true, "/out/4/index.m3u8"),
            ]
        );
    }

    #[test]
    fn master_playlist_round_trips_through_the_parser() {
        let key = selection(Some("中文"), Some("zh"), &["avc1.64001f", "mp4a.40.2"]);
        let Ok(Playlist::Master(master)) = parse(&master_playlist(&key, 2_500_000), &url()) else {
            panic!("应为主播放列表");
        };
        let variant = &master.variants[0];
        assert_eq!(variant.uri.path(), "/out/0/index.m3u8");
        assert_eq!(variant.bandwidth, Some(2_500_000));
        assert_eq!(variant.codecs, ["avc1.64001f", "mp4a.40.2"]);
        assert_eq!(variant.audio.as_deref(), Some("audio"));
        let audio = &master.renditions[0];
        assert_eq!(audio.uri.as_ref().unwrap().path(), "/out/1/index.m3u8");
        assert_eq!(
            (
                audio.group.as_str(),
                audio.name.as_deref(),
                audio.language.as_deref()
            ),
            ("audio", Some("中文"), Some("zh"))
        );
        assert!(audio.default);

        // 带引号的名称与编码写不进带引号的字符串：名称改用语言，编码不写
        let odd = selection(Some("a\"b"), Some("en"), &["avc1\"x"]);
        let Ok(Playlist::Master(master)) = parse(&master_playlist(&odd, 1), &url()) else {
            panic!("应为主播放列表");
        };
        assert_eq!(master.renditions[0].name.as_deref(), Some("en"));
        assert!(master.variants[0].codecs.is_empty());
    }

    #[test]
    fn only_fmp4_followed_by_segments_without_init_is_rejected() {
        assert!(check_layout(&[vec![false, true], vec![true, true]]).is_ok());
        assert!(check_layout(&[vec![true], vec![true]]).is_ok());
        let rejected = check_layout(&[vec![false, true], vec![true, true], vec![true, false]]);
        assert!(
            matches!(
                rejected,
                Err(Error::Unsupported(Unsupported::Hls(
                    HlsUnsupported::MixedInit { track: 1 }
                )))
            ),
            "{rejected:?}"
        );
    }

    #[test]
    fn only_names_written_by_the_library_are_recognized() {
        for name in [
            "index.m3u8",
            "init-0123456789abcdef.mp4",
            "0.ts",
            "12.m4s",
            "3.eac3",
        ] {
            assert!(is_track_file_name(name), "{name}");
        }
        for name in [
            "index.m3u8.part",
            "init-xyz.mp4",
            "01.ts",
            "1.mp4",
            "a.ts",
            ".ts",
            "1",
            "notes.txt",
        ] {
            assert!(!is_track_file_name(name), "{name}");
        }
    }
}
