use crate::{Result, io_error, stderr, tracks};
use h::{LiveEnd, MissReason, Progress, Stage, remux::Shape};
use hs_m3u8_core as h;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

pub fn enabled() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()
}

pub fn width() -> Option<usize> {
    terminal_size::terminal_size_of(io::stderr())
        .map(|(w, _)| usize::from(w.0))
        .filter(|w| *w > 1)
}

// 清单、文件名和错误原因都可能来自外部。控制字符不能参与终端排版。
pub fn safe(text: &str) -> String {
    text.replace(|c:char|c.is_control()||matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'),"�")
}

fn size(n: f64) -> String {
    for (factor, unit) in [(1073741824., "GiB"), (1048576., "MiB"), (1024., "KiB")] {
        if n >= factor {
            return format!("{:.1} {unit}", n / factor);
        }
    }
    format!("{n:.0} B")
}

#[derive(Default)]
pub struct Display {
    shown: bool,
    columns: usize,
    previous: Option<(Instant, u64)>,
    start: Option<(Instant, usize)>,
}

impl Display {
    pub fn finish(&mut self) -> Result<()> {
        if self.columns != 0 {
            stderr("")?;
            self.columns = 0;
        }
        Ok(())
    }

    pub fn show(
        &mut self,
        control: &h::JobControl,
        p: &Progress,
        record: bool,
        export: bool,
    ) -> Result<()> {
        if !export && !self.shown && !p.tracks.is_empty() {
            self.finish()?;
            match control.track_info() {
                Some(master) => stderr(tracks::table(master).trim_end())?,
                None => stderr(tracks::SINGLE)?,
            }
            if p.tracks[0].kind == h::TrackKind::Audio {
                stderr("仅输出音频。")?;
            }
            self.shown = true;
        }
        let now = Instant::now();
        let c = p.segments;
        let mut label = match p.stage {
            Stage::Preparing => "准备".to_string(),
            Stage::Downloading => format!("下载 {}/{}", c.done, c.total),
            Stage::Recording => format!("录制 {}片 {:.1}s", c.done, p.duration.as_secs_f64()),
            Stage::Writing => "写出".into(),
            Stage::Done => format!("完成 {}片", c.done),
        };
        if let Some(r) = p.retrying.last() {
            label = format!("重试 #{}  {label}", r.retry);
        }
        if p.refresh_errors.iter().any(Option::is_some) {
            label.insert_str(0, "刷新失败 ");
        }
        if p.merge_unsupported.is_some() {
            label.insert_str(0, "无法合并 ");
        }
        if let Some(w) = p.writing
            && p.stage == Stage::Writing
        {
            for (kind, count) in [("合并", w.merged), ("HLS", w.hls)] {
                if let Some(f) = count {
                    label.push_str(&format!(" {kind} {}/{}", f.done, f.total));
                }
            }
        }
        let mut parts = vec![label];
        if let Some((then, n)) = self.previous.replace((now, p.received))
            && now > then
            && matches!(p.stage, Stage::Downloading | Stage::Recording)
        {
            let rate = p.received.saturating_sub(n) as f64 / now.duration_since(then).as_secs_f64();
            parts.push(format!("{}/s", size(rate)));
        }
        if p.stage == Stage::Downloading {
            let (then, n) = *self.start.get_or_insert((now, c.done));
            let remaining = c.total.saturating_sub(c.done);
            if c.done > n && remaining > 0 {
                let seconds =
                    now.duration_since(then).as_secs_f64() * remaining as f64 / (c.done - n) as f64;
                parts.push(format!("约 {:.0}s", seconds.ceil()));
            }
        }
        if p.stage == Stage::Recording && record {
            if control.stop_requested() {
                parts.insert(0, "正在收尾，再按 Ctrl+C 取消".into());
            } else {
                parts.push("Ctrl+C 停止并保存".into());
            }
        }
        if c.failed > 0 || c.expired > 0 || c.gap > 0 {
            parts.push(format!(
                "失败 {} 过期 {} 缺口 {}",
                c.failed, c.expired, c.gap
            ));
        }
        if p.stage != Stage::Recording {
            parts.push(format!("{:.1}s", p.duration.as_secs_f64()));
        }
        parts.push(size(p.bytes as f64));
        let Some(cols) =
            width().filter(|_| std::env::var_os("TERM").as_deref() != Some("dumb".as_ref()))
        else {
            self.finish()?;
            return stderr(parts.join("  "));
        };
        let mut line = parts.remove(0);
        for part in parts {
            if line.width() + part.width() + 2 < cols {
                line.push_str("  ");
                line.push_str(&part);
            }
        }
        if self.columns >= cols || line.width() >= cols {
            self.finish()?;
            return stderr(line);
        }
        let padding = " ".repeat(self.columns.saturating_sub(line.width()));
        self.columns = line.width();
        let mut err = io::stderr().lock();
        write!(err, "\r{line}{padding}")
            .and_then(|()| err.flush())
            .map_err(io_error("写入", "stderr"))
    }
}

fn shape(s: &Shape) -> String {
    match s {
        Shape::Video {
            codec,
            width,
            height,
            ..
        } => format!("视频 {codec} {width}x{height}"),
        Shape::Audio {
            codec,
            sample_rate,
            channels,
        } => format!("音频 {codec} {sample_rate} Hz {channels} 声道"),
        Shape::Subtitle { codec } => format!("字幕 {codec}"),
    }
}

fn range(c: h::Clip) -> String {
    format!(
        "{:.3}–{} s",
        c.start.as_secs_f64(),
        c.end
            .map_or_else(|| "末尾".into(), |e| format!("{:.3}", e.as_secs_f64()))
    )
}

pub fn summary(out: &h::Output) -> Result<String> {
    let mut lines = vec![format!("已写出 {} 个音视频分片", out.segments)];
    if let Some(m) = &out.merged {
        let bytes = m
            .path
            .metadata()
            .map_err(io_error("读取成品大小", &m.path))?
            .len();
        lines.push(format!(
            "{}  {}",
            safe(&m.path.display().to_string()),
            size(bytes as f64)
        ));
        if let Some(c) = m.report.clip {
            lines.push(format!("实际裁切 {}", range(c)));
        }
        for (i, s) in m.report.streams.iter().enumerate() {
            lines.push(format!(
                "  {i}  {}  {:.3} s  {} 包",
                safe(&shape(&s.shape)),
                s.duration.as_secs_f64(),
                s.packets
            ));
            if s.skipped_without_dts > 0
                || s.skipped_before_keyframe > 0
                || s.discarded_corrupt_bytes > 0
                || s.discarded_cues > 0
            {
                lines.push(format!(
                    "    跳过无 DTS 包 {}、关键帧前包 {}、损坏字节 {}、字幕条目 {}",
                    s.skipped_without_dts,
                    s.skipped_before_keyframe,
                    s.discarded_corrupt_bytes,
                    s.discarded_cues
                ));
            }
        }
        for s in &m.report.unused {
            lines.push(safe(&format!(
                "未用 {:?} 流 {}  {}  {}",
                s.at,
                s.index,
                shape(&s.shape),
                s.language.as_deref().unwrap_or("-")
            )));
        }
    }
    if let Some(dir) = &out.hls {
        lines.push(safe(&format!(
            "HLS  {}  分片数据 {}",
            dir.join("index.m3u8").display(),
            size(out.bytes as f64)
        )));
    }
    for s in &out.subtitle_files {
        lines.push(safe(&format!(
            "字幕 {}  {} 条，丢弃 {} 条",
            s.path.display(),
            s.cues,
            s.discarded_cues
        )));
    }
    for m in &out.missed {
        let why = match &m.reason {
            MissReason::Gap => "来源标记 GAP".into(),
            MissReason::Expired => "已滑出窗口".into(),
            MissReason::Failed(e) => format!("下载失败 {e}"),
            MissReason::InitFailed(e) => format!("初始化段失败 {e}"),
            MissReason::Unmergeable => "所在组无法合并".into(),
            MissReason::NoMatchingDiscontinuity => "无对应音视频组".into(),
            MissReason::Unknown => "原因未记录".into(),
        };
        lines.push(safe(&format!(
            "缺口  会话 {} 轨道 {} 序号 {}–{}  {why}",
            m.session, m.track, m.first, m.last
        )));
    }
    if let Some(l) = &out.live {
        let end = match &l.end {
            None => "离线导出".to_string(),
            Some(LiveEnd::Stopped) => "已停止".into(),
            Some(LiveEnd::EndList) => "清单结束".into(),
            Some(LiveEnd::DurationReached) => "达到时长上限".into(),
            Some(LiveEnd::Broken { track, cause }) => {
                format!("轨道 {track} 中断，后续未录 {cause:?}")
            }
            Some(LiveEnd::Stalled { track, cause }) => format!("轨道 {track} 停滞 {cause:?}"),
        };
        lines.push(format!("直播  {} 个会话  {end}", l.session_count));
        for t in &l.unrecorded_tails {
            let at =
                t.at.map_or_else(String::new, |d| format!("约 {:.2} s 之后", d.as_secs_f64()));
            lines.push(format!(
                "缺口  会话 {} 字幕轨道 {} {at}尾部未录到",
                t.session, t.track
            ));
        }
    }
    for l in &out.leftovers {
        lines.push(safe(&l.to_string()));
    }
    Ok(lines.join("\n"))
}

pub fn failure(
    error: &h::Error,
    event: &serde_json::Value,
    incomplete: Option<h::Clip>,
    work: Option<&Path>,
    progress: Option<&Progress>,
    summary: Option<&str>,
) -> String {
    let mut lines = vec![safe(&error.to_string())];
    if let Some(c) = incomplete {
        lines.push(format!("估计缺失 {}", range(c)));
    }
    if let Some(done) = summary {
        lines.push(done.into());
    } else if let Some(value) = event.get("completed") {
        lines.push(format!("已完成 {value}"));
    } else if let (Some(dir), Some(p)) = (work, progress)
        && p.segments.done > 0
    {
        lines.push(safe(&format!(
            "任务目录 {}  已完成 {} 片，{}",
            dir.display(),
            p.segments.done,
            size(p.bytes as f64)
        )));
    }
    if let Some(leftovers) = event["leftovers"].as_array() {
        for l in leftovers {
            lines.push(safe(l["message"].as_str().expect("清理错误包含说明")));
        }
    }
    if let Some(delay) = error.retry_after() {
        lines.push(format!("至少等待 {:.1} 秒后再试。", delay.as_secs_f64()));
    }
    let hint = match event["kind"].as_str() {
        Some("output_exists" | "output_occupied") => {
            "请选择未占用的新路径。更换成品路径可用 -o，新元数据路径可用 --metadata。"
        }
        Some("selection") => "先用 hs-m3u8 probe 查看可选轨道和组，再调整选轨参数。",
        Some("merge_unsupported") => "保留任务目录，尝试同名 .mkv 或用 --hls 导出分片。",
        Some("work_dir") => "核对任务目录、来源与选轨。新任务请另外指定 --work-dir。",
        Some("invalid_input") => "用 hs-m3u8 download --help 等命令查看参数与示例。",
        Some("no_space") => "释放磁盘空间后重复原命令。",
        Some("http") if !error.retryable() => "检查地址、访问权限和请求头。",
        Some("manifest" | "integrity") => "检查地址是否返回有效清单和媒体分片。",
        _ if event.get("completed").is_some() => "成品或探测已完成，请检查输出与元数据路径。",
        _ if error.retryable() || progress.is_some_and(|p| p.segments.done > 0) => {
            "排除故障后重复原命令，可复用任务目录中已核验的分片。"
        }
        _ => "",
    };
    if !hint.is_empty() {
        lines.push(hint.into());
    }
    lines.join("\n")
}
