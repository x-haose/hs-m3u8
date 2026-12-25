//! 对已完成的本地成品文件按轨补下字幕与/或独立音轨，或混入本地外部轨道：
//! 先校验成品路径与可选 SHA-256 摘要，再仅拉取新增的字幕或独立音轨分片（绝不请求视频媒体播放列表与视频分片，
//! 视频数据网络请求严格为 0 字节），无损混流至临时文件回读校验后原子替换目标路径，失败时原文件完好无损。

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use hs_m3u8_hls::Renditions;
use hs_m3u8_remux::{
    Cancel, Container, Control, DiscontinuityGroup, ExternalAudio, ExternalInputs,
    ExternalSubtitle, FileInput, Label, MergeSubtitles, Streams, SubtitleMode, Track,
    WriteProgress,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::io_error;
use crate::fetch::Fetcher;
use crate::http::{Http, Permit};
use crate::job;
use crate::output::{self, GroupTrack, ResolvedOutput};
use crate::request::SupplementRequest;
use crate::resolve::{self, ResolveMode, SubtitleScope};
use crate::selection::{AudioStreams, track_kinds};
use crate::vod::{self, Plan};
use crate::workdir::{
    HlsRecord, LocalWorkDir, RecordKind, SUPPLEMENT_DIR, SelectionCheck, WorkDir,
    preference_digest, url_digest,
};
use crate::{Error, MergedOutput, Output, Progress, Stage, SubtitleFile, blocking};

/// 流式计算本地文件的 SHA-256 摘要（32 字节），供调用方保存并在后续补轨时经
/// [`crate::ExistingFile::expected_sha256`] 强核验文件未被替换或改动。
pub fn file_sha256(path: &Path) -> Result<[u8; 32], Error> {
    let mut file = File::open(path).map_err(io_error("读取", path))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(io_error("读取", path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

pub(crate) async fn run(
    request: SupplementRequest,
    mut output: ResolvedOutput,
    http: Option<Http>,
    cancel: CancellationToken,
    progress: watch::Sender<Progress>,
) -> Result<Output, Error> {
    // 1. 先加锁并恢复上次原地覆盖中断挪开的旧成品（commit::recover），再强核验已有成品身份与流结构
    let mut lock = job::prepare(&output).await?;
    let base_path = output::absolute_path(&request.base.path)?;
    let expected_sha256 = request.base.expected_sha256;
    let base_check_path = base_path.clone();
    let (base_streams, existing_sub_labels) =
        blocking(move || verify_base_file(&base_check_path, expected_sha256)).await??;
    let mut remote_audio: Vec<ExternalAudio> = Vec::new();
    let mut remote_subtitles: Vec<ExternalSubtitle> = Vec::new();
    let mut work_dir_handle: Option<WorkDir> = None;
    let mut local_dir_handle: Option<LocalWorkDir> = None;
    let mut downloaded_segments = 0usize;
    let mut downloaded_bytes = 0u64;
    let mut missed = Vec::new();

    // 2. 如提供了远程/本地清单，只拉取新增的独立音轨与字幕轨（绝不拉取视频播放列表或视频分片）
    if let (Some(source), Some(http)) = (&request.source, http) {
        let http = Arc::new(http);
        let want_audio =
            source.preference.audio != Renditions::None || source.rules.audio.is_some();
        let want_subtitles =
            source.preference.subtitles != Renditions::None || source.rules.subtitles.is_some();
        let resolved = resolve::resolve(
            &http,
            source,
            None,
            ResolveMode::Supplement {
                audio: want_audio,
                subtitles: want_subtitles,
            },
            SubtitleScope::Selected,
            &cancel,
        )
        .await?
        .expect("补轨模式不按旧记录找回");

        if resolved.tracks.iter().any(|t| !t.playlist.ended) {
            return Err(Error::InvalidInput("对已有成品补轨不支持直播清单".into()));
        }
        let streams = resolved.streams();
        if !streams.is_empty() {
            let clip = request.base.clip;
            let selection = resolved.selection_record();
            let audio_only = resolved.audio_only;
            let subtitle_only = resolved.subtitle_only;
            let tracks = resolved.tracks;
            let custom_key = request.key.is_some();
            let planner = |lead_in| {
                let clip_arg = clip.map(|c| (c, lead_in));
                Plan::new(tracks.clone(), &streams, custom_key, clip_arg)
            };
            let initial_plan = planner(0)?;
            let record = HlsRecord {
                preference_digest: preference_digest(source),
                url_digest: url_digest(&source.url),
                selection,
                audio_only,
                subtitle_only,
                audio_streams: AudioStreams::from(&source.preference.audio),
                clip,
                track_slots: Vec::new(),
                track_digests: initial_plan.track_digests(),
                kind: RecordKind::Vod {
                    plan_digest: initial_plan.digest(),
                },
            };
            let dir = WorkDir::open(
                output.work_dir.clone(),
                record,
                lock.take(),
                SelectionCheck::SameTracks,
            )
            .await?;
            let kinds = track_kinds(&streams);
            progress.send_modify(|p| p.set_tracks(&kinds));
            let mut fetcher = Fetcher::new(
                http,
                source.hooks.clone(),
                request.key,
                request.concurrency,
                &dir,
                Permit::Vod,
                &cancel,
            );
            let manifest_cell = OnceLock::new();
            let priority = Arc::new(Mutex::new(None));
            let (plan, groups) = vod::download(
                &mut fetcher,
                planner,
                vod::DownloadTarget {
                    dir: &dir,
                    track_kinds: &kinds,
                    manifest: &manifest_cell,
                    priority,
                    merge: None,
                },
                &progress,
                |_, _| {},
                &cancel,
            )
            .await?;

            missed = plan.missed();
            downloaded_segments = groups
                .iter()
                .flat_map(|g| g.iter().zip(&streams))
                .filter(|(_, s)| **s != Streams::Subtitles)
                .map(|(t, _)| t.segments.len())
                .sum();
            downloaded_bytes = progress.borrow().bytes;

            let stage_dir = dir.layout().root().join(SUPPLEMENT_DIR);
            let labels =
                crate::selection::track_labels(dir.record().selection.as_ref(), streams.len());
            let stage_clip = StageClip {
                audio: plan.clip().map(vod::Clipping::wanted),
                subtitles: plan.clip().map(vod::Clipping::clip),
                track_starts_us: plan.clip().map_or_else(
                    || vec![0; streams.len()],
                    |c| {
                        c.track_source_starts_us()
                            .iter()
                            .map(|&us| i64::try_from(us).unwrap_or(i64::MAX))
                            .collect()
                    },
                ),
            };
            let (built_audio, built_subs) = blocking({
                let cancel = cancel.clone();
                let work_root = dir.layout().root().to_path_buf();
                move || {
                    stage_remote_tracks(
                        &stage_dir, &streams, &labels, &groups, stage_clip, &cancel, &work_root,
                    )
                }
            })
            .await??;
            remote_audio = built_audio;
            remote_subtitles = built_subs;
            work_dir_handle = Some(dir);
        } else if request.external_audio.is_empty() && request.external_subtitles.is_empty() {
            return Err(Error::InvalidInput(
                "来源中没有选中任何可补下的音轨或字幕".into(),
            ));
        }
    }

    // 3. 汇总全部新增轨道并准备另存字幕输出路径（纯本地模式经受锁白名单 LocalWorkDir 管控，绝不误删非本库目录）
    if work_dir_handle.is_none() {
        local_dir_handle = Some(LocalWorkDir::open(output.work_dir.clone(), lock.take()).await?);
    }
    let stage_dir = output.work_dir.join(SUPPLEMENT_DIR);
    let mut all_ext_audio = remote_audio;
    if let Some(base_clip) = request.base.clip
        && !request.external_audio.is_empty()
    {
        let stage = stage_dir.clone();
        let user_audio = request.external_audio;
        let cancel_clone = cancel.clone();
        let work_root = output.work_dir.clone();
        let clipped_audio = blocking(move || {
            clip_external_audio(&stage, &user_audio, base_clip, &cancel_clone, &work_root)
        })
        .await??;
        all_ext_audio.extend(clipped_audio);
    } else {
        all_ext_audio.extend(request.external_audio);
    }
    let mut all_ext_subtitles = remote_subtitles;
    if let Some(base_clip) = request.base.clip
        && !request.external_subtitles.is_empty()
    {
        let stage = stage_dir.clone();
        let user_subs = request.external_subtitles;
        let clipped_subs =
            blocking(move || clip_external_subtitles(&stage, &user_subs, base_clip)).await??;
        all_ext_subtitles.extend(clipped_subs);
    } else {
        all_ext_subtitles.extend(request.external_subtitles);
    }

    if output.subtitles.as_ref().and_then(|s| s.files).is_some() {
        let mut sub_meta: Vec<(Option<String>, bool)> = Vec::new();
        if request.base.keep_subtitles {
            for label in &existing_sub_labels {
                sub_meta.push((label.language.clone(), label.forced));
            }
        }
        for sub in &all_ext_subtitles {
            sub_meta.push((sub.label.language.clone(), sub.label.forced));
        }
        let borrowed: Vec<(Option<&str>, bool)> =
            sub_meta.iter().map(|(l, f)| (l.as_deref(), *f)).collect();
        output = output.with_subtitle_files(&borrowed)?;
        let checked = output.clone();
        blocking(move || output::check_more(&checked)).await??;
    }

    // 4. 经过网络下载且提供了 expected_sha256 时在混流前二次复核，关闭 TOCTOU 窗口
    if work_dir_handle.is_some()
        && let Some(expected) = expected_sha256
    {
        let recheck_path = base_path.clone();
        blocking(move || {
            let actual = file_sha256(&recheck_path)?;
            if actual != expected {
                return Err(Error::BaseFileMismatch { path: recheck_path });
            }
            Ok(())
        })
        .await??;
    }
    // 5. 混流至 Commit 管理的临时文件并原子换上目标路径（无嵌套 .part.part，失败时原成品分毫未动）
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    progress.send_modify(|p| p.stage = Stage::Writing);

    let (merged_pending, container) = output
        .merged()
        .expect("validate 已确保补轨输出为单个合并文件");
    let merged_target = merged_pending.target().to_path_buf();
    let mode = match output.subtitles.as_ref() {
        Some(s) if s.embed => SubtitleMode::Embed,
        Some(s) if s.files.is_some() => SubtitleMode::CuesOnly,
        _ => SubtitleMode::Omit,
    };
    let keep_existing = request.base.keep_subtitles;
    let options_clone = output.clone();
    let cancel_clone = cancel.clone();
    let (merged, mut leftovers) = blocking(move || {
        output::commit_outputs(&options_clone, &cancel_clone, || {
            let (pending, _) = options_clone.merged().expect("补轨输出为合并文件");
            let token = cancel_clone.clone();
            let control = Control {
                cancel: Cancel::new(move || token.is_cancelled()),
                progress: WriteProgress::default(),
                clip: None,
            };
            let base_input = [FileInput {
                path: base_path,
                streams: base_streams,
            }];
            let external = ExternalInputs {
                audio: &all_ext_audio,
                subtitles: &all_ext_subtitles,
                timeline_offset_us: 0,
            };
            let sub_opts = MergeSubtitles {
                keep_existing,
                mode,
            };
            let written = hs_m3u8_remux::write_files_with_subtitles(
                &base_input,
                external,
                sub_opts,
                pending.temp(),
                container,
                &control,
            )
            .map_err(|e| output::remux_error(e, &options_clone.work_dir))?;
            output::write_subtitle_files(&options_clone, &written.subtitles)?;
            Ok(written)
        })
    })
    .await??;

    // 按白名单与持锁顺序安全清理工作目录
    if let Some(dir) = work_dir_handle {
        if !output.keep_work_dir {
            leftovers.extend(dir.remove().await);
        }
    } else if let Some(local_dir) = local_dir_handle
        && !output.keep_work_dir
    {
        leftovers.extend(local_dir.remove().await);
    }
    drop(lock);

    let subtitle_files = output
        .subtitle_files()
        .zip(&merged.subtitles)
        .map(|(file, cues)| SubtitleFile {
            path: file.target().to_path_buf(),
            cues: cues.cues.len(),
            discarded_cues: cues.discarded_cues,
        })
        .collect();
    progress.send_modify(|p| p.stage = Stage::Done);
    Ok(Output {
        merged: Some(MergedOutput {
            path: merged_target,
            container,
            report: merged.report,
        }),
        hls: None,
        subtitle_files,
        segments: downloaded_segments,
        bytes: downloaded_bytes,
        leftovers,
        missed,
        live: None,
    })
}

/// 核验已有成品存在且为普通文件、SHA-256 匹配，并探测其音视频流组合与内置文本字幕标注。
fn verify_base_file(
    path: &Path,
    expected_sha256: Option<[u8; 32]>,
) -> Result<(Streams, Vec<Label>), Error> {
    let meta = std::fs::metadata(path).map_err(io_error("读取", path))?;
    if !meta.is_file() {
        return Err(Error::InvalidInput(format!(
            "已有成品路径不是普通文件：{}",
            path.display()
        )));
    }
    if let Some(expected) = expected_sha256 {
        let actual = file_sha256(path)?;
        if actual != expected {
            return Err(Error::BaseFileMismatch {
                path: path.to_path_buf(),
            });
        }
    }
    let info = hs_m3u8_remux::probe_file_streams(path).map_err(|e| Error::Remux(Box::new(e)))?;
    let streams = match (info.has_video, info.audio_count) {
        (true, 1..) => Streams::AllAudio { video: true },
        (true, 0) => Streams::Video,
        (false, 1..) => Streams::AllAudio { video: false },
        (false, 0) => {
            return Err(Error::InvalidInput(format!(
                "已有成品文件中既没有视频流也没有音频流：{}",
                path.display()
            )));
        }
    };
    Ok((streams, info.subtitle_labels))
}

/// 按已有成品的时间线范围无损预裁切本地外部音轨并落盘到临时 MKV，与远程音轨及外部字幕保持同一时间基准。
fn clip_external_audio(
    stage_dir: &Path,
    audio: &[ExternalAudio],
    clip: hs_m3u8_remux::Clip,
    cancel: &CancellationToken,
    work_root: &Path,
) -> Result<Vec<ExternalAudio>, Error> {
    std::fs::create_dir_all(stage_dir).map_err(io_error("创建", stage_dir))?;
    let mut out = Vec::with_capacity(audio.len());
    for (idx, ext) in audio.iter().enumerate() {
        let path = stage_dir.join(format!("ext_audio_{idx}.mkv"));
        let token = cancel.clone();
        let control = Control {
            cancel: Cancel::new(move || token.is_cancelled()),
            progress: WriteProgress::default(),
            clip: Some(clip),
        };
        hs_m3u8_remux::write_files_with_subtitles(
            &[FileInput {
                path: ext.path.clone(),
                streams: ext.streams.clone(),
            }],
            ExternalInputs::default(),
            MergeSubtitles::default(),
            &path,
            Container::Matroska,
            &control,
        )
        .map_err(|e| output::remux_error(e, work_root))?;
        out.push(ExternalAudio {
            path,
            streams: Streams::AllAudio { video: false },
            label: ext.label.clone(),
        });
    }
    Ok(out)
}

/// 按已有成品的时间线范围裁切外部字幕并落盘到临时 WebVTT，使外部字幕与远程补下字幕保持同一时间基准。
fn clip_external_subtitles(
    stage_dir: &Path,
    subtitles: &[ExternalSubtitle],
    clip: hs_m3u8_remux::Clip,
) -> Result<Vec<ExternalSubtitle>, Error> {
    std::fs::create_dir_all(stage_dir).map_err(io_error("创建", stage_dir))?;
    let start_us = i64::try_from(clip.start.as_micros()).unwrap_or(i64::MAX);
    let end_us = clip.end.map_or(i64::MAX, |e| {
        i64::try_from(e.as_micros()).unwrap_or(i64::MAX)
    });
    let mut out = Vec::with_capacity(subtitles.len());
    for (idx, sub) in subtitles.iter().enumerate() {
        let bytes = std::fs::read(&sub.path).map_err(io_error("读取", &sub.path))?;
        let parsed = hs_m3u8_subtitle::parse_text(&bytes).map_err(|cause| {
            Error::Remux(Box::new(hs_m3u8_remux::Error::Subtitle {
                at: hs_m3u8_remux::Origin::Input(idx),
                path: sub.path.clone(),
                cause,
            }))
        })?;
        let mut cues = Vec::new();
        for mut cue in parsed.cues {
            let Some(s) =
                hs_m3u8_subtitle::TimestampMap::media_us(parsed.map.as_ref(), cue.start_us)
                    .and_then(|v| v.checked_add(sub.offset_us))
            else {
                continue;
            };
            let Some(e) = hs_m3u8_subtitle::TimestampMap::media_us(parsed.map.as_ref(), cue.end_us)
                .and_then(|v| v.checked_add(sub.offset_us))
            else {
                continue;
            };
            let shifted_start = s.max(start_us).saturating_sub(start_us);
            let shifted_end = e.min(end_us).saturating_sub(start_us);
            if shifted_end <= shifted_start {
                continue;
            }
            cue.start_us = shifted_start;
            cue.end_us = shifted_end;
            cues.push(cue);
        }
        hs_m3u8_subtitle::dedup(&mut cues);
        let path = stage_dir.join(format!("ext_sub_{idx}.vtt"));
        std::fs::write(&path, hs_m3u8_subtitle::webvtt(&cues)).map_err(io_error("写入", &path))?;
        out.push(ExternalSubtitle {
            path,
            label: sub.label.clone(),
            offset_us: 0,
        });
    }
    Ok(out)
}

struct StageClip {
    audio: Option<hs_m3u8_remux::Clip>,
    subtitles: Option<hs_m3u8_remux::Clip>,
    track_starts_us: Vec<i64>,
}

/// 把下载好的远程独立音轨与字幕轨分别落为临时 MKV 音频文件与对齐裁切后的 WebVTT 文件。
fn stage_remote_tracks(
    stage_dir: &Path,
    streams: &[Streams],
    labels: &[Label],
    groups: &[Vec<GroupTrack>],
    clip: StageClip,
    cancel: &CancellationToken,
    work_root: &Path,
) -> Result<(Vec<ExternalAudio>, Vec<ExternalSubtitle>), Error> {
    std::fs::create_dir_all(stage_dir).map_err(io_error("创建", stage_dir))?;
    let mut audio_out = Vec::new();
    let mut sub_tracks_indices = Vec::new();
    for (idx, stream) in streams.iter().enumerate() {
        if *stream == Streams::Subtitles {
            sub_tracks_indices.push(idx);
            continue;
        }
        // 单条独立音轨无损合成为临时 MKV 音频文件
        let track_path = stage_dir.join(format!("audio_{idx}.mkv"));
        let single_track = [Track {
            streams: stream.clone(),
            label: labels[idx].clone(),
        }];
        let single_groups: Vec<DiscontinuityGroup> = groups
            .iter()
            .map(|g| DiscontinuityGroup {
                tracks: vec![output::track_segments(&g[idx])],
            })
            .collect();
        let token = cancel.clone();
        let control = Control {
            cancel: Cancel::new(move || token.is_cancelled()),
            progress: WriteProgress::default(),
            clip: clip.audio,
        };
        hs_m3u8_remux::remux(
            &single_track,
            &single_groups,
            &track_path,
            Container::Matroska,
            SubtitleMode::Omit,
            &control,
        )
        .map_err(|e| output::remux_error(e, work_root))?;
        audio_out.push(ExternalAudio {
            path: track_path,
            streams: Streams::AllAudio { video: false },
            label: labels[idx].clone(),
        });
    }
    let mut sub_out = Vec::new();
    if !sub_tracks_indices.is_empty() {
        let sub_groups: Vec<Vec<hs_m3u8_remux::TrackSegments>> = groups
            .iter()
            .map(|g| {
                sub_tracks_indices
                    .iter()
                    .map(|&i| output::track_segments(&g[i]))
                    .collect()
            })
            .collect();
        let sub_starts: Vec<i64> = sub_tracks_indices
            .iter()
            .map(|&i| clip.track_starts_us.get(i).copied().unwrap_or(0))
            .collect();
        let aligned = hs_m3u8_remux::align_subtitles_from(&sub_groups, &sub_starts, clip.subtitles)
            .map_err(|e| output::remux_error(e, work_root))?;
        for (&track_idx, cues) in sub_tracks_indices.iter().zip(aligned) {
            let vtt_path: PathBuf = stage_dir.join(format!("sub_{track_idx}.vtt"));
            let text = hs_m3u8_subtitle::webvtt(&cues.cues);
            std::fs::write(&vtt_path, text).map_err(io_error("写入", &vtt_path))?;
            sub_out.push(ExternalSubtitle {
                path: vtt_path,
                label: labels[track_idx].clone(),
                offset_us: 0,
            });
        }
    }
    Ok((audio_out, sub_out))
}
