//! 来源清单上的条件。硬条件先限定候选，偏好按书写顺序逐项比较，最后按画质或音轨属性排序。

mod choose;
mod parse;
pub(crate) use choose::{SelectionContext, duration};

use std::num::NonZeroUsize;

use hs_m3u8_hls::{Preference, Renditions};
use serde::Serialize;

use crate::Error;

/// 每类轨道单独筛选，Period 对所有轨道一起生效。None 沿用对应的旧偏好。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct TrackRules {
    pub video: Option<TrackRule>,
    pub audio: Option<TrackRule>,
    pub subtitles: Option<TrackRule>,
    /// DASH Period，仅按 id、index 和 duration 筛选，保留播放顺序。
    pub period: Option<TrackRule>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct TrackRule {
    /// 全部满足，缺失属性不命中
    pub require: Vec<Condition>,
    /// 任一命中即排除
    pub exclude: Vec<Condition>,
    /// 越靠前优先级越高，全部落空仍可选
    pub prefer: Vec<Condition>,
    pub take: Take,
}

/// 音轨与字幕的数量上限。每种语言以完整语言标签分组，别名归一，未声明的单列一组。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Take {
    #[default]
    Best,
    First(NonZeroUsize),
    All,
    /// None 表示每种语言全部
    Each(Option<NonZeroUsize>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Compare {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Role {
    Main,
    Dub,
    Commentary,
    Description,
    Forced,
}

/// 数值比较用原始宽高（像素）、千分之一帧每秒、bit/s 和微秒。多值表示任意一个。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Condition {
    Id(Vec<String>),
    Index(usize),
    Language(Vec<String>),
    Name(Vec<String>),
    Codec(Vec<String>),
    Channels(Compare, u32),
    Role(Vec<Role>),
    Resolution(u32, u32),
    Width(Compare, u32),
    Height(Compare, u32),
    FrameRate(Compare, u32),
    Bandwidth(Compare, u64),
    Duration(Compare, u64),
}

impl TrackRules {
    /// CLI 和 Python 的表达式入口，空缺的规则不参与筛选。
    pub fn parse(
        video: Option<&str>,
        audio: Option<&str>,
        subtitles: Option<&str>,
        period: Option<&str>,
    ) -> Result<Self, Error> {
        let parse = |s: Option<&str>| s.map(str::parse).transpose().map_err(Error::InvalidInput);
        let rules = Self {
            video: parse(video)?,
            audio: parse(audio)?,
            subtitles: parse(subtitles)?,
            period: parse(period)?,
        };
        rules.validate(&Preference::default())?;
        Ok(rules)
    }

    pub fn validate(&self, pref: &Preference) -> Result<(), Error> {
        if self.audio.is_some() && pref.audio != Renditions::Default
            || self.subtitles.is_some() && pref.subtitles != Renditions::None
        {
            return Err(Error::InvalidInput(
                "同一类音轨或字幕不能同时指定规则和旧偏好".into(),
            ));
        }
        for (what, rule) in [
            ("视频", &self.video),
            ("音频", &self.audio),
            ("字幕", &self.subtitles),
            ("Period", &self.period),
        ] {
            let Some(rule) = rule else { continue };
            let invalid = |why: &str| Error::InvalidInput(format!("{what}规则无效，{why}"));
            if matches!(what, "视频" | "Period") && rule.take != Take::Best {
                return Err(invalid("只有音频和字幕支持多选"));
            }
            if what == "Period" && !rule.prefer.is_empty() {
                return Err(invalid("Period 按播放顺序保留，不支持偏好排序"));
            }
            for c in rule.conditions() {
                use Condition::*;
                let valid = match c {
                    Id(_) | Index(_) | Duration(..) => true,
                    Resolution(..) | Width(..) | Height(..) | FrameRate(..) => what == "视频",
                    Language(_) => matches!(what, "音频" | "字幕"),
                    Channels(..) => what == "音频",
                    _ => what != "Period",
                };
                if !valid {
                    return Err(invalid(&format!("不支持 {c}")));
                }
                match c {
                    Id(v) | Language(v) | Name(v) | Codec(v)
                        if v.is_empty()
                            || v.iter().any(|s| {
                                s.trim().is_empty() || s.chars().any(char::is_control)
                            }) =>
                    {
                        return Err(invalid("条件值不能为空或含控制字符"));
                    }
                    Role(v) if v.is_empty() => return Err(invalid("角色不能为空")),
                    _ => (),
                }
            }
        }
        Ok(())
    }
    pub fn needs_duration(&self) -> bool {
        [&self.video, &self.audio, &self.subtitles]
            .into_iter()
            .flatten()
            .any(TrackRule::needs_duration)
    }
}

impl TrackRule {
    fn conditions(&self) -> impl Iterator<Item = &Condition> {
        self.require.iter().chain(&self.exclude).chain(&self.prefer)
    }
    pub(crate) fn needs_duration(&self) -> bool {
        self.conditions()
            .any(|c| matches!(c, Condition::Duration(..)))
    }
}
