//! 解析来源：拉取播放列表；是主播放列表时选轨，再拉取所选变体、音频与字幕 rendition 的媒体播放列表。

use crate::rules::{SelectionContext, duration};
use std::collections::HashMap;
use std::sync::Arc;

use futures_util::StreamExt;
use hs_m3u8_dash::{Presentation, looks_like_mpd};
use hs_m3u8_hls::{
    self as hls, CodecKind, MasterPlaylist, MediaPlaylist, Playlist, Preference, Renditions,
    Segment, Selection, renditions,
};
use hs_m3u8_remux::{Streams, language_aliases};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::dash::{DashTrack, SharedManifest};
use crate::hooks::{HookKind, Hooks, Purpose, run_hook};
use crate::http::{Http, Permit, Response};
use crate::info::{SubtitleFormat, SubtitleProblem, SubtitleSupport};
use crate::request::Source;
use crate::selection::{AudioStreams, SelectionRecord};
use crate::{Error, Unsupported, dash};

/// 拉到并解析的清单。
pub(crate) enum Manifest {
    Hls(Playlist),
    Dash(Box<Presentation>),
}

/// 解析得到的一条轨：媒体播放列表的地址与首次拉到的内容。轨号见 [`crate::Selected`]。
#[derive(Clone)]
pub(crate) struct ResolvedTrack {
    pub url: Url,
    pub playlist: MediaPlaylist,
    /// 来源是 DASH 时有：直播靠它刷新
    pub dash: Option<DashTrack>,
}

/// 解析结果。
pub(crate) struct Resolved {
    pub tracks: Vec<ResolvedTrack>,
    /// 来源是主播放列表时为它与其中所选的轨；来源本身是媒体播放列表时为 None
    pub master: Option<Chosen>,
    /// 见 [`crate::JobRequest::audio_only`]
    pub audio_only: bool,
    /// 见 [`crate::Target::Subtitles`]
    pub subtitle_only: bool,
    pub audio_streams: AudioStreams,
}

/// 解析模式：普通下载、仅下字幕或给已有成品补轨（均保证不拉取不需要的视频媒体播放列表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolveMode {
    Normal {
        audio_only: bool,
    },
    SubtitleOnly,
    /// 给已有成品补轨：绝不拉取变体视频轨；按需拉取选中的独立音轨与字幕轨
    Supplement {
        audio: bool,
        subtitles: bool,
    },
}

/// 主播放列表与其中所选的轨。
pub(crate) struct Chosen {
    pub periods: Vec<crate::PeriodInfo>,
    pub playlist: MasterPlaylist,
    /// 最终所选：自动选到而下不了的字幕已去掉
    pub selection: Selection,
    /// 记进任务目录的选轨
    pub record: SelectionRecord,
    /// 读过媒体播放列表的字幕能不能下，按字幕的位置（口径同 [`hls::RenditionChoice::Index`]）：开始任务时为选到的，探测
    /// 时为所选变体字幕组里的全部
    pub subtitle_support: Vec<(usize, SubtitleSupport)>,
    /// 选到而没选上的字幕的位置，按选的顺序：自动选到而格式不支持的，探测时另有读不了的与点名而格式不支持的
    pub skipped_subtitles: Vec<usize>,
}

impl Resolved {
    /// 记进任务目录的选轨；来源本身是媒体播放列表时为 None。
    pub(crate) fn selection_record(&self) -> Option<SelectionRecord> {
        self.master.as_ref().map(|m| m.record.clone())
    }

    /// 有任一条音视频轨的播放列表没有 EXT-X-ENDLIST 即为直播；仅下字幕时看各字幕轨；其余情形字幕播放列表写没写不算。
    pub(crate) fn is_live(&self) -> bool {
        if self.subtitle_only {
            return self.tracks.iter().any(|t| !t.playlist.ended);
        }
        self.tracks
            .iter()
            .zip(self.streams())
            .any(|(t, streams)| streams != Streams::Subtitles && !t.playlist.ended)
    }

    /// 各轨的取流方式。
    pub(crate) fn streams(&self) -> Vec<Streams> {
        self.audio_streams.streams(
            self.master.as_ref().map(|m| &m.record),
            self.audio_only,
            self.subtitle_only,
        )
    }
}

/// 读哪些字幕的媒体播放列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubtitleScope {
    /// 只读选到的（开始任务）
    Selected,
    /// 所选变体字幕组里的全部（探测）
    Group,
}

pub(crate) async fn list_tracks(
    http: &Http,
    source: &Source,
) -> Result<Option<crate::MasterInfo>, Error> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let first = load_playlist(
        http,
        &source.hooks,
        &source.url,
        source.rules.period.as_ref(),
        Attempts::Retrying,
        &cancel,
    )
    .await?;
    let (playlist, mut dash) = match first {
        Manifest::Hls(Playlist::Media(media)) => {
            source.rules.single(&media)?;
            return Ok(None);
        }
        Manifest::Hls(Playlist::Master(master)) => {
            source.rules.hls()?;
            (master, None)
        }
        Manifest::Dash(p) => {
            let p = source.rules.dash(*p)?;
            (p.master.clone(), Some(p))
        }
    };
    if source.rules.needs_duration() {
        return Err(Error::InvalidInput(
            "轨道时长条件需要读取分片列表，请使用 probe".into(),
        ));
    }
    let context = SelectionContext::new(dash.as_ref(), &source.rules);
    let selection = source.rules.choose(
        &playlist,
        &with_language_aliases(&source.preference),
        &context,
    )?;
    if let Some(p) = dash.as_mut() {
        source.rules.align_selection(p, &selection)?;
    }
    let record = SelectionRecord::of(&selection, &playlist);
    Ok(Some(crate::MasterInfo::of(&Chosen {
        periods: dash.iter().flat_map(Presentation::periods).collect(),
        playlist,
        selection,
        record,
        subtitle_support: vec![],
        skipped_subtitles: vec![],
    })))
}

/// 拉取来源并选轨。`recorded` 为任务目录记录的选轨：有记录时按它找回同一条轨，不按偏好重新选，记录原样沿用；
/// 主播放列表里找不到它时为 `Ok(None)`。`mode` 决定拉取哪些轨。
pub(crate) async fn resolve(
    http: &Http,
    source: &Source,
    recorded: Option<&SelectionRecord>,
    mode: ResolveMode,
    scope: SubtitleScope,
    cancel: &CancellationToken,
) -> Result<Option<Resolved>, Error> {
    let first = load_playlist(
        http,
        &source.hooks,
        &source.url,
        source.rules.period.as_ref(),
        Attempts::Retrying,
        cancel,
    )
    .await?;
    resolve_playlist(http, source, first, recorded, mode, scope, cancel).await
}

/// 同 [`resolve`]，来源的播放列表已拉到并解析为 `first`。
///
/// 字幕：开始任务时（[`SubtitleScope::Selected`]）选到的拉不到或播放列表不能用，报那次的错误（外部故障如实上抛）；格式不
/// 支持（见 [`subtitle_format`]）时，点名的（[`Renditions::These`]）与记录里的报 [`Unsupported::SubtitleFormat`]，自动选到
/// 的（[`Renditions::Default`]、[`Renditions::All`]）去掉，记在 [`Chosen::skipped_subtitles`]。探测时
/// （[`SubtitleScope::Group`]）高级规则选中的字幕失败时返回原错误，其余字幕的问题不让探测失败：选到而读不了或格式不支持的（点名的也是）去掉、记下；能不能下都记
/// 在 [`Chosen::subtitle_support`]。
pub(crate) async fn resolve_playlist(
    http: &Http,
    source: &Source,
    first: Manifest,
    recorded: Option<&SelectionRecord>,
    mode: ResolveMode,
    scope: SubtitleScope,
    cancel: &CancellationToken,
) -> Result<Option<Resolved>, Error> {
    let audio_streams = AudioStreams::from(&source.preference.audio);
    let mut reader = TrackReader {
        http,
        hooks: &source.hooks,
        manifest: None,
        cache: HashMap::new(),
        cancel,
    };
    let (want_variant, want_audio, want_subtitles, base_audio_only, subtitle_only) = match mode {
        ResolveMode::Normal { audio_only } => (true, true, true, audio_only, false),
        ResolveMode::SubtitleOnly => (false, false, true, false, true),
        ResolveMode::Supplement { audio, subtitles } => {
            (false, audio, subtitles, audio, !audio && subtitles)
        }
    };
    let (master, mut dash) = match first {
        Manifest::Hls(Playlist::Media(playlist)) => {
            if matches!(mode, ResolveMode::Supplement { .. }) {
                return Err(Error::InvalidInput(
                    "对已有成品补轨需要包含独立音轨或字幕轨的主播放列表或 DASH 清单".into(),
                ));
            }
            source.rules.single(&playlist)?;
            if recorded.is_none()
                && matches!(source.preference.variant, hls::VariantChoice::Matching(_))
            {
                return Err(hls::SelectError::VariantNotFound.into());
            }
            return Ok(Some(Resolved {
                tracks: vec![ResolvedTrack {
                    url: source.url.clone(),
                    playlist,
                    dash: None,
                }],
                master: None,
                audio_only: base_audio_only,
                subtitle_only,
                audio_streams,
            }));
        }
        Manifest::Hls(Playlist::Master(master)) => {
            source.rules.hls()?;
            (master, None)
        }
        Manifest::Dash(presentation) => {
            let p = source.rules.dash(*presentation)?;
            (p.master.clone(), Some(p))
        }
    };
    let mut context = SelectionContext::new(dash.as_ref(), &source.rules);
    let audio_only = !subtitle_only && (base_audio_only || context.audio_variants);
    let previous = match recorded {
        Some(record) => match record.find(&master, audio_only) {
            Some(s) => Some(s),
            None => return Ok(None),
        },
        None => None,
    };
    if source.rules.needs_duration() {
        for url in source.rules.duration_urls(
            &master,
            previous.as_ref(),
            &source.preference,
            &context,
            want_variant,
            want_audio,
        )? {
            let us = if let Some(p) = dash.as_mut() {
                match source.rules.align(p, &[&url]) {
                    Ok(()) => (),
                    Err(Error::Select(e @ hls::SelectError::Unmatched { .. }))
                        if previous.is_none() =>
                    {
                        context.rejected.insert(url, e.to_string());
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let track = p.track(&url).expect("时长候选来自同一份 MPD");
                duration(&dash::media(http, p, &track, Attempts::Retrying, cancel).await?)
            } else {
                let track = reader.read(&url).await?;
                let us = duration(&track.playlist);
                reader.cache.insert(url.clone(), track);
                us
            };
            if let Some(us) = us {
                context.durations.insert(url, us);
            }
        }
    }
    let mut selection = match previous {
        Some(s) => {
            source.rules.verify(&master, &s, &context)?;
            s
        }
        None => source.rules.choose(
            &master,
            &with_language_aliases(&source.preference),
            &context,
        )?,
    };
    if !want_audio {
        selection.audio.clear();
        selection.muxed_audio = false;
        selection.embedded_audio.clear();
    }
    if !want_subtitles {
        selection.subtitles.clear();
    }
    if matches!(mode, ResolveMode::Supplement { .. }) {
        // 补轨模式绝不拉取变体视频流，也不使用混在视频里的音频
        selection.muxed_audio = false;
        selection.embedded_audio.clear();
    }
    let periods = dash.iter().flat_map(Presentation::periods).collect();
    if let Some(mut p) = dash {
        source.rules.align_selection(&mut p, &selection)?;
        reader.manifest = Some(SharedManifest::new(p));
    }
    let strict = source.rules.subtitles.is_some();
    let explicit =
        strict || recorded.is_some() || matches!(source.preference.subtitles, Renditions::These(_));
    let mut tracks = Vec::new();
    let variant =
        (want_variant && (!audio_only || selection.muxed_audio)).then_some(&selection.variant.uri);
    for url in variant
        .into_iter()
        .chain(selection.audio.iter().map(|a| &a.uri))
    {
        tracks.push(reader.read(url).await?);
    }

    let read = read_subtitles(&reader, &master, &selection, scope).await?;
    let mut kept = Vec::new();
    let mut skipped_subtitles = Vec::new();
    let mut subtitle_support = Vec::new();
    for subtitle in read {
        let (support, usable) = classify(subtitle.read, &selection.variant.codecs);
        if subtitle.selected {
            match (usable, &support) {
                (Ok(track), _) => {
                    kept.push(subtitle.index);
                    tracks.push(track);
                }
                (Err(Some(error)), _) if strict || scope == SubtitleScope::Selected => {
                    return Err(error);
                }
                (Err(_), SubtitleSupport::Unsupported(format))
                    if strict || explicit && scope == SubtitleScope::Selected =>
                {
                    return Err(Error::Unsupported(Unsupported::SubtitleFormat {
                        url: Box::new(subtitle.url),
                        format: format.clone(),
                    }));
                }
                (Err(_), _) => skipped_subtitles.push(subtitle.index),
            }
        }
        subtitle_support.push((subtitle.index, support));
    }
    selection.subtitles.retain(|s| kept.contains(&s.index));
    if subtitle_only && selection.subtitles.is_empty() {
        return Err(Error::InvalidInput("来源中没有可用的字幕轨".into()));
    }
    // 多条轨道同时匹配时，后续 Period 需要分配互不重复的 Representation。
    if context.dash && source.rules.needs_duration() {
        for track in &tracks {
            if let Some(us) = duration(&track.playlist) {
                context.durations.insert(track.url.clone(), us);
            }
        }
        source.rules.verify(&master, &selection, &context)?;
    }
    let record = match recorded {
        Some(record) => record.clone(),
        None => SelectionRecord::of(&selection, &master),
    };
    Ok(Some(Resolved {
        tracks,
        master: Some(Chosen {
            periods,
            playlist: master,
            selection,
            record,
            subtitle_support,
            skipped_subtitles,
        }),
        audio_only,
        subtitle_only,
        audio_streams,
    }))
}

/// 读主播放列表里各轨的分片。
struct TrackReader<'a> {
    http: &'a Http,
    hooks: &'a Arc<dyn Hooks>,
    /// 来源是 DASH 时为它：各轨都在这一份里；HLS 的各有媒体播放列表，要另拉
    manifest: Option<Arc<SharedManifest>>,
    cache: HashMap<Url, ResolvedTrack>,
    cancel: &'a CancellationToken,
}

impl TrackReader<'_> {
    async fn read(&self, url: &Url) -> Result<ResolvedTrack, Error> {
        if let Some(track) = self.cache.get(url) {
            return Ok(track.clone());
        }
        let (dash, playlist) = match &self.manifest {
            Some(manifest) => {
                let (track, playlist) = manifest.read(self.http, url, self.cancel).await?;
                (Some(track), playlist)
            }
            None => {
                let retrying = Attempts::Retrying;
                let playlist = fetch_media(self.http, self.hooks, url, retrying, self.cancel);
                (None, playlist.await?)
            }
        };
        Ok(ResolvedTrack {
            url: url.clone(),
            playlist,
            dash,
        })
    }
}

/// `preference` 里按语言选的（[`Renditions::Languages`]、[`Renditions::FirstLanguage`]）补上各语言的其他写法：来源写两字母
/// 还是三字母代码都选得到。
fn with_language_aliases(preference: &Preference) -> Preference {
    let aliases =
        |languages: &[String]| languages.iter().flat_map(|l| language_aliases(l)).collect();
    let expand = |renditions: &Renditions| match renditions {
        Renditions::Languages(languages) => Renditions::Languages(aliases(languages)),
        Renditions::FirstLanguage(languages) => Renditions::FirstLanguage(aliases(languages)),
        other => other.clone(),
    };
    Preference {
        variant: preference.variant.clone(),
        audio: expand(&preference.audio),
        subtitles: expand(&preference.subtitles),
    }
}

/// 同时拉取的字幕媒体播放列表数：字幕组常有几十种语言，一起发会被限流。
const SUBTITLE_PLAYLISTS_AT_ONCE: usize = 4;

/// 读过的一条字幕的媒体播放列表。
struct ReadSubtitle {
    /// 第几个字幕 rendition（口径同 [`hls::RenditionChoice::Index`]）
    index: usize,
    url: Url,
    /// 是选到的（否则是探测时顺带读的组里其余的）
    selected: bool,
    read: Result<ResolvedTrack, Error>,
}

/// 拉取选到的字幕的媒体播放列表（按选的顺序），探测时（[`SubtitleScope::Group`]）再加上所选变体字幕组里其余有 URI 的，
/// 至多 [`SUBTITLE_PLAYLISTS_AT_ONCE`] 个同时。各自的失败随结果返回，只有取消中止。
async fn read_subtitles(
    reader: &TrackReader<'_>,
    master: &MasterPlaylist,
    selection: &Selection,
    scope: SubtitleScope,
) -> Result<Vec<ReadSubtitle>, Error> {
    let mut wanted: Vec<(usize, Url, bool)> = selection
        .subtitles
        .iter()
        .map(|s| (s.index, s.uri.clone(), true))
        .collect();
    if scope == SubtitleScope::Group
        && let Some(group) = &selection.variant.subtitles
    {
        for (index, rendition) in renditions(master, hls::RenditionKind::Subtitles) {
            if rendition.group == *group
                && !wanted.iter().any(|(i, _, _)| *i == index)
                && let Some(uri) = &rendition.uri
            {
                wanted.push((index, uri.clone(), false));
            }
        }
    }
    let reads =
        futures_util::stream::iter(wanted.into_iter().map(|(index, url, selected)| async move {
            let read = reader.read(&url).await;
            ReadSubtitle {
                index,
                url,
                selected,
                read,
            }
        }))
        .buffered(SUBTITLE_PLAYLISTS_AT_ONCE)
        .collect::<Vec<_>>()
        .await;
    if reads
        .iter()
        .any(|r| matches!(r.read, Err(Error::Cancelled)))
    {
        return Err(Error::Cancelled);
    }
    Ok(reads)
}

/// 字幕的媒体播放列表表明它是本库不处理的格式时为它：图形字幕（IMSC 的图形配置，编码写作 `im1i`、`im2i`），分片地址的扩展名是
/// 别的字幕文件的。`codecs` 为所选变体的 CODECS。
fn subtitle_format(playlist: &MediaPlaylist, codecs: &[String]) -> Option<SubtitleFormat> {
    let fmp4 = playlist.segments.iter().any(|s| s.init.is_some());
    let subtitles = codecs
        .iter()
        .filter(|c| CodecKind::of(c) == CodecKind::Subtitles);
    if fmp4 && subtitles.clone().any(|c| hls::is_image_subtitle(c)) {
        return Some(SubtitleFormat::Fmp4 {
            codecs: subtitles.cloned().collect(),
        });
    }
    const OTHERS: [&str; 6] = ["srt", "ass", "ssa", "scc", "sup", "sub"];
    playlist.segments.iter().find_map(|s| {
        let name = s.uri.path_segments()?.next_back()?;
        let (_, extension) = name.rsplit_once('.')?;
        let extension = extension.to_ascii_lowercase();
        OTHERS
            .contains(&extension.as_str())
            .then(|| SubtitleFormat::Extension(format!(".{extension}")))
    })
}

/// 读过的一条字幕能不能下，与能下时它的媒体播放列表；读不了时另带那次的错误（开始任务时照原样上抛），格式不支持时没有。
/// `codecs` 为所选变体的 CODECS。读不了的原因：拉不到的保留可否重试（见 [`crate::FetchFailure`]），其余（播放列表写坏、
/// 用了不支持的特性、回调出错等）为错误说明。
fn classify(
    read: Result<ResolvedTrack, Error>,
    codecs: &[String],
) -> (SubtitleSupport, Result<ResolvedTrack, Option<Error>>) {
    match read {
        Ok(track) => match subtitle_format(&track.playlist, codecs) {
            Some(format) => (SubtitleSupport::Unsupported(format), Err(None)),
            None => (SubtitleSupport::Supported, Ok(track)),
        },
        Err(error) => {
            let problem = match error.missable() {
                Some(failure) => SubtitleProblem::Fetch(failure),
                None => SubtitleProblem::Unusable(error.to_string()),
            };
            (SubtitleSupport::Unreadable(problem), Err(Some(error)))
        }
    }
}

/// 拉取播放列表的请求失败时再不再试。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Attempts {
    /// 可重试的失败按重试策略退避后再试（开始任务时）
    Retrying,
    /// 只发一次请求（刷新直播播放列表）：失败交给录制循环，按刷新的节奏再刷新，原因即时放进进度
    Once,
}

/// 拉取并解析媒体播放列表（刷新直播播放列表也用它）。
pub(crate) async fn fetch_media(
    http: &Http,
    hooks: &Arc<dyn Hooks>,
    url: &Url,
    attempts: Attempts,
    cancel: &CancellationToken,
) -> Result<MediaPlaylist, Error> {
    match load_playlist(http, hooks, url, None, attempts, cancel).await? {
        Manifest::Hls(Playlist::Media(media)) => Ok(media),
        Manifest::Hls(Playlist::Master(_)) | Manifest::Dash(_) => Err(Error::NotMediaPlaylist {
            url: Box::new(url.clone()),
        }),
    }
}

/// 拉取并解析 DASH 清单，失败不重试：刷新直播用。
pub(crate) async fn fetch_dash(
    http: &Http,
    hooks: &Arc<dyn Hooks>,
    url: &Url,
    cancel: &CancellationToken,
) -> Result<Presentation, Error> {
    match load_playlist(http, hooks, url, None, Attempts::Once, cancel).await? {
        Manifest::Dash(presentation) => Ok(*presentation),
        Manifest::Hls(_) => Err(Error::Playlist {
            url: Box::new(url.clone()),
            cause: Box::new(hls::Malformed::NotAPlaylist),
        }),
    }
}

/// 拉取播放列表，经 `on_playlist` 回调后解析；相对地址按重定向之后的最终地址解析。
async fn load_playlist(
    http: &Http,
    hooks: &Arc<dyn Hooks>,
    url: &Url,
    period: Option<&crate::TrackRule>,
    attempts: Attempts,
    cancel: &CancellationToken,
) -> Result<Manifest, Error> {
    let (purpose, permit) = (Purpose::Playlist, Permit::Exempt);
    let response = match attempts {
        Attempts::Retrying => http.get(purpose, url, None, permit, cancel).await?,
        Attempts::Once => http.get_once(purpose, url, None, permit, cancel).await?,
    };
    parse_playlist(hooks, response, period).await
}

/// 解析拉到的播放列表（HLS 的，或 DASH 的 MPD），先经 `on_playlist` 回调；相对地址按重定向之后的地址解析。
pub(crate) async fn parse_playlist(
    hooks: &Arc<dyn Hooks>,
    response: Response,
    period: Option<&crate::TrackRule>,
) -> Result<Manifest, Error> {
    let Response {
        url: final_url,
        server_time,
        body,
    } = response;
    let hook_url = final_url.clone();
    let (body, rewritten) = run_hook(hooks, HookKind::Playlist, move |hooks| {
        let rewritten = hooks.on_playlist(&hook_url, &body)?;
        Ok((body, rewritten))
    })
    .await?;
    let malformed = |cause| Error::Playlist {
        url: Box::new(final_url.clone()),
        cause: Box::new(cause),
    };
    let content = rewritten.as_deref().map_or(&body[..], str::as_bytes);
    if looks_like_mpd(content) {
        let text = std::str::from_utf8(content).map_err(|e| match e.error_len() {
            None => Error::Incomplete {
                url: Box::new(final_url.clone()),
            },
            Some(_) => malformed(hls::Malformed::NotUtf8),
        })?;
        let p = crate::TrackRules::parse_dash(period, text, &final_url, server_time)?;
        return Ok(Manifest::Dash(Box::new(p)));
    }
    let parsed = match &rewritten {
        Some(text) => hls::parse(text, &final_url),
        None => hls::parse_bytes(&body, &final_url),
    };
    parsed.map(Manifest::Hls).map_err(|e| match e {
        hls::Error::Malformed(cause) => malformed(cause),
        hls::Error::Truncated => Error::Incomplete {
            url: Box::new(final_url.clone()),
        },
        hls::Error::Unsupported { line, what } => {
            let url = Box::new(final_url.clone());
            Error::Unsupported(match what {
                hls::Feature::Encryption(what) => Unsupported::Encryption { url, line, what },
                hls::Feature::IFramesOnly => Unsupported::IFramesOnly { url, line },
                hls::Feature::DeltaUpdate => Unsupported::DeltaUpdate { url, line },
            })
        }
    })
}

/// `segments` 里有没标 EXT-X-GAP 的分片或它的 init 段加密而所用的 EXT-X-KEY 没写 URI：没有自定义 key 就取不到 key。
pub(crate) fn key_without_uri<'a>(segments: impl IntoIterator<Item = &'a Segment>) -> bool {
    segments.into_iter().filter(|s| !s.gap).any(|s| {
        s.key.as_ref().is_some_and(|k| k.uri.is_none())
            || s.init
                .as_ref()
                .and_then(|i| i.key.as_ref())
                .is_some_and(|k| k.uri.is_none())
    })
}

/// 收下播放列表 `url`（开始任务、录制中刷新）时核对它的分片 `segments` 取得到 key（见 [`key_without_uri`]），
/// `custom_key` 为请求给了自定义 key；取不到时报 [`Unsupported::KeyWithoutUri`]。
pub(crate) fn require_key_uris<'a>(
    url: &Url,
    segments: impl IntoIterator<Item = &'a Segment>,
    custom_key: bool,
) -> Result<(), Error> {
    if !custom_key && key_without_uri(segments) {
        return Err(Error::Unsupported(Unsupported::KeyWithoutUri(Box::new(
            url.clone(),
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 来源写三字母代码，按两字母代码也选得到。
    #[test]
    fn languages_are_found_in_any_code_form() {
        let text = "#EXTM3U\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",LANGUAGE=\"eng\",DEFAULT=YES,URI=\"en\"\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"zh\",LANGUAGE=\"chi\",URI=\"zh\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"a\"\nv\n";
        let url = Url::parse("https://example.com/master.m3u8").unwrap();
        let Ok(Playlist::Master(master)) = hls::parse(text, &url) else {
            panic!("应为主播放列表");
        };
        let preference = Preference {
            audio: Renditions::FirstLanguage(vec!["zh".into()]),
            ..Preference::default()
        };
        let selection = hls::select(&master, &with_language_aliases(&preference)).unwrap();
        assert_eq!(selection.audio[0].index, 1);
    }
}
