//! 记进任务目录的选轨：续传、续录时按其中的身份在主播放列表中找回同一条轨，不受主播放列表增删变体、地址换令牌的
//! 影响；本地 HLS 的主播放列表与合并文件里各轨的标注按其中的属性写（只合并时只有它可用）。

use hs_m3u8_hls::{
    CodecKind, MasterPlaylist, RenditionKey, RenditionKind, Renditions, Resolution,
    SelectedRendition, Selection, VariantKey, codec_family,
};
use hs_m3u8_remux::{Label, Streams};

use crate::TrackKind;

/// 一次选轨。属性是首次选出这些轨时来源写的，之后身份相同即沿用、不随拉到的主播放列表更新：身份相同的轨内容相同。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectionRecord {
    pub variant: VariantRecord,
    /// 用变体流里混着的音频（见 [`Selection::muxed_audio`]）
    pub muxed_audio: bool,
    /// 按选的顺序，每项为同组无 URI 声明中的序号、语言是否重复、所选声明
    pub embedded_audio: Vec<(usize, bool, RenditionRecord)>,
    /// 有独立媒体播放列表的音频，按轨号
    pub audio: Vec<RenditionRecord>,
    /// 字幕，按轨号（在音频之后）
    pub subtitles: Vec<RenditionRecord>,
}

/// 所选变体的身份与属性。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VariantRecord {
    pub key: VariantKey,
    /// BANDWIDTH，bit/s
    pub bandwidth: Option<u64>,
    pub resolution: Option<Resolution>,
    /// CODECS 拆开后的各项
    pub codecs: Vec<String>,
}

/// 所选音频或字幕 rendition 的身份与属性。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenditionRecord {
    pub key: RenditionKey,
    /// NAME
    pub name: Option<String>,
    /// LANGUAGE
    pub language: Option<String>,
    /// DEFAULT=YES
    pub default: bool,
    /// FORCED=YES
    pub forced: bool,
}

impl SelectionRecord {
    /// `selection` 为从 `master` 中选出的轨。
    pub(crate) fn of(selection: &Selection, master: &MasterPlaylist) -> Self {
        let variant = &selection.variant;
        let renditions = |kind, selected: &[SelectedRendition]| {
            selected
                .iter()
                .map(|s| RenditionRecord::of(master, kind, s.index, &s.rendition))
                .collect()
        };
        SelectionRecord {
            variant: VariantRecord {
                key: VariantKey::of(master, selection.variant_index)
                    .expect("选出的变体在主播放列表里"),
                bandwidth: variant.bandwidth,
                resolution: variant.resolution,
                codecs: variant.codecs.clone(),
            },
            muxed_audio: selection.muxed_audio,
            embedded_audio: selection
                .embedded_audio
                .iter()
                .map(|index| {
                    let kind = RenditionKind::Audio;
                    let group = || hs_m3u8_hls::renditions(master, kind)
                        .filter(|(_, r)| r.uri.is_none() && Some(&r.group) == variant.audio.as_ref());
                    let (ordinal, (i, r)) = group().enumerate().find(|(_, (i, _))| i == index)
                        .expect("选出的内嵌音频在变体引用的音频组里");
                    let repeated = group().any(|(j, other)| i != j &&
                        matches!((&r.language, &other.language), (Some(a),Some(b)) if hs_m3u8_remux::same_language(a, b)));
                    (ordinal, repeated, RenditionRecord::of(master, kind, i, r))
                })
                .collect(),
            audio: renditions(RenditionKind::Audio, &selection.audio),
            subtitles: renditions(RenditionKind::Subtitles, &selection.subtitles),
        }
    }

    /// 变体占一条轨；`audio_only` 见 [`crate::JobRequest::audio_only`]，这时只在用混着的音频时占。
    pub(crate) fn has_variant_track(&self, audio_only: bool) -> bool {
        self.muxed_audio || !audio_only
    }

    /// 在 `master` 中找回这次选轨：音频、字幕在找到的变体引用的组里找，且有无独立媒体播放列表须相同；找到的变体分辨率或
    /// 编码种类、音频与字幕的语言与记录的不同（见 [`VariantRecord::agrees`]、[`RenditionRecord::agrees`]）也算找不到。变体不占
    /// 轨（见 [`SelectionRecord::has_variant_track`]）而找不到时，用引用同一音频组、找得回音频与字幕的变体。
    pub(crate) fn find(&self, master: &MasterPlaylist, audio_only: bool) -> Option<Selection> {
        let same = self.variant.key.find(master).filter(|&index| {
            let variant = &master.variants[index];
            self.variant.agrees(variant.resolution, &variant.codecs)
        });
        let others = (0..master.variants.len()).filter(|&index| {
            !self.has_variant_track(audio_only)
                && master.variants[index].audio.as_ref() == self.variant.audio_group()
        });
        same.into_iter()
            .chain(others)
            .find_map(|index| self.find_with(master, index))
    }

    /// 变体为第 `variant_index` 个时的选轨；在它引用的组里找不回音频或字幕时为 None。
    fn find_with(&self, master: &MasterPlaylist, variant_index: usize) -> Option<Selection> {
        let variant = &master.variants[variant_index];
        let find_all = |records: &[RenditionRecord], kind, group: Option<&str>| {
            records
                .iter()
                .map(|r| r.find(master, kind, group))
                .collect::<Option<Vec<_>>>()
        };
        Some(Selection {
            variant_index,
            variant: variant.clone(),
            muxed_audio: self.muxed_audio,
            embedded_audio: self
                .embedded_audio
                .iter()
                .map(|(_, _, r)| {
                    let (index, found) =
                        r.key
                            .find(master, RenditionKind::Audio, variant.audio.as_deref()?)?;
                    (found.uri.is_none() && r.agrees(found.language.as_deref())).then_some(index)
                })
                .collect::<Option<Vec<_>>>()?,
            audio: find_all(&self.audio, RenditionKind::Audio, variant.audio.as_deref())?,
            subtitles: find_all(
                &self.subtitles,
                RenditionKind::Subtitles,
                variant.subtitles.as_deref(),
            )?,
        })
    }

    /// 变体那条轨之后的各轨：音频在前、字幕在后，按轨号。
    pub(crate) fn renditions(&self) -> impl Iterator<Item = &RenditionRecord> {
        self.audio.iter().chain(&self.subtitles)
    }
}

impl RenditionRecord {
    /// `master` 里第 `index` 个 `kind` 类 rendition。
    fn of(
        master: &MasterPlaylist,
        kind: RenditionKind,
        index: usize,
        rendition: &hs_m3u8_hls::Rendition,
    ) -> Self {
        RenditionRecord {
            key: RenditionKey::of(master, kind, index).expect("选出的在主播放列表里"),
            name: rendition.name.clone(),
            language: rendition.language.clone(),
            default: rendition.default,
            forced: rendition.forced,
        }
    }

    /// 在 `master` 的 `group` 组里找回它：须有独立的媒体播放列表，语言与记录的不矛盾（见 [`RenditionRecord::agrees`]）。
    fn find(
        &self,
        master: &MasterPlaylist,
        kind: RenditionKind,
        group: Option<&str>,
    ) -> Option<SelectedRendition> {
        let (index, rendition) = self.key.find(master, kind, group?)?;
        if !self.agrees(rendition.language.as_deref()) {
            return None;
        }
        Some(SelectedRendition {
            index,
            uri: rendition.uri.clone()?,
            rendition: rendition.clone(),
        })
    }

    /// 与 `other` 是同一条：身份相同，且语言不矛盾（见 [`RenditionRecord::agrees`]）。
    pub(crate) fn same_as(&self, other: &RenditionRecord) -> bool {
        self.key == other.key && self.agrees(other.language.as_deref())
    }

    /// 与语言 `language` 不矛盾：两边都写了的才比，不分大小写；NAME 会本地化改写，不比。按属性认的身份本身含语言，只有
    /// 按稳定 ID 认的会不符：来源把同一稳定 ID 给了另一条，违反了稳定 ID 的约定。
    fn agrees(&self, language: Option<&str>) -> bool {
        match (self.language.as_deref(), language) {
            (Some(recorded), Some(current)) => recorded.eq_ignore_ascii_case(current),
            _ => true,
        }
    }

    /// 写进合并文件的标注。
    pub(crate) fn label(&self) -> Label {
        Label {
            language: self.language.clone(),
            name: self.name.clone(),
            default: self.default,
            forced: self.forced,
        }
    }
}

/// 每条下载轨内的音频选择。独立音频已在清单里选好；只有全选时才取独立轨内的多路音频。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AudioStreams {
    First,
    All,
    Index(usize),
    Off,
}

impl From<&Renditions> for AudioStreams {
    fn from(choice: &Renditions) -> Self {
        match choice {
            Renditions::All => Self::All,
            Renditions::Muxed(index) => Self::Index(*index),
            Renditions::None => Self::Off,
            Renditions::Default
            | Renditions::These(_)
            | Renditions::Languages(_)
            | Renditions::FirstLanguage(_) => Self::First,
        }
    }
}

impl AudioStreams {
    pub(crate) fn streams(
        self,
        selection: Option<&SelectionRecord>,
        audio_only: bool,
        subtitle_only: bool,
    ) -> Vec<Streams> {
        if subtitle_only {
            return match selection {
                Some(s) => s.subtitles.iter().map(|_| Streams::Subtitles).collect(),
                None => vec![Streams::Subtitles],
            };
        }
        let mut streams = track_streams(selection, audio_only, false);
        for track in &mut streams {
            let video = *track == Streams::All;
            if !video && *track != Streams::Audio {
                continue;
            }
            *track = match self {
                Self::All => Streams::AllAudio { video },
                Self::Index(index) => Streams::AudioIndex { video, index },
                Self::Off => Streams::Video,
                Self::First => continue,
            };
        }
        if let Some(selection) = selection
            && !selection.embedded_audio.is_empty()
        {
            streams[0] = Streams::DeclaredAudio {
                video: !audio_only,
                all: self == Self::All,
                declarations: selection
                    .embedded_audio
                    .iter()
                    .map(
                        |(ordinal, repeated_language, r)| hs_m3u8_remux::AudioDeclaration {
                            ordinal: *ordinal,
                            repeated_language: *repeated_language,
                            label: r.label(),
                        },
                    )
                    .collect(),
            };
        }
        streams
    }
}

/// 下载轨的布局，独立于轨内的音频选择。第 0 条轨为变体，用混着的音频时取音视频、否则只取视频。其后各条
/// 独立音频只取音频，各条字幕为字幕轨。来源本身是媒体播放列表时 `selection` 为 None，只有一条轨，全取。`audio_only`（见
/// [`crate::JobRequest::audio_only`]）时变体只取混着的音频，不用它时没有变体这条轨。`subtitle_only` 时只有字幕轨。
pub(crate) fn track_streams(
    selection: Option<&SelectionRecord>,
    audio_only: bool,
    subtitle_only: bool,
) -> Vec<Streams> {
    if subtitle_only {
        return match selection {
            Some(s) => s.subtitles.iter().map(|_| Streams::Subtitles).collect(),
            None => vec![Streams::Subtitles],
        };
    }
    let muxed_audio = selection.is_none_or(|s| s.muxed_audio);
    let variant = match (muxed_audio, audio_only) {
        (true, false) => Some(Streams::All),
        (true, true) => Some(Streams::Audio),
        (false, false) => Some(Streams::Video),
        (false, true) => None,
    };
    let Some(selection) = selection else {
        return variant.into_iter().collect();
    };
    variant
        .into_iter()
        .chain(selection.audio.iter().map(|_| Streams::Audio))
        .chain(selection.subtitles.iter().map(|_| Streams::Subtitles))
        .collect()
}

/// 各轨的种类，按取流方式（见 [`track_streams`]）。
pub(crate) fn track_kinds(streams: &[Streams]) -> Vec<TrackKind> {
    streams
        .iter()
        .map(|s| match s {
            Streams::All
            | Streams::Video
            | Streams::AllAudio { video: true }
            | Streams::DeclaredAudio { video: true, .. }
            | Streams::AudioIndex { video: true, .. } => TrackKind::Video,
            Streams::Audio
            | Streams::AllAudio { video: false }
            | Streams::DeclaredAudio { video: false, .. }
            | Streams::AudioIndex { video: false, .. } => TrackKind::Audio,
            Streams::Subtitles => TrackKind::Subtitles,
        })
        .collect()
}

/// `tracks` 条轨写进合并文件的标注，按轨号；变体那条轨（见 [`track_streams`]）不带标注。
pub(crate) fn track_labels(selection: Option<&SelectionRecord>, tracks: usize) -> Vec<Label> {
    let renditions: Vec<Label> = selection
        .into_iter()
        .flat_map(SelectionRecord::renditions)
        .map(RenditionRecord::label)
        .collect();
    let mut labels = vec![Label::default(); tracks - renditions.len()];
    labels.extend(renditions);
    labels
}

impl VariantRecord {
    /// 引用的音频组（AUDIO 属性）。
    fn audio_group(&self) -> Option<&String> {
        let (VariantKey::Stable { audio_group, .. } | VariantKey::Attributes { audio_group, .. }) =
            &self.key;
        audio_group.as_ref()
    }

    /// 与 `other` 是同一条变体：身份相同，且分辨率、编码种类不矛盾（见 [`VariantRecord::agrees`]）。
    pub(crate) fn same_as(&self, other: &VariantRecord) -> bool {
        self.key == other.key && self.agrees(other.resolution, &other.codecs)
    }

    /// 与分辨率 `resolution`、编码 `codecs` 不矛盾：两边都写了的才比；编码比种类（见 [`codec_family`]），不比码率与编码
    /// 的档次（会重新测量、改写）。引用了音频组时 CODECS 还列出组里所有音频的编码（组里加一种语言就会变），只比视频的；
    /// 没引用时音频混在流里，比视频与音频的；字幕的都不比。按属性认的身份本身含这些属性，只有按稳定 ID 认的会不符：来源
    /// 把同一稳定 ID 给了另一档，违反了稳定 ID 的约定。
    fn agrees(&self, resolution: Option<Resolution>, codecs: &[String]) -> bool {
        let compared = |kind| match kind {
            CodecKind::Video => true,
            CodecKind::Audio => self.audio_group().is_none(),
            CodecKind::Subtitles => false,
        };
        let families = |codecs: &[String]| {
            let mut families: Vec<String> = codecs
                .iter()
                .filter(|c| compared(CodecKind::of(c)))
                .map(|c| codec_family(c))
                .collect();
            families.sort();
            families
        };
        let resolution = match (self.resolution, resolution) {
            (Some(recorded), Some(current)) => recorded == current,
            _ => true,
        };
        let codecs = self.codecs.is_empty()
            || codecs.is_empty()
            || families(&self.codecs) == families(codecs);
        resolution && codecs
    }
}

#[cfg(test)]
mod tests {
    use hs_m3u8_hls::{Playlist, Preference, Url, parse, select};

    use super::*;

    /// 一个写了稳定 ID 的变体，属性为 `stream_inf`；另有音频组 aud，变体写了 `AUDIO="aud"` 时取用它。
    fn variant_master(stream_inf: &str) -> String {
        format!(
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"en\",DEFAULT=YES,URI=\"en.m3u8\"\n\
             #EXT-X-STREAM-INF:{stream_inf},STABLE-VARIANT-ID=\"v\"\nv.m3u8\n"
        )
    }

    /// 由 `master` 生成的主播放列表：按默认偏好在 `before` 版里选轨记下，在各 `after` 版里是否找得回。
    fn found_in(master: impl Fn(&str) -> String, before: &str, after: &[(&str, bool)]) {
        let url = Url::parse("https://example.com/master.m3u8").unwrap();
        let parsed = |text: String| match parse(&text, &url).unwrap() {
            Playlist::Master(master) => master,
            Playlist::Media(_) => panic!("应为主播放列表"),
        };
        let before = parsed(master(before));
        let selection = select(&before, &Preference::default()).unwrap();
        let record = SelectionRecord::of(&selection, &before);
        for &(version, found) in after {
            assert_eq!(
                record.find(&parsed(master(version)), false).is_some(),
                found,
                "{version}"
            );
        }
    }

    /// 按稳定 ID 找回的变体，码率、编码档次变了或加了字幕照样是它；分辨率、视频编码种类、混在流里的音频编码种类变了，
    /// 即来源把这个稳定 ID 给了另一档，不当作同一条。
    #[test]
    fn a_stable_id_given_to_another_rendition_is_not_found() {
        found_in(
            variant_master,
            "BANDWIDTH=1000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"",
            &[
                (
                    "BANDWIDTH=2000,RESOLUTION=640x360,CODECS=\"mp4a.40.5,AVC1.640028\"",
                    true,
                ),
                ("BANDWIDTH=2000", true),
                (
                    "BANDWIDTH=1000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2,wvtt\"",
                    true,
                ),
                (
                    "BANDWIDTH=1000,RESOLUTION=1280x720,CODECS=\"avc1.4d401e,mp4a.40.2\"",
                    false,
                ),
                (
                    "BANDWIDTH=1000,RESOLUTION=640x360,CODECS=\"hvc1.1.6.L93.B0,mp4a.40.2\"",
                    false,
                ),
                (
                    "BANDWIDTH=1000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,ac-3\"",
                    false,
                ),
            ],
        );
    }

    /// 变体引用了音频组时，CODECS 还列出组里所有音频的编码：组里加了别的编码的音频不算变了，视频编码种类变了才算。
    #[test]
    fn audio_group_codecs_do_not_count_against_the_variant() {
        found_in(
            variant_master,
            "BANDWIDTH=1000,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\"",
            &[
                (
                    "BANDWIDTH=1000,CODECS=\"avc1.4d401e,mp4a.40.2,ec+3\",AUDIO=\"aud\"",
                    true,
                ),
                (
                    "BANDWIDTH=1000,CODECS=\"hvc1.1.6.L93.B0,mp4a.40.2\",AUDIO=\"aud\"",
                    false,
                ),
            ],
        );
    }

    /// 按稳定 ID 找回的音频，名称改写了、语言大小写不同照样是它；语言变了，即来源把这个稳定 ID 给了另一条音频，不当作
    /// 同一条。
    #[test]
    fn a_stable_audio_id_given_to_another_language_is_not_found() {
        let master = |media: &str| {
            format!(
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",DEFAULT=YES,URI=\"a.m3u8\",\
                 STABLE-RENDITION-ID=\"a1\",{media}\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=1,AUDIO=\"aud\"\nv.m3u8\n"
            )
        };
        found_in(
            master,
            "NAME=\"English\",LANGUAGE=\"en\"",
            &[
                ("NAME=\"英语\",LANGUAGE=\"EN\"", true),
                ("NAME=\"English\"", true),
                ("NAME=\"English\",LANGUAGE=\"ja\"", false),
            ],
        );
    }
}
