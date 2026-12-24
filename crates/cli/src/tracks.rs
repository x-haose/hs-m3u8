use h::hls::{Preference, RenditionChoice, Renditions};
use hs_m3u8_core as h;
use std::io;

use crate::terminal::{safe, width};
use crate::{Result, io_error, stderr};

fn row(selected: bool, index: usize, main: &str, detail: &str) -> String {
    let mark = if selected { '*' } else { ' ' };
    let main = safe(main);
    let pad = 18usize.saturating_sub(unicode_width::UnicodeWidthStr::width(main.as_str()));
    let separator = if width().is_some_and(|n| n < 60) {
        "\n     ".into()
    } else {
        " ".repeat(pad + 1)
    };
    format!("{mark}{index:>3}  {main}{separator}{}\n", safe(detail))
}

pub fn variant_id(v: &h::VariantInfo) -> Option<&str> {
    match &v.key {
        h::hls::VariantKey::Stable { id, .. } => Some(id),
        _ => None,
    }
}
pub fn rendition_id(k: &h::hls::RenditionKey) -> Option<&str> {
    match k {
        h::hls::RenditionKey::Stable { id, .. } => Some(id),
        _ => None,
    }
}
fn attributes(id: Option<&str>, roles: &[String], codecs: &[String]) -> String {
    let mut attrs = String::new();
    if let Some(id) = id {
        attrs.push_str(&format!("  id={id}"));
    }
    if !roles.is_empty() {
        attrs.push_str(&format!("  role={}", roles.join("|")));
    }
    if !codecs.is_empty() {
        attrs.push_str(&format!("  {}", codecs.join(",")));
    }
    attrs
}

pub fn table(m: &h::MasterInfo) -> String {
    let pick = &m.selected;
    let mut lines = String::from(
        "* 已选   编号从 0 开始\n变体  分辨率 / 帧率     码率(bit/s) 编码 动态范围 音频组 字幕组\n",
    );
    for p in &m.periods {
        lines.push_str(&format!(
            "Period #{}  {}  {}\n",
            p.index,
            safe(p.id.as_deref().unwrap_or("-")),
            p.duration_us
                .map_or_else(|| "-".into(), |us| format!("{} s", us as f64 / 1e6))
        ));
    }
    let rate = |n: Option<u64>| n.map_or_else(|| "-".to_string(), |v| v.to_string());
    for v in &m.variants {
        let mut size = v
            .resolution
            .map_or_else(|| "-".into(), |r| format!("{}x{}", r.width, r.height));
        if let Some(fps) = v.frame_rate {
            size.push_str(&format!(" / {}fps", fps as f64 / 1000.0));
        }
        lines.push_str(&row(
            v.index == pick.variant.index,
            v.index,
            &size,
            &format!(
                "{}  {}  {}  {}  {}{} {}",
                rate(v.bandwidth),
                v.codecs.join(","),
                v.video_range.as_deref().unwrap_or("SDR"),
                v.audio_group.as_deref().unwrap_or("-"),
                v.subtitle_group.as_deref().unwrap_or("-"),
                attributes(variant_id(v), &v.roles, &[]),
                v.name.as_deref().unwrap_or("")
            ),
        ));
    }
    if !m.audio.is_empty() {
        lines.push_str("音频  语言 / 名称         组 声道 码率(bit/s) 来源\n");
    }
    for a in &m.audio {
        lines.push_str(&row(
            m.embedded_audio.contains(&a.index) || pick.audio.iter().any(|x| x.index == a.index),
            a.index,
            &format!(
                "{}  {}",
                a.language.as_deref().unwrap_or("-"),
                a.name.as_deref().unwrap_or("-")
            ),
            &format!(
                "{}  {}  {}  {}{}{}{}",
                a.group,
                a.channels.as_deref().unwrap_or("-"),
                rate(a.bandwidth),
                if a.separate { "独立" } else { "内封" },
                if a.default { " 默认" } else { "" },
                if a.alternate { " 备选" } else { "" },
                attributes(rendition_id(&a.key), &a.roles, &a.codecs)
            ),
        ));
    }
    if pick.muxed_audio {
        lines.push_str("已选内封音频，实际流在合并时确认。\n");
    }
    if !m.subtitles.is_empty() {
        lines.push_str("字幕  语言 / 名称         组 状态\n");
    }
    for s in &m.subtitles {
        let status = match &s.support {
            h::SubtitleSupport::NotRead => "未探测".into(),
            h::SubtitleSupport::Supported => "支持".into(),
            h::SubtitleSupport::Unsupported(e) => format!("不支持 {e}"),
            h::SubtitleSupport::Unreadable(e) => format!("无法读取 {e}"),
        };
        lines.push_str(&row(
            pick.subtitles.iter().any(|x| x.index == s.index),
            s.index,
            &format!(
                "{}  {}",
                s.language.as_deref().unwrap_or("-"),
                s.name.as_deref().unwrap_or("-")
            ),
            &format!(
                "{}  {status}{}{}{}{}",
                s.group,
                attributes(rendition_id(&s.key), &s.roles, &s.codecs),
                if s.forced { " 强制" } else { "" },
                if s.default { " 默认" } else { "" },
                if pick.skipped_subtitles.iter().any(|x| x.index == s.index) {
                    " 已跳过"
                } else {
                    ""
                }
            ),
        ));
    }
    lines
}

pub const SINGLE: &str = "单层清单未列出轨道，实际流在合并时确认。";

pub fn probe(p: &h::Probe) -> String {
    let mut lines = p
        .master
        .as_ref()
        .map_or_else(|| format!("{SINGLE}\n"), table);
    lines.push_str(if p.live { "直播窗口" } else { "点播" });
    for (i, t) in p.tracks.iter().enumerate() {
        lines.push_str(&format!(
            "\n轨道 {i}  {} 片  {:.2} s  缺口 {}{}{}",
            t.segments,
            t.duration.as_secs_f64(),
            t.gaps,
            if t.encrypted { "  已加密" } else { "" },
            if t.needs_custom_key {
                "  需要 --key"
            } else {
                ""
            }
        ));
    }
    lines
}

// 独立线程只读一行。等待终端输入时 Ctrl+C 可直接退出，运行时关闭不必等另一次回车。
async fn answer(prompt: &str) -> Result<String> {
    stderr(prompt)?;
    let reader = std::thread::Builder::new()
        .spawn(|| {
            let mut line = String::new();
            io::stdin().read_line(&mut line).map(|_| line)
        })
        .map_err(io_error("启动读取线程", "stdin"))?;
    while !reader.is_finished() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let line = reader
        .join()
        .expect("读取线程应返回一行或读取错误")
        .map_err(io_error("读取", "stdin"))?;
    if line.is_empty() || line.trim() == "q" {
        return Err(h::Error::Cancelled);
    }
    Ok(line.trim().to_owned())
}

async fn pick(
    kind: &str,
    choices: Vec<(usize, RenditionChoice)>,
    audio: bool,
    audio_only: bool,
    hls_only: bool,
) -> Result<Renditions> {
    if !audio && choices.is_empty() {
        return Ok(Renditions::None);
    }
    let numbers = choices
        .iter()
        .map(|(i, _)| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let prompt = format!(
        "{kind}  {}{}all{}  回车{}",
        if numbers.is_empty() {
            String::new()
        } else {
            format!("可选 {numbers}（逗号多选）或 ")
        },
        if audio && !hls_only { "muxed:N / " } else { "" },
        if audio_only { "" } else { " / none" },
        if audio { "取默认" } else { "不选" }
    );
    loop {
        let line = answer(&prompt).await?;
        match line.as_str() {
            "" => {
                return Ok(if audio {
                    Renditions::Default
                } else {
                    Renditions::None
                });
            }
            "all" => return Ok(Renditions::All),
            "none" if !audio_only => return Ok(Renditions::None),
            _ => (),
        }
        if audio
            && !hls_only
            && let Some(n) = line.strip_prefix("muxed:").and_then(|n| n.parse().ok())
        {
            return Ok(Renditions::Muxed(n));
        }
        let mut selected = Vec::new();
        for token in line.split(',') {
            let Some(track) = token
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| choices.iter().find(|(idx, _)| *idx == i))
            else {
                selected.clear();
                break;
            };
            if selected.contains(&track.1) {
                selected.clear();
                break;
            }
            selected.push(track.1.clone());
        }
        if !selected.is_empty() {
            return Ok(Renditions::These(selected));
        }
        stderr("选项无效，请检查当前组的编号和重复项。")?;
    }
}

pub async fn choose(
    master: Option<&h::MasterInfo>,
    audio_only: bool,
    hls_only: bool,
) -> Result<Preference> {
    if let Some(m) = master {
        stderr(table(m).trim_end())?;
    } else {
        stderr(SINGLE)?;
    }
    stderr("输入编号后按回车，q 取消。")?;
    if hls_only {
        stderr("本地 HLS 原样保留分片中的内封流，只能选择独立轨道。")?;
    } else {
        stderr("内封音频 muxed:N 从 0 开始。")?;
    }
    let mut pref = Preference::default();
    let mut audio = Vec::new();
    let mut subs = Vec::new();
    if let Some(m) = master {
        let v = loop {
            let line = answer(&format!("变体  回车选择 {}", m.selected.variant.index)).await?;
            if line.is_empty() {
                break &m.selected.variant;
            }
            if let Some(v) = line.parse::<usize>().ok().and_then(|i| m.variants.get(i)) {
                break v;
            }
            stderr("变体编号无效，请重新输入。")?;
        };
        pref.variant = v.choice();
        for a in &m.audio {
            if v.audio_group.as_ref() == Some(&a.group) && (!hls_only || a.separate) {
                audio.push((a.index, a.choice()));
            }
        }
        for s in &m.subtitles {
            if v.subtitle_group.as_ref() == Some(&s.group) {
                subs.push((s.index, s.choice()));
            }
        }
    }
    if hls_only && audio.is_empty() {
        if master.is_none() {
            while !answer("回车保存全部分片，q 取消。").await?.is_empty() {
                stderr("只保存本地 HLS 时不筛选内封音频。")?;
            }
        }
    } else {
        pref.audio = pick(
            if hls_only { "独立音频" } else { "音频" },
            audio,
            true,
            audio_only,
            hls_only,
        )
        .await?;
    }
    if !audio_only {
        pref.subtitles = pick("字幕", subs, false, false, hls_only).await?;
    }
    Ok(pref)
}
