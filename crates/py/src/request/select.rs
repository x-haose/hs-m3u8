//! 选轨偏好：按什么挑变体、音频与字幕。

use std::hash::Hash;

use hs_m3u8_core as core;
use pyo3::prelude::*;
use pyo3_stub_gen::derive::gen_stub_pymethods;

use crate::convert::{Count, Seq};
use crate::error::to_pyerr;
use crate::info::Resolution;
use crate::record::{record, variants};

variants! {
    /// 选哪个变体。
    pub enum VariantChoice {
        /// 画质最高者：确定是纯音频的变体（写了 CODECS 且全是音频或字幕编码）在有别的变体时不考虑；其余各变体都写了
        /// RESOLUTION 时取分辨率最高、同分辨率取带宽最高，有没写的（分辨率比不了）时取带宽最高；都相同时取靠后的
        Best {},
        /// 主播放列表里第几个变体（从 0 起，见 `VariantInfo.index`）；只对同一份主播放列表有效，探测之后开始任务用
        /// `VariantInfo.choice()`
        Index {
            /// 下标
            index: Count<usize>,
        },
        /// 身份相同的变体（由 `VariantInfo.choice()` 得到）：探测之后主播放列表增删重排了变体也选到同一个
        Matching {
            /// 身份
            key: VariantKey,
        },
        /// 按画质上限与取向选；纯音频的变体同 `Best`，在有别的变体时不考虑。分辨率高的总在前，同一分辨率的按 `order`；
        /// 有没写 RESOLUTION 的（分辨率比不了）时都只比带宽；都相同时取靠后的
        #[pyo3(constructor = (*, max_height = None, order = VariantOrder::Quality {}))]
        Preferred {
            /// 分辨率短边的上限，像素（如 1080；竖屏视频也按短边比）。写了 RESOLUTION 的都超过时取其中短边最小的；有写
            /// 了的就不考虑没写的，都没写时不起作用。None 不限
            max_height: Option<Count<u32>>,
            /// 同一分辨率的变体怎样取舍，默认 `VariantOrder.Quality()`
            order: VariantOrder,
        },
    }
}

variants! {
    /// 同一分辨率的变体怎样取舍（`VariantChoice.Preferred`）。
    pub enum VariantOrder {
        /// 先帧率超过 30 的，再带宽高的；没写 FRAME-RATE 的当作不超过
        Quality {},
        /// 先 H.264 的，再 SDR 的，然后同 `Quality`
        Compatibility {},
    }
}

variants! {
    /// 变体的身份（见 `VariantInfo.key`）：来源写了稳定 ID 时以它为主，没写时是属性；再加上身份相同的变体里排第几。
    pub enum VariantKey {
        /// 来源写了 STABLE-VARIANT-ID：按它与引用的音频组认，码率、编码等属性变了也是同一条。同一条流常按音频组各列一行
        /// （如 AAC 与 E-AC-3 各一组），稳定 ID 相同，靠音频组区分
        #[pyo3(constructor = (*, id, audio_group, occurrence))]
        Stable {
            /// STABLE-VARIANT-ID
            id: String,
            /// 引用的音频组；没有时为 None
            audio_group: Option<String>,
            /// 上面两项都相同的变体里排第几（从 0 起）；同一条流经几条路径分发而组名相同时有几个
            occurrence: Count<usize>,
        },
        /// 来源没写稳定 ID：各项同 `VariantInfo` 的同名属性。找的时候不看变体有没有稳定 ID，来源后来写上了也找得回
        #[pyo3(constructor = (*, bandwidth, resolution, codecs, audio_group, occurrence))]
        Attributes {
            /// BANDWIDTH，bit/s；来源没写时为 None
            bandwidth: Option<Count<u64>>,
            /// RESOLUTION；来源没写时为 None
            resolution: Option<Resolution>,
            /// CODECS 拆开后的各项
            codecs: Seq<String>,
            /// 引用的音频组；没有时为 None
            audio_group: Option<String>,
            /// 上面几项完全相同的变体里排第几（从 0 起）
            occurrence: Count<usize>,
        },
    }
}

variants! {
    /// 没有音频组时使用变体内的音频，默认取第一路，`All` 取全部，`Muxed` 按音频流序号选一路。
    /// 引用的组在主播放列表里一条也没有时，点名的（`Language`、`Index`、`Matching`、`These`）报找不到。`Language(x)`、
    /// `Index(i)`、`Matching(k)` 与只有同一项的 `These((RenditionChoice 的同一项,))` 选出的音频相同，任务目录记的选轨偏
    /// 好也相同（同一个任务目录可以换着用），只是两者 `==` 不相等。
    pub enum AudioChoice {
        /// DEFAULT=YES 的，没有则取组内第一个
        Default {},
        /// 组内第一个 LANGUAGE 与它相同（不区分大小写）的，找不到时抛 `SelectError`。`zh` 选不到 `zh-Hans`；不确定来源
        /// 怎么写、或没有时可以用别的，用 `PreferFirstLanguage`
        Language {
            /// 语言，如 `en`、`zh-Hans`
            language: String,
        },
        /// 主播放列表里第几个音频（只数音频，从 0 起，见 `AudioInfo.index`）；须在所选变体的音频组里。只对同一份主播放
        /// 列表有效，探测之后开始任务用 `AudioInfo.choice()`
        Index {
            /// 下标
            index: Count<usize>,
        },
        /// 所选变体的音频组里身份相同的音频（由 `AudioInfo.choice()` 得到）
        Matching {
            /// 身份
            key: AudioKey,
        },
        /// 一个也不要：只取视频，变体里混着的音频也不要
        Off {},
        /// 只取变体内指定的一路音频，不选独立音频。合并时序号越界抛 `SelectError`
        Muxed {
            /// 按输入顺序只数音频，从 0 起
            index: Count<usize>,
        },
        /// 组里全部，各输入内的音频也全部保留，按出现顺序各成一条音轨
        All {},
        /// 组里语言是其中任一种的都要，按出现顺序各成一条音轨；一条也没有时同 `Default`。`zh` 也匹配 `zh-Hans`（反过来
        /// 不匹配）与同一种语言的别的代码 `chi`、`zho`；不分大小写。至少一项
        PreferLanguages {
            /// 语言，如 `en`、`zh`
            languages: Seq<String>,
        },
        /// 按次序取组里第一种有的语言，只要一条：同一语言里 DEFAULT=YES 的优先，再是靠前的；都没有时同 `Default`。语言
        /// 的匹配同 `PreferLanguages`。至少一项
        PreferFirstLanguage {
            /// 语言，最想要的在前
            languages: Seq<String>,
        },
        /// 逐个指定，按给出的顺序各成一条音轨；至少一项，两项选到同一条时抛 `SelectError`（`SelectFailure.Duplicate`）
        These {
            /// 各项
            choices: Seq<RenditionChoice>,
        },
    }
}

variants! {
    /// 取哪些字幕（WebVTT 与 TTML，文本的或在 fMP4 里；图形字幕与隐藏字幕不支持：自动选到的跳过并列在 `Selected.skipped_subtitles`，
    /// 点名的报错）。变体没有引用字幕组时，`Default`、`All`、`PreferLanguages`、`PreferFirstLanguage` 不选，`These` 抛
    /// `SelectError`（按语言为 `SelectFailure.NoSubtitleGroup`，按下标为 `NotVariantSubtitle`，按身份为
    /// `SubtitleNotFound`）。
    pub enum SubtitleChoice {
        /// 一个也不要
        Off {},
        /// 组里 DEFAULT=YES 的；没有则不选
        Default {},
        /// 组里全部，按出现顺序各成一条字幕轨
        All {},
        /// 组里语言是其中任一种的都要，按出现顺序各成一条字幕轨；一条也没有时不选。语言的匹配同
        /// `AudioChoice.PreferLanguages`。至少一项
        PreferLanguages {
            /// 语言，如 `en`、`zh`
            languages: Seq<String>,
        },
        /// 按次序取组里第一种有的语言，只要一条：同一语言里不是强制字幕的优先，再是 DEFAULT=YES 的，再是靠前的；都没有
        /// 时不选。语言的匹配同 `AudioChoice.PreferLanguages`。至少一项
        PreferFirstLanguage {
            /// 语言，最想要的在前
            languages: Seq<String>,
        },
        /// 逐个指定，按给出的顺序各成一条字幕轨；至少一项，两项选到同一条时抛 `SelectError`（`SelectFailure.Duplicate`
        /// ）
        These {
            /// 各项
            choices: Seq<RenditionChoice>,
        },
    }
}

variants! {
    /// 指定一条音频或字幕 rendition（用在 `AudioChoice.These`、`SubtitleChoice.These` 里）。
    pub enum RenditionChoice {
        /// 组内第一个 LANGUAGE 与它相同（不区分大小写）的，找不到时抛 `SelectError`；`zh` 选不到 `zh-Hans`
        Language {
            /// 语言，如 `en`、`zh-Hans`
            language: String,
        },
        /// 主播放列表里第几个这类 rendition（音频只数音频，字幕只数字幕，从 0 起，见 `AudioInfo.index`、
        /// `SubtitleInfo.index`）；须在所选变体的组里。只对同一份主播放列表有效，探测之后开始任务用
        /// `AudioInfo.rendition_choice()`、`SubtitleInfo.choice()`
        Index {
            /// 下标
            index: Count<usize>,
        },
        /// 所选变体的组里身份相同的（由 `AudioInfo.rendition_choice()`、`SubtitleInfo.choice()` 得到）
        Matching {
            /// 身份
            key: RenditionKey,
        },
    }
}

variants! {
    /// 音频或字幕 rendition 的身份（见 `AudioInfo.rendition_key`、`SubtitleInfo.key`），在所选变体引用的组里认，同
    /// `AudioKey`。
    pub enum RenditionKey {
        /// 来源写了 STABLE-RENDITION-ID：只按它认
        #[pyo3(constructor = (*, id, occurrence))]
        Stable {
            /// STABLE-RENDITION-ID
            id: String,
            /// 同一组里稳定 ID 相同的里排第几（从 0 起）
            occurrence: Count<usize>,
        },
        /// 来源没写稳定 ID：各项同 `AudioInfo`、`SubtitleInfo` 的同名属性
        #[pyo3(constructor = (*, group, name, language, occurrence))]
        Attributes {
            /// GROUP-ID
            group: String,
            /// NAME；来源没写时为 None
            name: Option<String>,
            /// LANGUAGE；来源没写时为 None
            language: Option<String>,
            /// 上面几项完全相同的里排第几（从 0 起）
            occurrence: Count<usize>,
        },
    }
}

variants! {
    /// 音频 rendition 的身份（见 `AudioInfo.key`），在所选变体引用的音频组里认（组由变体给出），同 `VariantKey`。
    pub enum AudioKey {
        /// 来源写了 STABLE-RENDITION-ID：只按它认
        #[pyo3(constructor = (*, id, occurrence))]
        Stable {
            /// STABLE-RENDITION-ID
            id: String,
            /// 同一组里稳定 ID 相同的音频里排第几（从 0 起）
            occurrence: Count<usize>,
        },
        /// 来源没写稳定 ID：各项同 `AudioInfo` 的同名属性
        #[pyo3(constructor = (*, group, name, language, occurrence))]
        Attributes {
            /// GROUP-ID
            group: String,
            /// NAME；来源没写时为 None
            name: Option<String>,
            /// LANGUAGE；来源没写时为 None
            language: Option<String>,
            /// 上面几项完全相同的音频里排第几（从 0 起）
            occurrence: Count<usize>,
        },
    }
}

record! {
    @custom_new
    /// 选轨偏好。来源是主播放列表时，与任务目录记录的不同抛 `WorkDirError`（`WorkDirProblem.PreferenceChanged`）；任务
    /// 目录里有已完成的分片时按记录的身份找回同一条轨，不按偏好重新选（`JobRequest.reselect` 时重新选）；找回的变体分辨
    /// 率、编码种类须与记录的相符，来源把同一稳定 ID 给了另一档时不算同一条。按身份选的（`Matching`）续传时要给当初那
    /// 个：重新探测后再 `choice()` 得到的身份可能不同（来源没写稳定 ID 时身份含码率等属性），选的仍是同一内容时用
    /// `JobRequest.reselect`。
    pub struct Preference {
        /// 选哪个变体
        pub variant: VariantChoice,
        /// 取哪些音频
        pub audio: AudioChoice,
        /// 取哪些字幕
        pub subtitles: SubtitleChoice,
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl Preference {
    /// `variant` 默认 `VariantChoice.Best()`，`audio` 默认 `AudioChoice.Default()`，`subtitles` 默认
    /// `SubtitleChoice.Off()`；语言含换行，`These`、`PreferLanguages`、`PreferFirstLanguage` 一项也没给时抛
    /// `InvalidInputError`。
    #[new]
    #[pyo3(signature = (
        *,
        variant = Preference::core_default().variant,
        audio = Preference::core_default().audio,
        subtitles = Preference::core_default().subtitles,
    ))]
    fn new(
        py: Python<'_>,
        variant: VariantChoice,
        audio: AudioChoice,
        subtitles: SubtitleChoice,
    ) -> PyResult<Self> {
        let preference = Preference {
            variant,
            audio,
            subtitles,
        };
        core::Source::check_preference(&preference.to_core())
            .map_err(|error| to_pyerr(py, error))?;
        Ok(preference)
    }
}

impl Preference {
    /// 核心的默认偏好（最高画质的变体、组里默认的音频、不要字幕）对应的 Python 写法；签名里的默认值用它，与核心一致。
    pub(crate) fn core_default() -> Self {
        let core::hls::Preference {
            variant,
            audio,
            subtitles,
        } = core::hls::Preference::default();
        Preference {
            variant: match variant {
                core::hls::VariantChoice::Best => VariantChoice::Best {},
                core::hls::VariantChoice::Index(index) => VariantChoice::Index {
                    index: Count(index),
                },
                core::hls::VariantChoice::Matching(key) => {
                    VariantChoice::Matching { key: key.into() }
                }
                other => unreachable!("核心默认取最高画质的变体，不是 {other:?}"),
            },
            audio: match audio {
                core::hls::Renditions::Default => AudioChoice::Default {},
                other => unreachable!("核心的默认音频是组里默认的，不是 {other:?}"),
            },
            subtitles: match subtitles {
                core::hls::Renditions::None => SubtitleChoice::Off {},
                other => unreachable!("核心默认不要字幕，不是 {other:?}"),
            },
        }
    }
}

impl Preference {
    pub(super) fn to_core(&self) -> core::hls::Preference {
        core::hls::Preference {
            variant: match &self.variant {
                VariantChoice::Best {} => core::hls::VariantChoice::Best,
                VariantChoice::Index { index } => core::hls::VariantChoice::Index(index.0),
                VariantChoice::Matching { key } => {
                    core::hls::VariantChoice::Matching(key.to_core())
                }
                VariantChoice::Preferred { max_height, order } => {
                    core::hls::VariantChoice::Preferred(core::hls::VariantPreference {
                        max_height: max_height.map(|height| height.0),
                        order: match order {
                            VariantOrder::Quality {} => core::hls::VariantOrder::Quality,
                            VariantOrder::Compatibility {} => {
                                core::hls::VariantOrder::Compatibility
                            }
                        },
                    })
                }
            },
            audio: match &self.audio {
                AudioChoice::Default {} => core::hls::Renditions::Default,
                AudioChoice::Language { language } => {
                    core::hls::Renditions::These(vec![core::hls::RenditionChoice::Language(
                        language.clone(),
                    )])
                }
                AudioChoice::Index { index } => {
                    core::hls::Renditions::These(vec![core::hls::RenditionChoice::Index(index.0)])
                }
                AudioChoice::Matching { key } => {
                    core::hls::Renditions::These(vec![core::hls::RenditionChoice::Matching(
                        key.to_core(),
                    )])
                }
                AudioChoice::Muxed { index } => core::hls::Renditions::Muxed(index.0),
                AudioChoice::Off {} => core::hls::Renditions::None,
                AudioChoice::All {} => core::hls::Renditions::All,
                AudioChoice::PreferLanguages { languages } => {
                    core::hls::Renditions::Languages(languages.0.clone())
                }
                AudioChoice::PreferFirstLanguage { languages } => {
                    core::hls::Renditions::FirstLanguage(languages.0.clone())
                }
                AudioChoice::These { choices } => core::hls::Renditions::These(
                    choices.0.iter().map(RenditionChoice::to_core).collect(),
                ),
            },
            subtitles: match &self.subtitles {
                SubtitleChoice::Off {} => core::hls::Renditions::None,
                SubtitleChoice::Default {} => core::hls::Renditions::Default,
                SubtitleChoice::All {} => core::hls::Renditions::All,
                SubtitleChoice::PreferLanguages { languages } => {
                    core::hls::Renditions::Languages(languages.0.clone())
                }
                SubtitleChoice::PreferFirstLanguage { languages } => {
                    core::hls::Renditions::FirstLanguage(languages.0.clone())
                }
                SubtitleChoice::These { choices } => core::hls::Renditions::These(
                    choices.0.iter().map(RenditionChoice::to_core).collect(),
                ),
            },
        }
    }
}

impl RenditionChoice {
    fn to_core(&self) -> core::hls::RenditionChoice {
        match self {
            RenditionChoice::Language { language } => {
                core::hls::RenditionChoice::Language(language.clone())
            }
            RenditionChoice::Index { index } => core::hls::RenditionChoice::Index(index.0),
            RenditionChoice::Matching { key } => {
                core::hls::RenditionChoice::Matching(key.to_core())
            }
        }
    }
}

impl From<core::hls::RenditionKey> for RenditionKey {
    fn from(key: core::hls::RenditionKey) -> Self {
        match key {
            core::hls::RenditionKey::Stable { id, occurrence } => RenditionKey::Stable {
                id,
                occurrence: Count(occurrence),
            },
            core::hls::RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence,
            } => RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence: Count(occurrence),
            },
        }
    }
}

impl RenditionKey {
    fn to_core(&self) -> core::hls::RenditionKey {
        match self.clone() {
            RenditionKey::Stable { id, occurrence } => core::hls::RenditionKey::Stable {
                id,
                occurrence: occurrence.0,
            },
            RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence,
            } => core::hls::RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence: occurrence.0,
            },
        }
    }
}

impl From<core::hls::VariantKey> for VariantKey {
    fn from(key: core::hls::VariantKey) -> Self {
        match key {
            core::hls::VariantKey::Stable {
                id,
                audio_group,
                occurrence,
            } => VariantKey::Stable {
                id,
                audio_group,
                occurrence: Count(occurrence),
            },
            core::hls::VariantKey::Attributes {
                bandwidth,
                resolution,
                codecs,
                audio_group,
                occurrence,
            } => VariantKey::Attributes {
                bandwidth: bandwidth.map(Count),
                resolution: resolution.map(Resolution::from),
                codecs: Seq(codecs),
                audio_group,
                occurrence: Count(occurrence),
            },
        }
    }
}

impl VariantKey {
    fn to_core(&self) -> core::hls::VariantKey {
        match self.clone() {
            VariantKey::Stable {
                id,
                audio_group,
                occurrence,
            } => core::hls::VariantKey::Stable {
                id,
                audio_group,
                occurrence: occurrence.0,
            },
            VariantKey::Attributes {
                bandwidth,
                resolution,
                codecs,
                audio_group,
                occurrence,
            } => core::hls::VariantKey::Attributes {
                bandwidth: bandwidth.map(|b| b.0),
                resolution: resolution.as_ref().map(Resolution::to_core),
                codecs: codecs.0,
                audio_group,
                occurrence: occurrence.0,
            },
        }
    }
}

impl From<core::hls::RenditionKey> for AudioKey {
    fn from(key: core::hls::RenditionKey) -> Self {
        match key {
            core::hls::RenditionKey::Stable { id, occurrence } => AudioKey::Stable {
                id,
                occurrence: Count(occurrence),
            },
            core::hls::RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence,
            } => AudioKey::Attributes {
                group,
                name,
                language,
                occurrence: Count(occurrence),
            },
        }
    }
}

impl AudioKey {
    fn to_core(&self) -> core::hls::RenditionKey {
        match self.clone() {
            AudioKey::Stable { id, occurrence } => core::hls::RenditionKey::Stable {
                id,
                occurrence: occurrence.0,
            },
            AudioKey::Attributes {
                group,
                name,
                language,
                occurrence,
            } => core::hls::RenditionKey::Attributes {
                group,
                name,
                language,
                occurrence: occurrence.0,
            },
        }
    }
}
