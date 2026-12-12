use std::cmp::Reverse;
use std::collections::HashMap;

use hs_m3u8_dash::Presentation;
use hs_m3u8_hls::{
    self as hls, MasterPlaylist, Preference, RenditionChoice, RenditionKind, Renditions,
    SelectError, Selection, Url, VariantChoice,
};
use hs_m3u8_remux::language_aliases;

use super::{Compare, Condition, Role, Take, TrackRule, TrackRules, parse::role};
use crate::Error;

#[derive(Default)]
struct Candidate<'a> {
    index: usize,
    id: Option<&'a str>,
    name: Option<&'a str>,
    lang: Option<&'a str>,
    roles: Vec<Role>,
    codecs: Vec<&'a str>,
    channels: Option<u32>,
    size: Option<hls::Resolution>,
    fps: Option<u32>,
    bitrate: Option<u64>,
    duration: Option<u64>,
    default: bool,
}

fn language(tag: &str) -> String {
    language_aliases(tag)[0]
        .to_ascii_lowercase()
        .replace('_', "-")
}

impl<'a> Candidate<'a> {
    fn video(index: usize, v: &'a hls::Variant) -> Self {
        Self {
            index,
            id: v.stable_id.as_deref(),
            name: v.name.as_deref(),
            roles: v.roles.iter().filter_map(|s| role(s)).collect(),
            codecs: v
                .codecs
                .iter()
                .filter(|c| hls::CodecKind::of(c) == hls::CodecKind::Video)
                .map(String::as_str)
                .collect(),
            size: v.resolution,
            fps: v.frame_rate,
            bitrate: v.bandwidth,
            ..Self::default()
        }
    }
    fn rendition(index: usize, r: &'a hls::Rendition) -> Self {
        let mut roles: Vec<_> = r.roles.iter().filter_map(|s| role(s)).collect();
        if r.forced {
            roles.push(Role::Forced)
        }
        if roles.is_empty()
            && let Some(label) = r.name.as_deref().and_then(role)
            && label != Role::Forced
        {
            roles.push(label);
        }
        Self {
            index,
            id: r.stable_id.as_deref(),
            name: r.name.as_deref(),
            lang: r.language.as_deref(),
            roles,
            codecs: r.codecs.iter().map(String::as_str).collect(),
            channels: r
                .channels
                .as_deref()
                .and_then(|s| s.split('/').next()?.parse().ok()),
            bitrate: r.bandwidth,
            default: r.default,
            ..Self::default()
        }
    }

    fn matches(&self, c: &Condition) -> bool {
        fn cmp<T: Ord>(v: Option<T>, op: &Compare, n: &T) -> bool {
            v.is_some_and(|v| match op {
                Compare::Lt => &v < n,
                Compare::Le => &v <= n,
                Compare::Eq => &v == n,
                Compare::Ge => &v >= n,
                Compare::Gt => &v > n,
            })
        }
        use Condition::*;
        match c {
            Id(ids) => ids.iter().any(|s| Some(s.as_str()) == self.id),
            Index(i) => *i == self.index,
            Language(tags) => self.lang.is_some_and(|tag| {
                let tag = language(tag);
                tags.iter().any(|s| {
                    let wanted = language(s);
                    tag == wanted
                        || tag
                            .strip_prefix(&wanted)
                            .is_some_and(|suffix| suffix.starts_with('-'))
                })
            }),
            Name(names) => self
                .name
                .is_some_and(|n| names.iter().any(|s| s.eq_ignore_ascii_case(n))),
            Codec(names) => names.iter().any(|s| {
                self.codecs.iter().any(|c| {
                    c.eq_ignore_ascii_case(s) || hls::codec_family(c).eq_ignore_ascii_case(s)
                })
            }),
            Channels(op, n) => cmp(self.channels, op, n),
            Role(wanted) => wanted.iter().any(|r| self.roles.contains(r)),
            Resolution(w, h) => self.size.is_some_and(|r| (r.width, r.height) == (*w, *h)),
            Width(op, n) => cmp(self.size.map(|r| r.width), op, n),
            Height(op, n) => cmp(self.size.map(|r| r.height), op, n),
            FrameRate(op, n) => cmp(self.fps, op, n),
            Bandwidth(op, n) => cmp(self.bitrate, op, n),
            Duration(op, n) => cmp(self.duration, op, n),
        }
    }

    fn rejected(&self, rule: &TrackRule) -> Option<String> {
        let reason = if let Some(c) = rule.require.iter().find(|c| !self.matches(c)) {
            format!("不满足 {c}")
        } else {
            let c = rule.exclude.iter().find(|c| self.matches(c))?;
            format!("命中排除条件 {c}")
        };
        Some(format!("{} {reason}", self.label()))
    }

    fn label(&self) -> String {
        let mut fields = vec![format!("#{}", self.index)];
        for (key, value) in [("id", self.id), ("name", self.name), ("lang", self.lang)] {
            if let Some(v) = value {
                fields.push(format!("{key}={v:?}"));
            }
        }
        if !self.roles.is_empty() {
            fields.push(Condition::Role(self.roles.clone()).to_string());
        }
        if !self.codecs.is_empty() {
            fields.push(format!("codec={}", self.codecs.join("|")));
        }
        if let Some(r) = self.size {
            fields.push(format!("{}x{}", r.width, r.height));
        }
        if let Some(n) = self.channels {
            fields.push(format!("channels={n}"));
        }
        if let Some(n) = self.fps {
            fields.push(Condition::FrameRate(Compare::Eq, n).to_string());
        }
        if let Some(n) = self.bitrate {
            fields.push(format!("bitrate={n}"));
        }
        if let Some(n) = self.duration {
            fields.push(Condition::Duration(Compare::Eq, n).to_string());
        }
        fields.join(" ")
    }

    fn rank(&self, rule: &TrackRule) -> Vec<bool> {
        rule.prefer.iter().map(|c| self.matches(c)).collect()
    }
}

fn unmatched(kind: &str, reasons: Vec<String>) -> SelectError {
    SelectError::Unmatched {
        kind: kind.into(),
        candidates: reasons,
    }
}

#[derive(Default)]
pub(crate) struct Durations {
    pub dash: Option<u64>,
    pub hls: HashMap<Url, u64>,
}

impl Durations {
    fn of(&self, url: &Url) -> Option<u64> {
        self.dash.or_else(|| self.hls.get(url).copied())
    }
}

impl TrackRules {
    pub(crate) fn dash(&self, p: Presentation) -> Result<Presentation, Error> {
        if p.live && self != &Self::default() {
            return Err(Error::InvalidInput(
                "动态 MPD 刷新时无法保证选轨规则，仅支持静态 MPD".into(),
            ));
        }
        let Some(rule) = &self.period else {
            return Ok(p);
        };
        let mut rejected = vec![];
        let mut keep = vec![];
        for period in p.periods() {
            let candidate = Candidate {
                index: period.index,
                id: period.id.as_deref(),
                duration: period.duration_us,
                ..Default::default()
            };
            if let Some(reason) = candidate.rejected(rule) {
                rejected.push(reason)
            } else {
                keep.push(period.index)
            }
        }
        p.retain_periods(&keep)
            .ok_or_else(|| unmatched("Period", rejected).into())
    }

    pub(crate) fn hls(&self) -> Result<(), Error> {
        if self.period.is_some() {
            return Err(unmatched("Period", vec!["HLS 没有 Period".into()]).into());
        }
        Ok(())
    }

    pub(crate) fn single(&self, playlist: &hls::MediaPlaylist) -> Result<(), Error> {
        self.hls()?;
        if let Some(rule) = &self.video {
            let c = Candidate {
                duration: duration(playlist),
                ..Default::default()
            };
            if let Some(reason) = c.rejected(rule) {
                return Err(unmatched("视频", vec![reason]).into());
            }
        }
        for (what, rule) in [("音频", &self.audio), ("字幕", &self.subtitles)] {
            if rule.is_some() {
                return Err(unmatched(what, vec!["媒体播放列表没有独立的轨道声明".into()]).into());
            }
        }
        Ok(())
    }

    pub(crate) fn choose(
        &self,
        master: &MasterPlaylist,
        pref: &Preference,
        durations: &Durations,
    ) -> Result<Selection, SelectError> {
        if self.video.is_none() && self.audio.is_none() && self.subtitles.is_none() {
            return hls::select(master, pref);
        }
        let explicit = match &pref.variant {
            VariantChoice::Index(i) => Some(*i),
            VariantChoice::Matching(key) => {
                Some(key.find(master).ok_or(SelectError::VariantNotFound)?)
            }
            _ => None,
        };
        if let Some(index) = explicit
            && index >= master.variants.len()
        {
            return Err(SelectError::VariantIndexOutOfRange {
                index,
                count: master.variants.len(),
            });
        }
        let mut rejected = vec![];
        let mut choices = vec![];
        let mut ranks = vec![];
        for (i, v) in master.variants.iter().enumerate() {
            if explicit.is_some_and(|j| j != i) {
                continue;
            }
            let mut candidate = Candidate::video(i, v);
            candidate.duration = durations.of(&v.uri);
            let mut rank = vec![];
            if let Some(rule) = &self.video {
                if !v.codecs.is_empty() && candidate.codecs.is_empty() {
                    rejected.push(format!("#{i} 仅含音频或字幕"));
                    continue;
                }
                if let Some(reason) = candidate.rejected(rule) {
                    rejected.push(reason);
                    continue;
                }
                rank = candidate.rank(rule);
            }
            let mut p = pref.clone();
            p.variant = VariantChoice::Index(i);
            let mut failed = false;
            for (kind, rule, group, choice) in [
                (RenditionKind::Audio, &self.audio, &v.audio, &mut p.audio),
                (
                    RenditionKind::Subtitles,
                    &self.subtitles,
                    &v.subtitles,
                    &mut p.subtitles,
                ),
            ] {
                let Some(rule) = rule else { continue };
                match rule.pick(master, kind, group.as_deref(), durations, &v.uri) {
                    Ok((selected, best)) => {
                        *choice = selected;
                        rank.extend(best);
                    }
                    Err(why) => {
                        rejected.push(format!("变体 #{i} {why}"));
                        failed = true;
                        break;
                    }
                }
            }
            if !failed {
                choices.push(p);
                ranks.push(rank);
            }
        }
        let Some(best) = ranks.iter().max() else {
            return Err(unmatched("轨道组合", rejected));
        };
        let choices: Vec<_> = choices
            .into_iter()
            .zip(&ranks)
            .filter_map(|(p, rank)| (rank == best).then_some(p))
            .collect();
        let chosen = if choices.len() == 1 {
            0
        } else {
            let subset = MasterPlaylist {
                variants: choices
                    .iter()
                    .map(|p| {
                        let VariantChoice::Index(i) = p.variant else {
                            unreachable!("候选都按清单序号指定")
                        };
                        master.variants[i].clone()
                    })
                    .collect(),
                renditions: vec![],
            };
            hls::select(
                &subset,
                &Preference {
                    variant: pref.variant.clone(),
                    ..Default::default()
                },
            )?
            .variant_index
        };
        hls::select(master, &choices[chosen])
    }

    /// 续传只核对原来的轨道，不能因候选增加而更换内容或改变轨号。
    pub(crate) fn verify(
        &self,
        master: &MasterPlaylist,
        s: &Selection,
        durations: &Durations,
    ) -> Result<(), Error> {
        if let Some(rule) = &self.video {
            let mut c = Candidate::video(s.variant_index, &s.variant);
            c.duration = durations.of(&s.variant.uri);
            if let Some(reason) = c.rejected(rule) {
                return Err(unmatched("视频", vec![reason]).into());
            }
        }
        for (kind, rule, selected) in [
            (RenditionKind::Audio, &self.audio, &s.audio),
            (RenditionKind::Subtitles, &self.subtitles, &s.subtitles),
        ] {
            let Some(rule) = rule else { continue };
            for (i, r) in hls::renditions(master, kind) {
                if selected.iter().any(|a| a.index == i)
                    || kind == RenditionKind::Audio && s.embedded_audio.contains(&i)
                {
                    let mut c = Candidate::rendition(i, r);
                    c.duration = durations.of(r.uri.as_ref().unwrap_or(&s.variant.uri));
                    if let Some(reason) = c.rejected(rule) {
                        return Err(unmatched("续传轨道", vec![reason]).into());
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn duration(p: &hls::MediaPlaylist) -> Option<u64> {
    if !p.ended {
        return None;
    }
    p.segments
        .iter()
        .try_fold(0u64, |n, s| n.checked_add(s.duration_us))
}

impl TrackRule {
    fn pick(
        &self,
        master: &MasterPlaylist,
        kind: RenditionKind,
        group: Option<&str>,
        durations: &Durations,
        variant: &Url,
    ) -> Result<(Renditions, Vec<bool>), String> {
        let mut found = vec![];
        let mut rejected = vec![];
        for (index, r) in
            hls::renditions(master, kind).filter(|(_, r)| Some(r.group.as_str()) == group)
        {
            let mut c = Candidate::rendition(index, r);
            c.duration = durations.of(r.uri.as_ref().unwrap_or(variant));
            if let Some(reason) = c.rejected(self) {
                rejected.push(reason)
            } else {
                found.push(c)
            }
        }
        let what = if kind == RenditionKind::Audio {
            "音频"
        } else {
            "字幕"
        };
        if found.is_empty() {
            if rejected.is_empty() {
                rejected.push(format!(
                    "没有可选声明，要求 {}",
                    self.conditions()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            return Err(format!(
                "{what}组 {} 无匹配项，{}",
                group.unwrap_or("未声明"),
                rejected.join("，")
            ));
        }
        found.sort_by_cached_key(|c| {
            Reverse((
                c.rank(self),
                c.roles.contains(&Role::Main),
                c.default,
                !c.roles.contains(&Role::Forced),
                c.bitrate,
                c.channels,
            ))
        });
        let rank = found[0].rank(self);
        let mut counts = HashMap::new();
        let mut choices = vec![];
        for c in found {
            let limit = match self.take {
                Take::Best => Some(1),
                Take::First(n) => Some(n.get()),
                Take::Each(n) => n.map(|n| n.get()),
                Take::All => None,
            };
            let key = matches!(self.take, Take::Each(_)).then(|| c.lang.map(language));
            let count = counts.entry(key).or_insert(0);
            if limit.is_none_or(|n| *count < n) {
                *count += 1;
                choices.push(RenditionChoice::Index(c.index));
            }
        }
        Ok((Renditions::These(choices), rank))
    }
}

impl TrackRules {
    // DASH 的最近匹配允许换码率、角色和语言。硬条件必须对实际参与拼接的每个 Representation 成立。
    pub(crate) fn check_parts(
        &self,
        p: &Presentation,
        s: &Selection,
        d: &Durations,
    ) -> Result<(), Error> {
        if p.periods().count() == 1 {
            return Ok(());
        }
        let mut used = std::collections::HashSet::new();
        let mut check = |url: &Url, kind: RenditionKind, rule: &TrackRule| -> Result<(), Error> {
            let track = p.track(url).expect("按本份 MPD 选出的轨");
            for (index, master, id) in p.corresponding(&track) {
                let mut c = if kind == RenditionKind::Video {
                    master
                        .variants
                        .iter()
                        .enumerate()
                        .find(|(_, v)| v.stable_id.as_deref() == id)
                        .map(|(i, v)| Candidate::video(i, v))
                } else {
                    hls::renditions(&master, kind)
                        .find(|(_, r)| r.stable_id.as_deref() == id)
                        .map(|(i, r)| Candidate::rendition(i, r))
                }
                .ok_or_else(|| {
                    unmatched(
                        &format!("Period #{index}"),
                        vec![format!("缺少 {kind:?} 对应轨道")],
                    )
                })?;
                c.duration = d.dash;
                if let Some(reason) = c.rejected(rule) {
                    return Err(unmatched(&format!("Period #{index}"), vec![reason]).into());
                }
                if !used.insert((index, id.map(str::to_owned))) {
                    return Err(unmatched(
                        &format!("Period #{index}"),
                        vec![format!("多条轨道对应同一条 {}", c.label())],
                    )
                    .into());
                }
            }
            Ok(())
        };
        if let Some(rule) = &self.video {
            check(&s.variant.uri, RenditionKind::Video, rule)?
        }
        for (kind, selected, rule) in [
            (RenditionKind::Audio, &s.audio, &self.audio),
            (RenditionKind::Subtitles, &s.subtitles, &self.subtitles),
        ] {
            if let Some(rule) = rule {
                for r in selected {
                    check(&r.uri, kind, rule)?
                }
            }
        }
        Ok(())
    }

    pub(crate) fn duration_urls(
        &self,
        m: &MasterPlaylist,
        previous: Option<&Selection>,
    ) -> Vec<Url> {
        let mut urls = vec![];
        for (i, v) in m.variants.iter().enumerate() {
            if previous.is_some_and(|s| s.variant_index != i) {
                continue;
            }
            if let Some(rule) = &self.video {
                let c = Candidate::video(i, v);
                if !rule.possible(&c) {
                    continue;
                }
                if rule.needs_duration() {
                    urls.push(v.uri.clone())
                }
            }
            for (kind, group, rule) in [
                (RenditionKind::Audio, &v.audio, &self.audio),
                (RenditionKind::Subtitles, &v.subtitles, &self.subtitles),
            ] {
                let Some(rule) = rule.as_ref().filter(|r| r.needs_duration()) else {
                    continue;
                };
                for (index, r) in hls::renditions(m, kind) {
                    if previous.is_some_and(|s| match kind {
                        RenditionKind::Audio => {
                            !s.embedded_audio.contains(&index)
                                && !s.audio.iter().any(|a| a.index == index)
                        }
                        _ => !s.subtitles.iter().any(|a| a.index == index),
                    }) {
                        continue;
                    }
                    if Some(&r.group) == group.as_ref()
                        && rule.possible(&Candidate::rendition(index, r))
                    {
                        urls.push(r.uri.as_ref().unwrap_or(&v.uri).clone());
                    }
                }
            }
        }
        urls
    }
}

impl TrackRule {
    fn possible(&self, c: &Candidate<'_>) -> bool {
        self.require
            .iter()
            .all(|cond| matches!(cond, Condition::Duration(..)) || c.matches(cond))
            && !self.exclude.iter().any(|cond| c.matches(cond))
    }
}

impl Durations {
    pub(crate) fn new(dash: Option<&Presentation>) -> Self {
        let dash = dash.and_then(|p| {
            p.periods()
                .try_fold(0u64, |n, p| n.checked_add(p.duration_us?))
        });
        Self {
            dash,
            hls: HashMap::new(),
        }
    }
}
