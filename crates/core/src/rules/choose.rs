use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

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
        let mut roles: Vec<_> = r
            .roles
            .iter()
            .filter_map(|s| role(s))
            .filter(|r| *r != Role::Forced)
            .collect();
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
        self.rejected_by(rule, true)
    }
    fn rejected_by(&self, rule: &TrackRule, include_duration: bool) -> Option<String> {
        let applicable = |c: &&Condition| include_duration || !matches!(c, Condition::Duration(..));
        let reason = if let Some(c) = rule
            .require
            .iter()
            .filter(applicable)
            .find(|c| !self.matches(c))
        {
            use Condition::*;
            let missing = match c {
                Id(_) => self.id.is_none(),
                Index(_) => false,
                Name(_) => self.name.is_none(),
                Language(_) => self.lang.is_none(),
                Role(_) => self.roles.is_empty(),
                Codec(_) => self.codecs.is_empty(),
                Channels(..) => self.channels.is_none(),
                Resolution(..) | Width(..) | Height(..) => self.size.is_none(),
                FrameRate(..) => self.fps.is_none(),
                Bandwidth(..) => self.bitrate.is_none(),
                Duration(..) => self.duration.is_none(),
            };
            if missing {
                format!("属性缺失或无法确定，不满足 {c}")
            } else {
                format!("不满足 {c}")
            }
        } else {
            let c = rule
                .exclude
                .iter()
                .filter(applicable)
                .find(|c| self.matches(c))?;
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
pub(crate) struct SelectionContext {
    pub dash: bool,
    pub audio_variants: bool,
    pub rejected: HashMap<Url, String>,
    pub durations: HashMap<Url, u64>,
}

impl SelectionContext {
    pub(crate) fn new(presentation: Option<&Presentation>, rules: &TrackRules) -> Self {
        Self {
            dash: presentation.is_some(),
            audio_variants: rules.audio.is_some() && presentation.is_some_and(|p| !p.has_video()),
            ..Default::default()
        }
    }
    fn audio_rule(&self, rules: &TrackRules, fixed: Option<usize>) -> Option<TrackRule> {
        let mut rule = rules.audio.clone()?;
        if self.audio_variants
            && let Some(i) = fixed
        {
            rule.require.push(Condition::Index(i));
        }
        Some(rule)
    }

    fn duration(&self, url: &Url) -> Option<u64> {
        self.durations.get(url).copied()
    }
}

impl TrackRules {
    pub(crate) fn parse_dash(
        period: Option<&TrackRule>,
        text: &str,
        url: &Url,
        now: std::time::SystemTime,
    ) -> Result<Presentation, Error> {
        let failed = |e| crate::dash::error(url, e);
        let Some(rule) = period else {
            return hs_m3u8_dash::parse(text, url, now).map_err(failed);
        };
        let mut rejected = vec![];
        hs_m3u8_dash::parse_periods(text, url, now, |p| {
            let c = Candidate {
                index: p.index,
                id: p.id.as_deref(),
                duration: p.duration_us,
                ..Default::default()
            };
            if let Some(reason) = c.rejected(rule) {
                rejected.push(reason);
                false
            } else {
                true
            }
        })
        .map_err(failed)?
        .ok_or_else(|| {
            if rejected.is_empty() {
                rejected.push("没有含可选轨道的 Period".into());
            }
            unmatched("Period", rejected).into()
        })
    }
    pub(crate) fn dash(&self, mut p: Presentation) -> Result<Presentation, Error> {
        if p.live && self != &Self::default() {
            return Err(Error::InvalidInput(
                "动态 MPD 刷新时无法保证选轨规则，仅支持静态 MPD".into(),
            ));
        }
        if !p.has_video() {
            if self.video.is_some() {
                return Err(
                    unmatched("视频", vec!["所选 DASH 内容只有音频，没有视频声明".into()]).into(),
                );
            }
            if self.audio.is_some() {
                p.separate_audio();
            }
        }
        Ok(p)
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
        context: &SelectionContext,
    ) -> Result<Selection, SelectError> {
        if self.video.is_none() && self.audio.is_none() && self.subtitles.is_none() {
            return hls::select(master, pref);
        }
        let explicit = fixed_variant(master, pref)?;
        let audio = context.audio_rule(self, explicit);
        let mut groups = HashMap::new();
        let mut rejected = vec![];
        let mut choices = vec![];
        let mut best = None;
        for (i, v) in master.variants.iter().enumerate() {
            if explicit.is_some_and(|j| j != i) {
                continue;
            }
            let mut candidate = Candidate::video(i, v);
            candidate.duration = context.duration(&v.uri);
            let mut rank = vec![];
            if let Some(rule) = &self.video {
                if !context.dash && !v.codecs.is_empty() && candidate.codecs.is_empty() {
                    rejected.push(format!("#{i} 仅含音频或字幕"));
                    continue;
                }
                if let Some(reason) = context
                    .rejected
                    .get(&v.uri)
                    .cloned()
                    .or_else(|| candidate.rejected(rule))
                {
                    rejected.push(reason);
                    continue;
                }
                rank = candidate.rank(rule);
            }
            let mut failed = false;
            for (kind, rule, group) in [
                (RenditionKind::Audio, &audio, &v.audio),
                (RenditionKind::Subtitles, &self.subtitles, &v.subtitles),
            ] {
                let Some(rule) = rule else { continue };
                let group = group.as_deref();
                let key = (
                    kind,
                    group,
                    rule.needs_duration().then(|| context.duration(&v.uri)),
                );
                // 同一组常被几十档画质引用。共享筛选结果，失败时也只展开一次候选。
                let result = groups.entry(key).or_insert_with(|| {
                    match rule.pick(master, kind, group, context, &v.uri) {
                        Ok(picked) => Some(picked),
                        Err(why) => {
                            rejected.push(format!("变体 #{i} {why}"));
                            None
                        }
                    }
                });
                match result {
                    Some((_, preference)) => rank.extend(preference.iter().copied()),
                    None => {
                        failed = true;
                        break;
                    }
                }
            }
            if !failed {
                match best.as_ref().map(|old| rank.cmp(old)) {
                    Some(std::cmp::Ordering::Less) => continue,
                    Some(std::cmp::Ordering::Equal) => (),
                    _ => {
                        best = Some(rank);
                        choices.clear();
                    }
                }
                choices.push(i);
            }
        }
        if choices.is_empty() {
            return Err(unmatched("轨道组合", rejected));
        }
        let index = if choices.len() == 1 {
            choices[0]
        } else {
            let subset = MasterPlaylist {
                variants: choices
                    .iter()
                    .map(|&i| master.variants[i].clone())
                    .collect(),
                renditions: vec![],
            };
            choices[hls::select(
                &subset,
                &Preference {
                    variant: pref.variant.clone(),
                    ..Default::default()
                },
            )?
            .variant_index]
        };
        let mut p = pref.clone();
        p.variant = VariantChoice::Index(index);
        let v = &master.variants[index];
        for (kind, rule, group, choice) in [
            (RenditionKind::Audio, &self.audio, &v.audio, &mut p.audio),
            (
                RenditionKind::Subtitles,
                &self.subtitles,
                &v.subtitles,
                &mut p.subtitles,
            ),
        ] {
            if let Some(rule) = rule {
                let key = (
                    kind,
                    group.as_deref(),
                    rule.needs_duration().then(|| context.duration(&v.uri)),
                );
                *choice = groups
                    .remove(&key)
                    .flatten()
                    .expect("入选变体已匹配对应的组")
                    .0;
            }
        }
        if context.audio_variants
            && let Renditions::These(tracks) = &p.audio
            && let Some(RenditionChoice::Index(first)) = tracks.first()
        {
            if explicit.is_some_and(|i| i != *first) {
                return Err(unmatched(
                    "音频",
                    vec![format!("所选音频 #{first} 与指定变体 #{index} 不符")],
                ));
            }
            p.variant = VariantChoice::Index(*first);
        }
        hls::select(master, &p)
    }

    /// 续传只核对原来的轨道，不能因候选增加而更换内容或改变轨号。
    pub(crate) fn verify(
        &self,
        master: &MasterPlaylist,
        s: &Selection,
        context: &SelectionContext,
    ) -> Result<(), Error> {
        if let Some(rule) = &self.video {
            let mut c = Candidate::video(s.variant_index, &s.variant);
            c.duration = context.duration(&s.variant.uri);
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
                    c.duration = context.duration(r.uri.as_ref().unwrap_or(&s.variant.uri));
                    if let Some(reason) = c.rejected(rule) {
                        return Err(unmatched("续传轨道", vec![reason]).into());
                    }
                }
            }
        }
        Ok(())
    }
}

fn fixed_variant(master: &MasterPlaylist, pref: &Preference) -> Result<Option<usize>, SelectError> {
    let explicit = match &pref.variant {
        VariantChoice::Index(i) => Some(*i),
        VariantChoice::Matching(key) => Some(key.find(master).ok_or(SelectError::VariantNotFound)?),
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
    Ok(explicit)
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
        context: &SelectionContext,
        variant: &Url,
    ) -> Result<(Renditions, Vec<bool>), String> {
        let mut found = vec![];
        let mut rejected = vec![];
        for (index, r) in
            hls::renditions(master, kind).filter(|(_, r)| Some(r.group.as_str()) == group)
        {
            let mut c = Candidate::rendition(index, r);
            let url = r.uri.as_ref().unwrap_or(variant);
            c.duration = context.duration(url);
            if let Some(reason) = context
                .rejected
                .get(url)
                .cloned()
                .or_else(|| c.rejected(self))
            {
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
    /// 各段按同一组硬属性筛选，duration 在所有保留段拼接后比较。
    pub(crate) fn align(&self, p: &mut Presentation, urls: &[&Url]) -> Result<(), Error> {
        p.align(urls, |index, master, kind, primary, id| {
            let original = hls::renditions(primary, kind)
                .find(|(_, r)| r.stable_id.as_deref() == Some(id))
                .map(|(i, r)| Candidate::rendition(i, r));
            let mut allowed = HashSet::new();
            let mut rejected = vec![];
            let rule = match kind {
                RenditionKind::Audio => self.audio.as_ref(),
                RenditionKind::Subtitles => self.subtitles.as_ref(),
                RenditionKind::Video => self.video.as_ref(),
                RenditionKind::ClosedCaptions => None,
            }
            .expect("只匹配指定了规则的类型");
            let mut consider = |c: Candidate<'_>| {
                if let Some(original) = &original
                    && (original.lang.map(language) != c.lang.map(language)
                        || original.roles.iter().any(|role| !c.roles.contains(role))
                        || c.roles.iter().any(|role| !original.roles.contains(role)))
                {
                    rejected.push(format!(
                        "{} 与主段 {} 的语言或角色不符",
                        c.label(),
                        original.label()
                    ));
                } else if let Some(reason) = c.rejected_by(rule, false) {
                    rejected.push(reason);
                } else {
                    allowed.insert(c.id.expect("DASH 解析后每条轨道都有 ID").to_owned());
                }
            };
            if kind == RenditionKind::Video {
                for (i, v) in master.variants.iter().enumerate() {
                    consider(Candidate::video(i, v));
                }
            } else {
                for (i, r) in hls::renditions(master, kind) {
                    consider(Candidate::rendition(i, r));
                }
            }
            if allowed.is_empty() {
                if rejected.is_empty() {
                    rejected.push(format!("缺少 {kind:?} 对应轨道"));
                }
                return Err(unmatched(&format!("Period #{index}"), rejected));
            }
            Ok(allowed)
        })?;
        Ok(())
    }

    pub(crate) fn align_selection(&self, p: &mut Presentation, s: &Selection) -> Result<(), Error> {
        let mut urls = vec![];
        if self.video.is_some() {
            urls.push(&s.variant.uri)
        }
        if self.audio.is_some() {
            urls.extend(s.audio.iter().map(|r| &r.uri));
        }
        if self.subtitles.is_some() {
            urls.extend(s.subtitles.iter().map(|r| &r.uri));
        }
        self.align(p, &urls)
    }

    pub(crate) fn duration_urls(
        &self,
        m: &MasterPlaylist,
        previous: Option<&Selection>,
        pref: &Preference,
        context: &SelectionContext,
        allow_video: bool,
        allow_audio: bool,
    ) -> Result<Vec<Url>, SelectError> {
        let (fixed, audio_fixed) = match previous {
            Some(s) => (Some(s.variant_index), None),
            None => {
                let explicit = fixed_variant(m, pref)?;
                (explicit, explicit)
            }
        };
        let audio = allow_audio
            .then(|| context.audio_rule(self, audio_fixed))
            .flatten();
        let mut urls = vec![];
        let mut seen = HashSet::new();
        for (i, v) in m.variants.iter().enumerate() {
            if fixed.is_some_and(|j| j != i)
                || self
                    .video
                    .as_ref()
                    .is_some_and(|rule| !rule.possible(&Candidate::video(i, v)))
            {
                continue;
            }
            let mut candidates = vec![];
            if allow_video && self.video.as_ref().is_some_and(TrackRule::needs_duration) {
                candidates.push(&v.uri);
            }
            let mut viable = true;
            for (kind, group, rule) in [
                (RenditionKind::Audio, &v.audio, &audio),
                (RenditionKind::Subtitles, &v.subtitles, &self.subtitles),
            ] {
                let Some(rule) = rule else { continue };
                let mut any = false;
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
                        any = true;
                        if rule.needs_duration() {
                            if let Some(uri) = r.uri.as_ref() {
                                candidates.push(uri);
                            } else if allow_video {
                                candidates.push(&v.uri);
                            }
                        } else {
                            break;
                        }
                    }
                }
                viable &= any;
            }
            if viable {
                for url in candidates {
                    if seen.insert(url) {
                        urls.push(url.clone());
                    }
                }
            }
        }
        Ok(urls)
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
