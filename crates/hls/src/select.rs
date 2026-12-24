//! 选轨：从主播放列表里选出要下载的视频变体，以及它引用的组里的音频与字幕 rendition。

use crate::{
    CodecKind, MasterPlaylist, Rendition, RenditionKey, RenditionKind, Variant, VariantKey,
    codec_family,
};

/// 调用方对选轨的要求；默认取最高画质的变体、其音频组里的默认音频，不要字幕。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preference {
    pub variant: VariantChoice,
    /// 所选变体或其音频组（AUDIO 属性）里取哪些音频
    pub audio: Renditions,
    /// 所选变体的字幕组（SUBTITLES 属性）里取哪些字幕
    pub subtitles: Renditions,
}

impl Default for Preference {
    fn default() -> Self {
        Preference {
            variant: VariantChoice::Best,
            audio: Renditions::Default,
            subtitles: Renditions::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum VariantChoice {
    /// 画质最高者：确定是纯音频的变体（写了 CODECS 且全是音频或字幕编码）在有别的变体时不考虑；其余各变体都写了
    /// RESOLUTION 时取分辨率最高、同分辨率取带宽最高，有没写的（分辨率比不了）时取带宽最高；都相同时取靠后的
    #[default]
    Best,
    /// `MasterPlaylist::variants` 中的下标；只对同一份主播放列表有效，之后拉到的增删重排了变体时选到的是别的
    Index(usize),
    /// 身份相同的变体（见 [`VariantKey`]）：之后拉到的主播放列表增删重排了变体，也选到同一个
    Matching(VariantKey),
    /// 按画质上限与取向选
    Preferred(VariantPreference),
}

/// 选变体的画质上限与取向；纯音频的变体同 [`VariantChoice::Best`]，在有别的变体时不考虑。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VariantPreference {
    /// 分辨率短边的上限，像素（如 1080；竖屏视频也按短边比）。写了 RESOLUTION 的都超过时取其中短边最小的；有写了的就不考
    /// 虑没写的，都没写时不起作用。None 为不限
    pub max_height: Option<u32>,
    pub order: VariantOrder,
}

/// 同一分辨率的变体怎样取舍；分辨率高的总在前。有没写 RESOLUTION 的（分辨率比不了）时都只比带宽。都相同时取靠后的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VariantOrder {
    /// 先帧率超过 30 的，再带宽高的；没写 FRAME-RATE 的当作不超过（RFC 8216 4.3.4.2 建议超过的写出来）
    #[default]
    Quality,
    /// 先 H.264 的，再 SDR 的，然后同 [`VariantOrder::Quality`]
    Compatibility,
}

/// 一类 rendition（音频或字幕）选哪些，除 [`Renditions::Muxed`] 外在所选变体引用的组里找。只有按下标或身份逐个指定
/// 才选得到 [`Rendition::alternate`] 的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Renditions {
    /// 一个也不要。音频为它时只取视频（变体里混着的音频也不要）
    None,
    /// 组里 DEFAULT=YES 的；音频没有时取组里第一个，字幕没有时不选。变体没有引用这类组、或引用的组在主播放列表里一条也
    /// 没有时：音频用变体里混着的，字幕不选
    Default,
    /// 仅用于音频。取变体内第几路音频（按输入顺序从 0 起），不选独立音频。序号在合并时核对
    Muxed(usize),
    /// 组里全部，按出现顺序；用变体内音频时合并其中全部音频
    All,
    /// 组里语言是其中任一种的都要，按出现顺序；一条也没有时，音频同 [`Renditions::Default`]，字幕不选。`zh` 也匹配
    /// `zh-Hans`，反过来不匹配；不分大小写。至少一项，空的报 [`SelectError::NoChoices`]
    Languages(Vec<String>),
    /// 按次序取组里第一种有的语言，只要一条：同一语言里不是强制字幕的优先，再是 DEFAULT=YES 的，再是靠前的；
    /// 都没有时同 [`Renditions::Languages`]
    FirstLanguage(Vec<String>),
    /// 逐个指定，按给出的顺序成轨；两项选到同一条时报 [`SelectError::Duplicate`]。至少一项，空的报
    /// [`SelectError::NoChoices`]：一条也不要用 [`Renditions::None`]
    These(Vec<RenditionChoice>),
}

/// 指定一条音频或字幕 rendition。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenditionChoice {
    /// 组内第一个 LANGUAGE 与它相同（不区分大小写）的；引用的组在主播放列表里一条也没有时报
    /// [`SelectError::LanguageNotFound`]（`available` 为空）。变体没有引用音频组时音频的不起作用（用变体里混着的）；没有
    /// 引用字幕组时字幕的报 [`SelectError::NoGroup`]
    Language(String),
    /// 主播放列表里第几个这类 rendition（音频只数 TYPE=AUDIO 的，字幕只数 TYPE=SUBTITLES 的，按出现顺序，从 0 起）；
    /// 须在所选变体的组里。只对同一份主播放列表有效，同 [`VariantChoice::Index`]
    Index(usize),
    /// 所选变体的组里身份相同的（见 [`RenditionKey`]）
    Matching(RenditionKey),
}

/// 选轨结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// 所选变体在 `MasterPlaylist::variants` 中的下标
    pub variant_index: usize,
    pub variant: Variant,
    /// 用变体流里混着的音频：指定 [`Renditions::Muxed`]，或音频不为 [`Renditions::None`] 且变体没有引用音频组、引用的组在主播放列表里没有一条，或选中
    /// 的音频里有没写 URI 的
    pub muxed_audio: bool,
    /// 所选音频里没有 URI 的声明，按选的顺序，序号同 [`RenditionChoice::Index`]
    pub embedded_audio: Vec<usize>,
    /// 选中的、有独立媒体播放列表的音频，按选的顺序
    pub audio: Vec<SelectedRendition>,
    /// 选中的字幕，按选的顺序；都有媒体播放列表（没写 URI 的字幕报 [`SelectError::SubtitlesWithoutUri`]）
    pub subtitles: Vec<SelectedRendition>,
}

/// 选中的一条有媒体播放列表的 rendition。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRendition {
    /// 主播放列表里第几个这类 rendition，口径同 [`RenditionChoice::Index`]
    pub index: usize,
    /// 该 rendition 的媒体播放列表地址
    pub uri: crate::Url,
    pub rendition: Rendition,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelectError {
    #[error("没有符合条件的{kind}。候选及原因：{}", .candidates.join("；"))]
    Unmatched {
        kind: String,
        candidates: Vec<String>,
    },
    #[error("主播放列表里没有变体")]
    NoVariants,
    #[error("变体下标 {index} 超出范围（共 {count} 个）")]
    VariantIndexOutOfRange { index: usize, count: usize },
    /// 主播放列表里没有身份与 [`VariantChoice::Matching`] 相同的变体
    #[error("主播放列表里没有身份相同的变体")]
    VariantNotFound,
    #[error("{}组 {group} 中没有语言为 {language} 的 rendition，可选：{available:?}", kind_name(*kind))]
    LanguageNotFound {
        kind: RenditionKind,
        group: String,
        language: String,
        available: Vec<String>,
    },
    /// 按 [`RenditionChoice::Index`] 数清单条目，按 [`Renditions::Muxed`] 数输入里的音频流
    #[error("{}下标 {index} 超出范围（共 {count} 个）", kind_name(*kind))]
    IndexOutOfRange {
        kind: RenditionKind,
        index: usize,
        count: usize,
    },
    /// 所选变体引用的组里没有身份与 [`RenditionChoice::Matching`] 相同的（变体没有引用这类组时也是）
    #[error("所选变体的{}组里没有身份相同的", kind_name(*kind))]
    NotFound { kind: RenditionKind },
    /// 按下标指定的 rendition 不在所选变体引用的组里（变体没有引用这类组时 `group` 为 None）
    #[error("第 {index} 个{}不在所选变体的组（{}）里", kind_name(*kind), group.as_deref().unwrap_or("无"))]
    NotInGroup {
        kind: RenditionKind,
        index: usize,
        group: Option<String>,
    },
    /// [`Renditions::These`] 里两项选到了同一条（`index` 口径同 [`RenditionChoice::Index`]）
    #[error("第 {index} 个{}被选了两次", kind_name(*kind))]
    Duplicate { kind: RenditionKind, index: usize },
    /// 按语言点名了字幕，所选变体却没有引用字幕组
    #[error("所选变体没有{}组，按语言点名的找不到", kind_name(*kind))]
    NoGroup { kind: RenditionKind },
    /// [`Renditions::These`]、[`Renditions::Languages`] 或 [`Renditions::FirstLanguage`] 是空的
    #[error("指定{}时一项也没给", kind_name(*kind))]
    NoChoices { kind: RenditionKind },
    #[error("Muxed 只能指定音频")]
    MuxedSubtitles,
    /// 选中的字幕没写 URI（RFC 8216 4.3.4.1 要求 SUBTITLES 必须有）
    #[error("第 {index} 个字幕没有 URI")]
    SubtitlesWithoutUri { index: usize },
}

fn kind_name(kind: RenditionKind) -> &'static str {
    match kind {
        RenditionKind::Audio => "音频",
        RenditionKind::Subtitles => "字幕",
        RenditionKind::Video => "视频",
        RenditionKind::ClosedCaptions => "隐藏字幕",
    }
}

pub fn select(master: &MasterPlaylist, preference: &Preference) -> Result<Selection, SelectError> {
    let variant_index = match &preference.variant {
        &VariantChoice::Index(index) if index < master.variants.len() => index,
        &VariantChoice::Index(index) => {
            return Err(SelectError::VariantIndexOutOfRange {
                index,
                count: master.variants.len(),
            });
        }
        VariantChoice::Matching(key) => key.find(master).ok_or(SelectError::VariantNotFound)?,
        VariantChoice::Best => best_variant(master).ok_or(SelectError::NoVariants)?,
        VariantChoice::Preferred(preference) => {
            preferred_variant(master, preference).ok_or(SelectError::NoVariants)?
        }
    };
    let variant = &master.variants[variant_index];
    // 点名的选项照变体引用的组名找，找不到时报出这个组名；Default 与 All 在组里一条也没有时用混着的音频
    let audio = pick(
        master,
        RenditionKind::Audio,
        variant.audio.as_deref(),
        &preference.audio,
    )?;
    let subtitles = pick(
        master,
        RenditionKind::Subtitles,
        variant.subtitles.as_deref(),
        &preference.subtitles,
    )?;
    let audio_group = listed(master, RenditionKind::Audio, variant.audio.as_deref());
    let muxed_audio = match (&preference.audio, audio_group) {
        (Renditions::None, _) => false,
        (Renditions::Muxed(_), _) | (_, None) => true,
        (_, Some(_)) => audio.iter().any(|(_, r)| r.uri.is_none()),
    };
    let subtitles = subtitles
        .into_iter()
        .map(|(index, rendition)| {
            separate(index, rendition).ok_or(SelectError::SubtitlesWithoutUri { index })
        })
        .collect::<Result<_, _>>()?;
    Ok(Selection {
        variant_index,
        variant: variant.clone(),
        muxed_audio,
        embedded_audio: audio
            .iter()
            .filter_map(|(i, r)| r.uri.is_none().then_some(*i))
            .collect(),
        audio: audio
            .into_iter()
            .filter_map(|(index, rendition)| separate(index, rendition))
            .collect(),
        subtitles,
    })
}

/// 变体引用的 `kind` 类组 `group`；主播放列表里没有一条这一组的 rendition 时（来源写错了组名）为 None。
fn listed<'a>(
    master: &MasterPlaylist,
    kind: RenditionKind,
    group: Option<&'a str>,
) -> Option<&'a str> {
    group.filter(|group| renditions(master, kind).any(|(_, r)| r.group == *group))
}

/// 按 `choice` 从 `group` 组（变体引用的，主播放列表里可以没有这一组）里选出 `kind` 类 rendition，与它们的位置（口径同
/// [`RenditionChoice::Index`]）。变体没有引用音频组时，按语言点名的音频跳过（用混着的音频）。
fn pick<'a>(
    master: &'a MasterPlaylist,
    kind: RenditionKind,
    group: Option<&str>,
    choice: &Renditions,
) -> Result<Vec<(usize, &'a Rendition)>, SelectError> {
    let in_group = || {
        renditions(master, kind)
            .filter(move |(_, r)| Some(r.group.as_str()) == group && !r.alternate)
    };
    let speaks = |rendition: &Rendition, wanted: &str| {
        let found = rendition.language.as_deref();
        found.is_some_and(|found| language_matches(wanted, found))
    };
    let or_default = |picked: Vec<(usize, &'a Rendition)>| {
        if picked.is_empty() && kind == RenditionKind::Audio {
            pick(master, kind, group, &Renditions::Default)
        } else {
            Ok(picked)
        }
    };
    match choice {
        Renditions::Muxed(_) if kind != RenditionKind::Audio => Err(SelectError::MuxedSubtitles),
        Renditions::None | Renditions::Muxed(_) => Ok(Vec::new()),
        Renditions::All => Ok(in_group().collect()),
        Renditions::Default => {
            let default = in_group().find(|(_, r)| r.default);
            Ok(match (default, kind) {
                (Some(found), _) => vec![found],
                (None, RenditionKind::Audio) => in_group().next().into_iter().collect(),
                (None, _) => Vec::new(),
            })
        }
        Renditions::These(choices) if choices.is_empty() => Err(SelectError::NoChoices { kind }),
        Renditions::Languages(languages) | Renditions::FirstLanguage(languages)
            if languages.is_empty() =>
        {
            Err(SelectError::NoChoices { kind })
        }
        Renditions::Languages(languages) => or_default(
            in_group()
                .filter(|(_, r)| languages.iter().any(|wanted| speaks(r, wanted)))
                .collect(),
        ),
        Renditions::FirstLanguage(languages) => or_default(
            languages
                .iter()
                .find_map(|wanted| {
                    in_group()
                        .filter(|(_, r)| speaks(r, wanted))
                        .min_by_key(|(_, r)| (r.forced, !r.default))
                })
                .into_iter()
                .collect(),
        ),
        Renditions::These(choices) => {
            let mut picked: Vec<(usize, &Rendition)> = Vec::with_capacity(choices.len());
            for choice in choices {
                if kind == RenditionKind::Audio
                    && group.is_none()
                    && matches!(choice, RenditionChoice::Language(_))
                {
                    continue;
                }
                let found = one(master, kind, group, choice)?;
                if picked.iter().any(|(index, _)| *index == found.0) {
                    return Err(SelectError::Duplicate {
                        kind,
                        index: found.0,
                    });
                }
                picked.push(found);
            }
            Ok(picked)
        }
    }
}

/// 按 `choice` 指定的一条。
fn one<'a>(
    master: &'a MasterPlaylist,
    kind: RenditionKind,
    group: Option<&str>,
    choice: &RenditionChoice,
) -> Result<(usize, &'a Rendition), SelectError> {
    match choice {
        &RenditionChoice::Index(index) => {
            let (_, rendition) = renditions(master, kind).nth(index).ok_or_else(|| {
                SelectError::IndexOutOfRange {
                    kind,
                    index,
                    count: renditions(master, kind).count(),
                }
            })?;
            if group == Some(rendition.group.as_str()) {
                Ok((index, rendition))
            } else {
                Err(SelectError::NotInGroup {
                    kind,
                    index,
                    group: group.map(str::to_owned),
                })
            }
        }
        RenditionChoice::Matching(key) => group
            .and_then(|group| key.find(master, kind, group))
            .ok_or(SelectError::NotFound { kind }),
        RenditionChoice::Language(_) if group.is_none() => Err(SelectError::NoGroup { kind }),
        RenditionChoice::Language(language) => {
            let group = group.expect("上一分支排除了没有组的");
            let in_group =
                || renditions(master, kind).filter(|(_, r)| r.group == group && !r.alternate);
            in_group()
                .find(|(_, r)| {
                    r.language
                        .as_deref()
                        .is_some_and(|l| l.eq_ignore_ascii_case(language))
                })
                .ok_or_else(|| SelectError::LanguageNotFound {
                    kind,
                    group: group.to_owned(),
                    language: language.to_owned(),
                    available: in_group().filter_map(|(_, r)| r.language.clone()).collect(),
                })
        }
    }
}

/// 各变体与它们的下标；有别的变体时不含确定是纯音频的。
fn candidates(master: &MasterPlaylist) -> Vec<(usize, &Variant)> {
    let all = || master.variants.iter().enumerate();
    let with_video: Vec<(usize, &Variant)> = all().filter(|(_, v)| !audio_only(v)).collect();
    if with_video.is_empty() {
        all().collect()
    } else {
        with_video
    }
}

/// 见 [`VariantPreference`]。
fn preferred_variant(master: &MasterPlaylist, preference: &VariantPreference) -> Option<usize> {
    let mut candidates = candidates(master);
    let height = |v: &Variant| v.resolution.map(|r| r.width.min(r.height));
    if let Some(max) = preference.max_height
        && let Some(lowest) = candidates.iter().filter_map(|(_, v)| height(v)).min()
    {
        candidates.retain(|(_, v)| height(v).is_some_and(|h| h <= max.max(lowest)));
    }
    let comparable = candidates.iter().all(|(_, v)| v.resolution.is_some());
    candidates
        .into_iter()
        .max_by_key(|(_, v)| {
            let compatible = preference.order == VariantOrder::Compatibility;
            let h264 = |codec: &String| matches!(codec_family(codec).as_str(), "avc1" | "avc3");
            let range = v.video_range.as_deref();
            let order = v.resolution.filter(|_| comparable).map(|r| {
                (
                    u64::from(r.width) * u64::from(r.height),
                    compatible && v.codecs.iter().any(h264),
                    compatible && range.is_none_or(|range| range.eq_ignore_ascii_case("SDR")),
                    v.frame_rate.is_some_and(|rate| rate > 30_000),
                )
            });
            (order, v.bandwidth.unwrap_or(0))
        })
        .map(|(index, _)| index)
}

/// 见 [`VariantChoice::Best`]。
fn best_variant(master: &MasterPlaylist) -> Option<usize> {
    let candidates = candidates(master);
    let comparable = candidates.iter().all(|(_, v)| v.resolution.is_some());
    candidates
        .into_iter()
        .max_by_key(|(_, v)| {
            let pixels = v
                .resolution
                .filter(|_| comparable)
                .map_or(0, |r| u64::from(r.width) * u64::from(r.height));
            (pixels, v.bandwidth.unwrap_or(0))
        })
        .map(|(index, _)| index)
}

/// 变体确定是纯音频：写了 CODECS，且列出的都是音频或字幕编码（见 [`CodecKind`]）。没写 CODECS、或有认不出的编码时
/// 不算：可能有视频。
fn audio_only(variant: &Variant) -> bool {
    !variant.codecs.is_empty()
        && variant
            .codecs
            .iter()
            .all(|codec| CodecKind::of(codec) != CodecKind::Video)
}

/// 主播放列表里 `kind` 类的 rendition 与它们的位置（口径同 [`RenditionChoice::Index`]）。
pub fn renditions(
    master: &MasterPlaylist,
    kind: RenditionKind,
) -> impl Iterator<Item = (usize, &Rendition)> {
    master
        .renditions
        .iter()
        .filter(move |r| r.kind == kind)
        .enumerate()
}

/// 语言标签 `found` 以 `wanted` 的各段开头（RFC 4647 3.3.1 的基本过滤）。
fn language_matches(wanted: &str, found: &str) -> bool {
    let subtags =
        |tag: &str| -> Vec<String> { tag.split(['-', '_']).map(str::to_ascii_lowercase).collect() };
    subtags(found).starts_with(&subtags(wanted))
}

/// 有独立媒体播放列表时为它；没有 URI 的 rendition 混在变体流里。
fn separate(index: usize, rendition: &Rendition) -> Option<SelectedRendition> {
    rendition.uri.clone().map(|uri| SelectedRendition {
        index,
        uri,
        rendition: rendition.clone(),
    })
}
