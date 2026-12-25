//! 任务编排：点播下载、直播录制、直播只合并三条流程，共用写出与收尾。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hs_m3u8_remux::Streams;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::fetch::Fetcher;
use crate::http::{Http, Permit};
use crate::info::Selected;
use crate::live::{self, Context, Outcome};
use crate::output::{self, Content, ResolvedOutput};
use crate::request::JobRequest;
use crate::resolve::{self, ResolveMode, Resolved, SubtitleScope};
use crate::selection::track_kinds;
use crate::vod::{self, Plan};
use crate::workdir::{
    self, HlsRecord, Lock, RecordKind, Recorded, SelectionCheck, Stored, WorkDir,
    preference_digest, read_resumable, url_digest,
};
use crate::{
    Error, JobType, Leftover, LeftoverKind, LiveReport, Output, Progress, Stage, UnrecordedTail,
    Unsettled, WorkDirProblem, blocking,
};

/// 一次运行用到的共享对象。
struct Task {
    request: JobRequest,
    /// 校验过的 `request.output`
    output: ResolvedOutput,
    http: Arc<Http>,
    cancel: CancellationToken,
    stop: CancellationToken,
    progress: watch::Sender<Progress>,
    info: Arc<crate::JobInfo>,
}

pub(crate) async fn run(
    request: JobRequest,
    output: ResolvedOutput,
    http: Http,
    cancel: CancellationToken,
    stop: CancellationToken,
    progress: watch::Sender<Progress>,
    info: Arc<crate::JobInfo>,
) -> Result<Output, Error> {
    let lock = prepare(&output).await?;
    let task = Task {
        request,
        output,
        http: Arc::new(http),
        cancel,
        stop,
        progress,
        info,
    };
    let (request, root) = (&task.request, &task.output.work_dir);
    let preference = preference_digest(&request.source);
    // 任务目录里有可续的记录时，选轨偏好不符在联网之前就报（WorkDir::open 加锁后照样核对）；相符时按记录的选轨找回同一
    // 条轨（重新选轨时两样都不做，按这次的偏好选）。记录的是直播且请求开启了直播时按直播继续，即使播放列表已出现
    // ENDLIST（中断期间直播结束了）。没开启直播时按点播运行，由 WorkDir::open 报类型不符；记录的是文件任务时同样由它
    // 报：本次是点播还是直播要拉了播放列表才知道
    let recorded = match read_resumable(root.clone()).await? {
        Some(Recorded::Hls { record, .. }) => Some(*record),
        Some(Recorded::File(_)) | None => None,
    };
    if !request.reselect
        && !request.append
        && let Some(problem) = recorded
            .as_ref()
            .and_then(|r| r.preference_conflict(&preference))
    {
        return Err(Error::WorkDir {
            path: root.clone(),
            problem,
        });
    }
    let continuing_live = recorded
        .as_ref()
        .is_some_and(|r| matches!(r.kind, RecordKind::Live));
    let selection = recorded
        .as_ref()
        .filter(|_| !request.reselect && !request.append)
        .and_then(|r| r.selection.as_ref());
    let mode = if task.output.subtitles_only.is_some() {
        ResolveMode::SubtitleOnly
    } else {
        ResolveMode::Normal {
            audio_only: request.audio_only,
        }
    };
    let resolved = resolve::resolve(
        &task.http,
        &request.source,
        selection,
        mode,
        SubtitleScope::Selected,
        &task.cancel,
    )
    .await?
    .ok_or_else(|| Error::WorkDir {
        path: root.clone(),
        problem: WorkDirProblem::SelectionGone,
    })?;
    let selection = resolved.master.as_ref().map(|chosen| {
        if let Some(tracks) = &task.info.tracks {
            let master = crate::MasterInfo::of(chosen);
            let selected = master.selected.clone();
            tracks.set(master).expect("每个任务只解析一次初始清单");
            selected
        } else {
            Selected::of(chosen)
        }
    });
    request.check_selection(selection.as_ref())?;
    if resolved.audio_only {
        task.output.require_no_hls()?;
    }
    if task.output.merged().is_none()
        && request.source.rules.audio.is_some()
        && resolved
            .master
            .as_ref()
            .is_some_and(|m| !m.selection.embedded_audio.is_empty())
    {
        return Err(Error::InvalidInput(
            "本地 HLS 保留原始分片，按规则筛选内封音频需要指定合并文件".into(),
        ));
    }
    let kinds = track_kinds(&resolved.streams());
    task.progress.send_modify(|p| {
        p.selected = selection;
        p.set_tracks(&kinds);
    });
    if resolved.is_live() || continuing_live && request.live.is_some() {
        run_live(task, preference, resolved, lock).await
    } else {
        run_vod(task, preference, resolved, lock).await
    }
}

/// 任务开头、联网之前：先查各输出的路径建不建得出来（见 [`output::check_creatable`]），任务目录已存在时加锁（挡住
/// 同时使用它的任务），收拾上次写输出留下的，再检查各输出能否写（见 [`output::prepare`]）。返回的锁交给
/// [`WorkDir::open`]（文件任务为 [`workdir::FileDir::open`]）。
pub(crate) async fn prepare(output: &ResolvedOutput) -> Result<Option<Lock>, Error> {
    let options = output.clone();
    blocking(move || output::check_creatable(&options)).await??;
    let lock = WorkDir::lock_existing(output.work_dir.clone()).await?;
    let output = output.clone();
    blocking(move || output::prepare(&output)).await??;
    Ok(lock)
}

/// 按本次目标选轨（`target_record`，换源补轨时反映即将落盘的新轨）及可选导入的外部字幕加上另存的字幕文件（见
/// [`ResolvedOutput::with_subtitle_files`]），并在下载之前核对它们（见 [`output::check_more`]）。
async fn with_subtitle_files(
    output: &ResolvedOutput,
    dir: &WorkDir,
    external_subtitles: &[crate::remux::ExternalSubtitle],
) -> Result<ResolvedOutput, Error> {
    let target = dir.target_record();
    let mut subtitles: Vec<(Option<&str>, bool)> = target
        .selection
        .iter()
        .flat_map(|s| &s.subtitles)
        .map(|s| (s.language.as_deref(), s.forced))
        .collect();
    if subtitles.is_empty() && target.subtitle_only {
        // 单层媒体清单仅下字幕时无 selection，固定产出一个字幕文件
        subtitles.push((None, false));
    }
    for ext in external_subtitles {
        subtitles.push((ext.label.language.as_deref(), ext.label.forced));
    }
    let extended = output.with_subtitle_files(&subtitles)?;
    let checked = extended.clone();
    blocking(move || output::check_more(&checked)).await??;
    Ok(extended)
}

/// 直播：录制，再合并任务目录中录到的全部分片。
async fn run_live(
    mut task: Task,
    preference_digest: String,
    resolved: Resolved,
    lock: Option<Lock>,
) -> Result<Output, Error> {
    if task.request.clip.is_some() {
        return Err(Error::ClipLive);
    }
    let options = task.request.live.ok_or(Error::LiveNotEnabled)?;
    let custom_key = task.request.key.is_some();
    for t in &resolved.tracks {
        resolve::require_key_uris(&t.url, &t.playlist.segments, custom_key)?;
    }
    let record = HlsRecord {
        preference_digest,
        url_digest: url_digest(&task.request.source.url),
        selection: resolved.selection_record(),
        audio_only: resolved.audio_only,
        subtitle_only: resolved.subtitle_only,
        audio_streams: resolved.audio_streams,
        clip: None,
        track_slots: Vec::new(),
        track_digests: Vec::new(),
        kind: RecordKind::Live,
    };
    let dir = WorkDir::open(
        task.output.work_dir.clone(),
        record,
        lock,
        task.selection_check(),
    )
    .await?;
    task.output = with_subtitle_files(&task.output, &dir, &task.request.external_subtitles).await?;
    let mut fetcher = task.fetcher(&dir, Permit::Live);
    let ctx = Context {
        http: task.http.clone(),
        hooks: task.request.source.hooks.clone(),
        dir: &dir,
        fetcher: &mut fetcher,
        progress: &task.progress,
        cancel: &task.cancel,
        stop: &task.stop,
    };
    let streams = resolved.streams();
    if task.output.merged().is_none()
        && dir.selection_pending()
        && streams != dir.record().streams()
    {
        return Err(Error::InvalidInput(
            "改选已录分片内的音频需要指定合并文件".into(),
        ));
    }
    let merge = task
        .output
        .merged()
        .map(|(_, container)| (streams, container));
    let mut recording = live::record(ctx, resolved.tracks, options, merge).await?;
    if dir.selection_pending() {
        return Err(Error::WorkDir {
            path: dir.layout().root().to_path_buf(),
            problem: WorkDirProblem::SourceUnverified,
        });
    }
    fetcher
        .verify(&task.progress, |id, result, _| {
            match result {
                Ok(len) => crate::fetch::count_done(&task.progress, id, len),
                Err(error) => {
                    let Some(failure) = error.missable() else {
                        return Err(error);
                    };
                    recording.missed.push(crate::Missed {
                        session: id.name.session,
                        track: id.track,
                        first: id.name.sequence,
                        last: id.name.sequence,
                        reason: crate::MissReason::Failed(failure.kind()),
                    });
                    task.progress
                        .send_modify(|p| p.segments_of(id.track, |s| s.failed += 1));
                }
            }
            Ok(())
        })
        .await?;
    let streams = dir.record().streams();
    let mut stored = dir.scan(streams.len()).await?;
    let missing = fetcher.observed.exclude(&mut stored, &task.progress);
    let mut input = merge_live(&dir, &stored, streams, Some(recording), missing)?;
    input.external_audio = task.request.external_audio.clone();
    input.external_subtitles = task.request.external_subtitles.clone();
    task.finish(dir, input).await
}

/// 点播：下载计划中尚未完成的部分，再合并。
async fn run_vod(
    mut task: Task,
    preference_digest: String,
    resolved: Resolved,
    lock: Option<Lock>,
) -> Result<Output, Error> {
    let streams = resolved.streams();
    let selection = resolved.selection_record();
    let (tracks, custom_key) = (resolved.tracks, task.request.key.is_some());
    let clip = task.request.clip;
    let planner = |lead_in| {
        let clip = clip.map(|clip| (clip, lead_in));
        Plan::new(tracks.clone(), &streams, custom_key, clip)
    };
    let initial_plan = planner(0)?;
    let record = HlsRecord {
        preference_digest,
        url_digest: url_digest(&task.request.source.url),
        selection,
        audio_only: resolved.audio_only,
        subtitle_only: resolved.subtitle_only,
        audio_streams: resolved.audio_streams,
        clip,
        track_slots: Vec::new(),
        track_digests: initial_plan.track_digests(),
        kind: RecordKind::Vod {
            plan_digest: initial_plan.digest(),
        },
    };
    let dir = WorkDir::open(
        task.output.work_dir.clone(),
        record,
        lock,
        task.selection_check(),
    )
    .await?;
    task.output = with_subtitle_files(&task.output, &dir, &task.request.external_subtitles).await?;
    let mut fetcher = task.fetcher(&dir, Permit::Vod);
    let kinds = track_kinds(&streams);
    let merge = task
        .output
        .merged()
        .map(|(_, container)| (streams.as_slice(), container));
    let (plan, groups) = vod::download(
        &mut fetcher,
        planner,
        vod::DownloadTarget {
            dir: &dir,
            track_kinds: &kinds,
            manifest: &task.info.manifest,
            priority: task.info.priority.clone(),
            merge,
        },
        &task.progress,
        |id, at| {
            let before: Duration = tracks[id.track]
                .playlist
                .segments
                .iter()
                .take_while(|s| s.sequence != id.name.sequence)
                .map(|s| Duration::from_micros(s.duration_us))
                .sum();
            task.info
                .incomplete
                .set(crate::Clip {
                    start: before + Duration::from_micros(at),
                    end: Some(before + Duration::from_micros(id.name.duration_us)),
                })
                .expect("首个分片失败即结束点播");
        },
        &task.cancel,
    )
    .await?;
    let input = Content {
        streams,
        groups,
        selection: dir.record().selection.clone(),
        missed: plan.missed(),
        live: None,
        clip: plan.clip().cloned(),
        external_audio: task.request.external_audio.clone(),
        external_subtitles: task.request.external_subtitles.clone(),
    };
    task.finish(dir, input).await
}

/// 不联网，只合并任务目录中已录到的直播分片。
pub(crate) async fn merge_recorded(
    output: ResolvedOutput,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Output, Error> {
    let lock = prepare(&output).await?;
    let root = output.work_dir.clone();
    let record = match read_resumable(root.clone()).await? {
        None => return Err(Error::NothingRecorded),
        Some(Recorded::Hls { record, .. }) => *record,
        Some(Recorded::File(_)) => {
            return Err(Error::WorkDir {
                path: root,
                problem: WorkDirProblem::KindMismatch {
                    recorded: JobType::File,
                    current: JobType::Live,
                },
            });
        }
    };
    if let RecordKind::Vod { .. } = record.kind {
        return Err(Error::WorkDir {
            path: root,
            problem: WorkDirProblem::NotLiveRecording,
        });
    }
    if record.audio_only {
        output.require_no_hls()?;
    }
    if output.subtitles_only.is_some() && !record.subtitle_only {
        return Err(Error::InvalidInput(
            "仅输出字幕文件只支持纯字幕任务目录；从音视频录制另存字幕请使用 SubtitleOutput".into(),
        ));
    }
    if !record.audio_only && record.subtitle_only && output.subtitles_only.is_none() {
        return Err(Error::InvalidInput(
            "纯字幕任务目录只能输出字幕文件（Target::Subtitles）".into(),
        ));
    }
    let dir = WorkDir::open(root, record, lock, SelectionCheck::SameTracks).await?;
    let streams = dir.record().streams();
    let mut stored = dir.scan(streams.len()).await?;
    // 录到了字幕分片才要求字幕有去处：一片也没录到时什么都不会丢
    let recorded_subtitles = streams
        .iter()
        .zip(&stored.segments)
        .any(|(s, segments)| *s == Streams::Subtitles && !segments.is_empty());
    if recorded_subtitles {
        output.require_subtitle_use()?;
    }
    let output = with_subtitle_files(&output, &dir, &[]).await?;
    let kinds = track_kinds(&streams);
    progress.send_modify(|p| p.set_tracks(&kinds));
    live::count_stored(&stored, &progress);
    let mut observed = crate::fetch::Timelines::default();
    observed.recorded(&dir, &stored, &cancel).await?;
    let missing = observed.exclude(&mut stored, &progress);
    let content = merge_live(&dir, &stored, streams, None, missing)?;
    finish(dir, content, &output, &cancel, &progress).await
}

/// 放弃任务（见 [`crate::Engine::discard`]）：加锁，按记录收拾写到一半的输出，再删除任务目录（见
/// [`workdir::remove`]）。`cancel` 在步与步之间取消时停下，报 [`Error::Cancelled`]，锁随即放开。
pub(crate) async fn discard(
    root: PathBuf,
    unsettled: Unsettled,
    cancel: &CancellationToken,
) -> Result<Vec<Leftover>, Error> {
    let lock = match WorkDir::lock_existing(root.clone()).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return Ok(Vec::new()),
        Err(failure @ Error::VolumeUnavailable { .. }) if unsettled == Unsettled::Report => {
            return Ok(vec![Leftover {
                path: root,
                kind: LeftoverKind::WorkDir,
                cause: failure.to_string(),
            }]);
        }
        Err(failure) => return Err(failure),
    };
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let work_dir = root.clone();
    // 锁随收拾进阻塞线程：调用方中途丢弃这个 future 时，收拾照常做完才放锁，别的任务不会与它同时收拾
    let (mut leftovers, lock) = blocking(move || {
        output::recover_recorded(&work_dir, unsettled).map(|leftovers| (leftovers, lock))
    })
    .await??;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    leftovers.extend(workdir::remove(root, lock, cancel).await?);
    Ok(leftovers)
}

/// 第 `session` 个会话里第 `track` 条轨合并进输出的最后一个分片的结束时刻（见 [`UnrecordedTail::at`]）：之前各组按
/// 声明时长（音视频轨中最长的）首尾相接，加上这一组里这条轨各分片的声明时长；这个会话里它没有分片合并进输出时为 None。
fn tail_at(
    plan: &live::MergePlan,
    streams: &[Streams],
    session: u32,
    track: usize,
) -> Option<Duration> {
    let last = plan
        .keys
        .iter()
        .zip(&plan.groups)
        .rposition(|((s, _), group)| *s == session && !group[track].segments.is_empty())?;
    let declared =
        |segments: &[output::GroupSegment]| -> u64 { segments.iter().map(|s| s.duration_us).sum() };
    let before: u64 = plan.groups[..last]
        .iter()
        .map(|group| {
            group
                .iter()
                .zip(streams)
                .filter(|(_, s)| **s != Streams::Subtitles)
                .map(|(t, _)| declared(&t.segments))
                .max()
                .unwrap_or(0)
        })
        .sum();
    Some(Duration::from_micros(
        before + declared(&plan.groups[last][track].segments),
    ))
}

/// 合并直播录到的分片；`recording` 为本次运行的录制，只合并时为 None。
fn merge_live(
    dir: &WorkDir,
    stored: &Stored,
    streams: Vec<Streams>,
    recording: Option<Outcome>,
    mut missing: Vec<crate::Missed>,
) -> Result<Content, Error> {
    let plan = live::merge_plan(&stored.segments, &dir.record().streams(), dir.layout())?;
    if plan.groups.is_empty() {
        return Err(Error::NothingRecorded);
    }
    let (end, known, new_sessions, causes) = match recording {
        Some(r) => (Some(r.end), r.missed, r.new_sessions, r.tails),
        None => (None, Vec::new(), Vec::new(), Vec::new()),
    };
    missing.extend(known);
    let unrecorded_tails = dir
        .tails()
        .iter()
        .map(|&(session, track)| UnrecordedTail {
            session,
            track,
            at: tail_at(&plan, &streams, session, track),
            after: stored.segments[track]
                .iter()
                .filter(|f| f.name.session == session)
                .map(|f| f.name.sequence)
                .max(),
            cause: causes
                .iter()
                .find(|(s, t, _)| (*s, *t) == (session, track))
                .map(|(_, _, cause)| cause.clone()),
        })
        .collect();
    let report = LiveReport {
        end,
        session_count: plan.sessions,
        new_sessions,
        unrecorded_tails,
    };
    Ok(Content {
        streams,
        missed: live::report_missed(&plan, missing),
        groups: plan.groups,
        selection: dir.record().selection.clone(),
        live: Some(report),
        clip: None,
        external_audio: Vec::new(),
        external_subtitles: Vec::new(),
    })
}

impl Task {
    /// 打开任务目录时怎样比较所选的轨：增量补下时按轨匹配复用，重新选轨时只要求轨道结构相同。
    fn selection_check(&self) -> SelectionCheck {
        if self.request.append {
            SelectionCheck::Append
        } else if self.request.reselect {
            SelectionCheck::SameLayout
        } else {
            SelectionCheck::SameTracks
        }
    }

    /// 下载任务目录 `dir` 的分片的下载器；`permit` 见 [`Fetcher::new`]。
    fn fetcher(&self, dir: &WorkDir, permit: Permit) -> Fetcher {
        Fetcher::new(
            self.http.clone(),
            self.request.source.hooks.clone(),
            self.request.key,
            self.request.concurrency,
            dir,
            permit,
            &self.cancel,
        )
    }

    async fn finish(self, dir: WorkDir, content: Content) -> Result<Output, Error> {
        finish(dir, content, &self.output, &self.cancel, &self.progress).await
    }
}

/// 写出输出，按选项删除任务目录。取消在换上输出之前都生效（见 [`output::write`]）。
async fn finish(
    dir: WorkDir,
    content: Content,
    options: &ResolvedOutput,
    cancel: &CancellationToken,
    progress: &watch::Sender<Progress>,
) -> Result<Output, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    progress.send_modify(|p| p.stage = Stage::Writing);
    let bytes = progress.borrow().bytes;
    let output = output::write(dir, content, options, bytes, cancel, progress).await?;
    progress.send_modify(|p| p.stage = Stage::Done);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{GroupSegment, GroupTrack};

    fn track(durations: &[u64]) -> GroupTrack {
        GroupTrack {
            init: None,
            segments: durations
                .iter()
                .map(|&duration_us| GroupSegment {
                    path: PathBuf::new(),
                    duration_us,
                })
                .collect(),
            gaps: Vec::new(),
        }
    }

    /// 尾部的时刻：之前各组按音视频轨中最长的声明时长首尾相接，加上这一组里字幕轨的；这个会话里字幕轨没有分片的组不算。
    #[test]
    fn tail_times_add_up_the_groups_before() {
        let streams = [Streams::Video, Streams::Audio, Streams::Subtitles];
        let plan = live::MergePlan {
            groups: vec![
                vec![track(&[4, 4]), track(&[9]), track(&[4])],
                vec![track(&[2]), track(&[2]), track(&[1, 1])],
                vec![track(&[5]), track(&[5]), track(&[])],
                vec![track(&[3]), track(&[3]), track(&[])],
            ],
            keys: vec![(0, 0), (0, 1), (0, 2), (1, 0)],
            sessions: 2,
            unmergeable: Vec::new(),
            holes: Vec::new(),
        };
        let at = |session| tail_at(&plan, &streams, session, 2);
        assert_eq!(at(0), Some(Duration::from_micros(9 + 2)));
        assert_eq!(at(1), None);
    }
}
