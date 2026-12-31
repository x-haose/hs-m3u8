//! 点播：拉取 init 段并检查分组，下载尚未完成的分片，再按计划组织合并输入。

mod plan;

use std::cmp::Reverse;
use std::ops::Range;
use std::sync::{Arc, RwLock};

use hs_m3u8_hls::{InitSection, Segment};
use hs_m3u8_remux::{Container, Streams};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub(crate) use self::plan::{Clipping, Plan};
use crate::fetch::{Direct, Fetcher, Item, ItemInfo, PriorityTarget, count_done};
use crate::http::Permit;
use crate::ident::Fingerprint;
use crate::output::{self, GroupTrack};
use crate::recheck::{Candidate, OnTransient, Recheck, recheck};
use crate::workdir::{self, Layout, SegmentName, SessionStart, WorkDir};
use crate::{
    Error, Progress, Stage, TrackKind, VodManifest, VodSegmentManifest, VodTrackManifest,
    WorkDirProblem, blocking,
};

/// 下载计划（`planner` 按开头往前多取的分片数给出，见 [`starts_in_time`]）中的 init 段与尚未完成的分片到任务目录 `dir`，返回
/// 定下的计划与合并输入；返回 `Ok` 即全部已在任务目录中。合并时 `merge`
/// 为各轨的取流方式与合并文件的容器：先下各组各轨的第一个分片，核对能否放进（见 [`output::check_merge`]），放不进的不必
/// 下完才报。
///
/// 任务目录里有已完成的分片时，先核对这次取到的是同一份内容（要核对哪些见 [`to_verify`]）：要核对的各组里已完成的分片重
/// 新下载第一个取得到的，与已存的比较（见 [`recheck`]，重试后仍是临时故障即如实上抛）。有组不同或都已取不到报
/// [`WorkDirProblem::SourceUnverified`]，都相同而记录有须核对的差别（见 [`WorkDir::source_change`]）时改记。分片名与时
/// 长相同的两个视频（只靠查询串区分的、同一视频的另一档、同一地址换了内容的）计划摘要相同，只能这样分开；按组核对，各视
/// 频共用的片头片尾（单独的组）不会让别的组蒙混过关。
///
/// init 段每次都重新拉取（地址常带每次会话不同的签名，内容决定文件名）；任一项失败时取消其余项并返回该错误，
/// 任务被取消时返回 [`Error::Cancelled`]。
/// 点播下载目标与清单暴露上下文。
pub(crate) struct DownloadTarget<'a> {
    pub dir: &'a WorkDir,
    pub track_kinds: &'a [TrackKind],
    pub manifest: &'a RwLock<Option<Arc<VodManifest>>>,
    pub priority: PriorityTarget,
    pub merge: Option<(&'a [Streams], Container)>,
}

pub(crate) async fn download(
    fetcher: &mut Fetcher,
    planner: impl Fn(usize) -> Result<Plan, Error>,
    target: DownloadTarget<'_>,
    progress: &watch::Sender<Progress>,
    mut incomplete: impl FnMut(ItemInfo, u64),
    cancel: &CancellationToken,
) -> Result<(Plan, Vec<Vec<GroupTrack>>), Error> {
    let DownloadTarget {
        dir,
        track_kinds,
        manifest,
        priority,
        merge,
    } = target;
    let direct = fetcher.direct();
    let layout = dir.layout();
    let mut plan = planner(0)?;
    let mut stored = StoredInits::default();
    let mut verified = false;
    if let Some((streams, container)) = merge
        && plan.clip().is_some()
    {
        // 进度只算最后定下的计划
        let scratch = watch::Sender::new(progress.borrow().clone());
        for lead_in in 1.. {
            let inits = store_inits(&direct, &plan, dir, &mut stored, &scratch, cancel).await?;
            let names = names(&plan, &inits);
            fetcher.observed.load(dir, names.clone(), cancel).await?;
            // 往前多取的分片下载之前，也要核对过已完成的
            if !verified {
                verified = verify_completed(fetcher, &plan, &names, dir, cancel).await?;
            }
            if starts_in_time(
                fetcher,
                &plan,
                &names,
                layout,
                (streams, container),
                &scratch,
            )
            .await?
            {
                break;
            }
            plan = planner(lead_in)?;
        }
    }
    progress.send_modify(|p| {
        p.stage = Stage::Downloading;
        for (track, (total, gap)) in plan.track_counts().enumerate() {
            p.segments_of(track, |s| {
                s.total += total;
                s.gap += gap;
            });
        }
    });
    let inits = store_inits(&direct, &plan, dir, &mut stored, progress, cancel).await?;
    plan.check_inits(&inits)?;
    let mut names = names(&plan, &inits);
    fetcher.observed.load(dir, names.clone(), cancel).await?;
    if !verified {
        verify_completed(fetcher, &plan, &names, dir, cancel).await?;
    }

    *manifest
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Arc::new(build_manifest(&names, track_kinds)));
    let mut items = items(&plan, &names, layout);
    if let Some((streams, container)) = merge {
        let heads = plan
            .groups
            .iter()
            .flat_map(|ranges| ranges.iter().enumerate())
            .filter(|(_, range)| !range.is_empty())
            .filter_map(|(track, range)| items[track][range.start].take())
            .collect();
        fetch(fetcher, heads, progress).await?;
        let groups: Vec<(usize, Vec<GroupTrack>)> = group_input(&plan, &names, layout, |range| {
            range.start..range.end.min(range.start + 1)
        })
        .into_iter()
        .enumerate()
        .collect();
        let streams_vec = streams.to_vec();
        let root = layout.root().to_path_buf();
        let check_groups = groups.clone();
        let check_streams = streams_vec.clone();
        let check_root = root.clone();
        let check_res = blocking(move || {
            output::check_merge(&check_streams, &check_groups, container, &check_root)
        })
        .await?;
        if let Err(err) = check_res {
            let can_filter_ads = plan.clip().is_none()
                && plan.groups.len() >= 2
                && matches!(
                    err,
                    Error::Unsupported(crate::Unsupported::Merge(
                        crate::MergeUnsupported::ParamsChanged { .. }
                            | crate::MergeUnsupported::LayoutChanged { .. }
                            | crate::MergeUnsupported::ConfigChanged { .. }
                    ))
                );
            let dominant = if can_filter_ads {
                let durations_us = plan.group_durations_us();
                blocking(move || {
                    output::pick_dominant_compatible_groups(
                        &streams_vec,
                        &groups,
                        &durations_us,
                        container,
                        &root,
                    )
                })
                .await??
            } else {
                None
            };
            let Some(keep) = dominant else {
                return Err(err);
            };
            // 从进度中扣除被剔除异构短插播组的计划总数与已预取首片计数
            let mut dropped_head_stats: Vec<(usize, u64, u64)> = Vec::new();
            let mut dropped_totals = vec![0usize; plan.tracks.len()];
            for (g_idx, ranges) in plan.groups.iter().enumerate() {
                if keep[g_idx] {
                    continue;
                }
                for (track, range) in ranges.iter().enumerate() {
                    if range.is_empty() {
                        continue;
                    }
                    dropped_totals[track] += range.len();
                    let head_name = names[track][range.start];
                    let head_path = layout.segment(track, &head_name);
                    let head_len = tokio::fs::metadata(&head_path).await.map_or(0, |m| m.len());
                    dropped_head_stats.push((track, head_name.duration_us, head_len));
                }
            }
            progress.send_modify(|p| {
                for (track, count) in dropped_totals.iter().enumerate() {
                    if *count > 0 {
                        p.segments_of(track, |s| s.total = s.total.saturating_sub(*count));
                    }
                }
                for &(track, dur_us, len) in &dropped_head_stats {
                    p.remove_segment(track, dur_us, len);
                }
            });
            let keep_seg = plan.retain_groups(&keep);
            let new_starts = plan.segment_starts_us();
            for t in 0..plan.tracks.len() {
                let mut mask = keep_seg[t].iter().copied();
                names[t].retain(|_| mask.next().unwrap_or(false));
                let mut mask_items = keep_seg[t].iter().copied();
                items[t].retain(|_| mask_items.next().unwrap_or(false));
                for (slot, &start_us) in items[t].iter_mut().zip(&new_starts[t]) {
                    if let Some(item) = slot.as_mut() {
                        item.start_us = start_us;
                    }
                }
            }
            *manifest
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(Arc::new(build_manifest(&names, track_kinds)));
        }
    }
    let rest = items.into_iter().flatten().flatten().collect();
    fetcher.set_priority_source(priority);
    fetch(fetcher, rest, progress).await?;
    fetcher
        .verify(progress, |id, result, at| {
            if let Err(Error::Segment { cause, .. }) = &result
                && matches!(**cause, Error::Incomplete { .. })
            {
                incomplete(id, at);
            }
            count_done(progress, id, result?);
            Ok(())
        })
        .await?;
    let groups = group_input(&plan, &names, layout, Range::clone);
    Ok((plan, groups))
}

/// 只要一段时，第一条音视频轨下载的第一个分片里有不晚于起点的关键帧，或前面没有可以多取的了。分片多以关键帧开头，不是时
/// （关键帧间隔比分片长）要往前多取，不然起点处的画面解不出。下载这个分片，计入 `scratch`。
async fn starts_in_time(
    fetcher: &mut Fetcher,
    plan: &Plan,
    names: &[Vec<SegmentName>],
    layout: &Layout,
    (streams, container): (&[Streams], Container),
    scratch: &watch::Sender<Progress>,
) -> Result<bool, Error> {
    let clipping = plan.clip().expect("只要一段时才调用");
    if !clipping.extendable() {
        return Ok(true);
    }
    let track = streams
        .iter()
        .position(|s| *s != Streams::Subtitles)
        .expect("至少一条音视频轨");
    let first = plan.groups[0][track].start;
    let item = items(plan, names, layout)[track][first].take();
    fetch(fetcher, item.into_iter().collect(), scratch).await?;
    let head = GroupTrack::of(layout, track, &names[track][first..=first]);
    let (streams, start) = (streams[track].clone(), clipping.lead());
    let root = layout.root().to_path_buf();
    blocking(move || output::decodable_at(&head, streams, container, start, &root)).await?
}

/// 各轨各分片的下载项：`items[t][i]` 为第 t 条轨第 i 个分片的，先下的取走后为 None。
fn items(plan: &Plan, names: &[Vec<SegmentName>], layout: &Layout) -> Vec<Vec<Option<Item>>> {
    let starts = plan.segment_starts_us();
    plan.tracks
        .iter()
        .zip(names)
        .zip(starts)
        .enumerate()
        .map(|(track, ((t, names), track_starts))| {
            t.segments
                .iter()
                .zip(names)
                .zip(track_starts)
                .map(|((segment, name), start_us)| {
                    Some(Item {
                        track,
                        segment: Box::new(segment.clone()),
                        name: *name,
                        start_us,
                        path: layout.segment(track, name),
                        init: layout.segment_init(track, name),
                    })
                })
                .collect()
        })
        .collect()
}

fn build_manifest(names: &[Vec<SegmentName>], kinds: &[TrackKind]) -> VodManifest {
    let tracks = names
        .iter()
        .enumerate()
        .map(|(idx, segs)| {
            let kind = kinds.get(idx).copied().unwrap_or(TrackKind::Video);
            let segments = segs
                .iter()
                .map(|n| VodSegmentManifest {
                    sequence: n.sequence,
                    discontinuity: n.discontinuity,
                    init_file: n.init.map(workdir::init_file_name),
                    duration_us: n.duration_us,
                    file_name: workdir::segment_file_name(n),
                })
                .collect();
            VodTrackManifest { kind, segments }
        })
        .collect();
    VodManifest { tracks }
}

/// 核对已完成的分片时每条轨最多核对几组：取已完成的字节数最多的，主体内容在其中，各视频共用的片头片尾这类小组排在
/// 后面；有十几个以上共用组、每个都比主体已完成的部分大的播放列表实际上没有，而每片一组的播放列表不必把已完成的都
/// 重下一遍。
const RECHECK_GROUPS: usize = 16;

/// 每组最多试几个已完成的分片：取不到（404/410）的才换下一个，一次很快的请求；滚动删除旧分片的回看源可能要多试几个。
const RECHECK_TRIES: usize = 16;

/// 见 [`download`]：要核对的组里已完成的分片重新下载，与已存的比较；都相同而记录须核对时改记。计划里的都已完成、不必核对时
/// 返回 false。
async fn verify_completed(
    fetcher: &Fetcher,
    plan: &Plan,
    names: &[Vec<SegmentName>],
    dir: &WorkDir,
    cancel: &CancellationToken,
) -> Result<bool, Error> {
    let layout = dir.layout();
    // 截断片与完整响应必然不同，不得用作来源身份依据。补片也要先核对同组的正常片。
    let mut damaged = false;
    let groups = recheck_candidates(plan, names, layout, |track, name| {
        let missing = fetcher.observed.missing(track, name).is_some();
        damaged |= missing;
        !missing
    });
    let (tracks, changed) = (plan.tracks.len(), dir.source_change().is_some());
    // 按轨增量补下且来源未变时，仅对计划分片已全部在盘（且非符号链接）的复用轨道跳过重新联网核对
    // （保证完整视频零请求，而中断半完成的复用轨道仍须核对以防同地址内容变更被混拼）
    let reused_flags: Vec<bool> = (0..tracks).map(|t| dir.is_reused_track(t)).collect();
    let reused_paths: Vec<Vec<std::path::PathBuf>> = if !changed && !damaged {
        (0..tracks)
            .map(|t| {
                if reused_flags[t] {
                    names[t].iter().map(|n| layout.segment(t, n)).collect()
                } else {
                    Vec::new()
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let Some(picked) = blocking(move || -> Result<Option<Vec<Group>>, Error> {
        let groups = if !changed && !damaged {
            let mut complete_reused = vec![false; tracks];
            for t in 0..tracks {
                if reused_flags[t] {
                    let mut all_ok = true;
                    for path in &reused_paths[t] {
                        if workdir::completed_len(path)?.is_none() {
                            all_ok = false;
                            break;
                        }
                    }
                    complete_reused[t] = all_ok;
                }
            }
            groups
                .into_iter()
                .filter(|g| !complete_reused[g.track])
                .collect()
        } else {
            groups
        };
        to_verify(groups, tracks, changed || damaged)
    })
    .await??
    else {
        return Ok(false);
    };
    match recheck_all(&fetcher.direct(), picked, fetcher.limit(), cancel).await? {
        Recheck::Same => {}
        Recheck::Different | Recheck::Gone => {
            return Err(Error::WorkDir {
                path: layout.root().to_path_buf(),
                problem: WorkDirProblem::SourceUnverified,
            });
        }
    }
    if changed {
        dir.adopt_record().await?;
    }
    Ok(true)
}

/// 计划里各组各轨的分片，作为核对的候选。
fn recheck_candidates(
    plan: &Plan,
    names: &[Vec<SegmentName>],
    layout: &Layout,
    mut include: impl FnMut(usize, SegmentName) -> bool,
) -> Vec<Group> {
    plan.groups
        .iter()
        .flat_map(|ranges| ranges.iter().enumerate())
        .map(|(track, range)| Group {
            track,
            candidates: range
                .clone()
                .filter(|&i| include(track, names[track][i]))
                .map(|i| Candidate {
                    segment: plan.tracks[track].segments[i].clone(),
                    stored: layout.segment(track, &names[track][i]),
                    init: layout.segment_init(track, &names[track][i]),
                })
                .collect(),
        })
        .collect()
}

/// 核对 `groups` 各组（见 [`recheck`]），至多 `limit` 组并发：都相同时为 [`Recheck::Same`]，否则为第一组不通过的结论
/// 或失败。有一组不通过或失败时其余的中止，等它们退出再返回：它们的请求与退避在任务结束之前收尾；其中 panic 的照样
/// 传出。
async fn recheck_all(
    direct: &Direct,
    groups: Vec<Group>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Recheck, Error> {
    let mut pending = groups.into_iter();
    let mut running = JoinSet::new();
    let verdict = loop {
        while running.len() < limit
            && let Some(Group { track, candidates }) = pending.next()
        {
            let (direct, cancel) = (direct.clone(), cancel.clone());
            running.spawn(async move {
                recheck(&direct, track, candidates, OnTransient::Fail, &cancel).await
            });
        }
        let Some(joined) = running.join_next().await else {
            break Ok(Recheck::Same);
        };
        let checked = match joined {
            Ok(checked) => checked,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => unreachable!("核对的任务不会被单独中止，运行时关闭时这里也不再被轮询"),
        };
        if !matches!(checked, Ok(Recheck::Same)) {
            break checked;
        }
    };
    running.abort_all();
    while let Some(joined) = running.join_next().await {
        if let Err(e) = joined
            && e.is_panic()
        {
            std::panic::resume_unwind(e.into_panic());
        }
    }
    verdict
}

/// 一个不连续段组里第 `track` 条轨的分片。
struct Group {
    track: usize,
    candidates: Vec<Candidate>,
}

/// `groups`（各组各轨的分片，`tracks` 为轨数）里要核对的：计划里的分片都已完成、记录也没有须核对的差别（`changed` 为
/// false，见 [`WorkDir::source_change`]）时为 None：这次不下载，又是上次那个请求，没有可核对的必要；否则每条轨已完成的
/// 字节数最多的至多 [`RECHECK_GROUPS`] 组，各组已完成的分片按字节数从大到小、至多 [`RECHECK_TRIES`] 个（大的不像黑场、
/// 静音那样容易彼此相同）。
fn to_verify(
    groups: Vec<Group>,
    tracks: usize,
    changed: bool,
) -> Result<Option<Vec<Group>>, Error> {
    let mut all_done = true;
    // 各轨各组：(已完成的字节数, 按字节数从大到小的已完成分片)
    let mut by_track: Vec<Vec<(u64, Vec<Candidate>)>> = (0..tracks).map(|_| Vec::new()).collect();
    for Group { track, candidates } in groups {
        let mut sized = Vec::new();
        for candidate in candidates {
            match workdir::completed_len(&candidate.stored)? {
                Some(len) => sized.push((len, candidate)),
                None => all_done = false,
            }
        }
        if sized.is_empty() {
            continue;
        }
        let total = sized.iter().map(|(len, _)| len).sum();
        sized.sort_by_key(|(len, _)| Reverse(*len));
        let largest = sized.into_iter().take(RECHECK_TRIES).map(|(_, c)| c);
        by_track[track].push((total, largest.collect()));
    }
    if all_done && !changed {
        return Ok(None);
    }
    let mut picked = Vec::new();
    for (track, mut groups) in by_track.into_iter().enumerate() {
        groups.sort_by_key(|(total, _)| Reverse(*total));
        picked.extend(
            groups
                .into_iter()
                .take(RECHECK_GROUPS)
                .map(|(_, candidates)| Group { track, candidates }),
        );
    }
    Ok(Some(picked))
}

/// 下载 `items` 中尚未在任务目录里的，已在的计入进度；任一项失败时取消其余项并返回该错误。
async fn fetch(
    fetcher: &mut Fetcher,
    items: Vec<Item>,
    progress: &watch::Sender<Progress>,
) -> Result<(), Error> {
    let Split { pending, done } = blocking(move || split(items)).await??;
    progress.send_modify(|p| {
        for (item, len) in done {
            let id = ItemInfo::of(&item);
            fetcher.observe(item, len, 0);
            p.count_segment(id.track, id.name.duration_us, len);
        }
    });
    fetcher.push_all(pending);
    fetcher
        .drain(|id, result| {
            count_done(progress, id, result?);
            Ok(())
        })
        .await
}

/// 这次运行已拉取并存入的 init 段：轨号与 init 段、内容指纹、字节数。
#[derive(Default)]
struct StoredInits(Vec<((usize, InitSection), Fingerprint, u64)>);

/// 拉取并存入各轨的 init 段（`stored` 里有的不再拉取；按轨增量补下复用的既有轨道若盘上已存全部分片与对应 init 段，
/// 直接沿用本地 init 指纹而不发网络请求），返回 `inits[t][i]`：第 t 条轨 `inits[i]` 的内容指纹。
async fn store_inits(
    direct: &Direct,
    plan: &Plan,
    dir: &WorkDir,
    stored: &mut StoredInits,
    progress: &watch::Sender<Progress>,
    cancel: &CancellationToken,
) -> Result<Vec<Vec<Fingerprint>>, Error> {
    let layout = dir.layout();
    let mut all = Vec::with_capacity(plan.tracks.len());
    for (track, t) in plan.tracks.iter().enumerate() {
        let reused_local =
            if dir.source_change().is_none() && dir.is_reused_track(track) && !t.inits.is_empty() {
                let l = layout.clone();
                let segs = t.segments.clone();
                let inits_len = t.inits.len();
                let init_indices: Vec<Option<usize>> =
                    segs.iter().map(|s| t.init_index(s)).collect();
                blocking(move || resolve_reused_inits(&l, track, &segs, &init_indices, inits_len))
                    .await??
            } else {
                None
            };
        if let Some(resolved) = reused_local {
            let mut fingerprints = Vec::with_capacity(t.inits.len());
            for (init, (fingerprint, len)) in t.inits.iter().zip(resolved) {
                let key = (track, init.clone());
                if !stored.0.iter().any(|(k, ..)| *k == key) {
                    stored.0.push((key, fingerprint, len));
                }
                if !fingerprints.contains(&fingerprint) {
                    progress.send_modify(|p| p.add_bytes(track, len));
                }
                fingerprints.push(fingerprint);
            }
            all.push(fingerprints);
            continue;
        }
        let mut fingerprints: Vec<Fingerprint> = Vec::with_capacity(t.inits.len());
        for init in &t.inits {
            let key = (track, init.clone());
            let known = stored.0.iter().find(|(k, ..)| *k == key);
            let (fingerprint, len) = match known {
                Some(&(_, fingerprint, len)) => (fingerprint, len),
                None => {
                    let data = direct.fetch_init(init, Permit::Vod, cancel).await?;
                    let len = data.len() as u64;
                    let fingerprint = Fingerprint::of_content(&data);
                    workdir::store_init(layout, track, fingerprint, data).await?;
                    stored.0.push((key, fingerprint, len));
                    (fingerprint, len)
                }
            };
            // 内容相同的 init 段共用一个文件，字节数只计一次
            if !fingerprints.contains(&fingerprint) {
                progress.send_modify(|p| p.add_bytes(track, len));
            }
            fingerprints.push(fingerprint);
        }
        all.push(fingerprints);
    }
    Ok(all)
}

/// 尝试从盘上已落盘的分片名与 init 文件直接还原复用轨道的 init 指纹：全部所需 init 都能唯一匹配且对应 init 文件在盘
/// 时返回 `Some`，否则回退联网拉取。
fn resolve_reused_inits(
    layout: &Layout,
    track: usize,
    segments: &[Segment],
    init_indices: &[Option<usize>],
    inits_len: usize,
) -> Result<Option<Vec<(Fingerprint, u64)>>, Error> {
    let existing_inits = layout.existing_inits(track)?;
    let existing_segs = layout.existing_segments(track)?;
    let mut found: Vec<Option<(Fingerprint, u64)>> = vec![None; inits_len];
    for (seg, init_idx) in segments.iter().zip(init_indices) {
        let Some(idx) = *init_idx else { continue };
        let seg_id = Fingerprint::of_segment(&seg.uri, seg.byte_range);
        let mut matched_fps = existing_segs.iter().filter(|n| {
            n.session == 0
                && n.sequence == seg.sequence
                && n.discontinuity == seg.discontinuity
                && n.duration_us == seg.duration_us
                && n.id == seg_id
        });
        let Some(first_seg) = matched_fps.next() else {
            continue;
        };
        let Some(fp) = first_seg.init else { continue };
        if matched_fps.any(|other| other.init != Some(fp)) {
            return Ok(None);
        }
        let Some(&(_, len)) = existing_inits.iter().find(|(f, _)| *f == fp) else {
            continue;
        };
        if let Some((prev, _)) = found[idx]
            && prev != fp
        {
            return Ok(None);
        }
        found[idx] = Some((fp, len));
    }
    Ok(found.into_iter().collect())
}

/// 各轨各分片在任务目录中的名字；会话恒为 0。
fn names(plan: &Plan, inits: &[Vec<Fingerprint>]) -> Vec<Vec<SegmentName>> {
    plan.tracks
        .iter()
        .zip(inits)
        .map(|(track, inits)| {
            track
                .segments
                .iter()
                .map(|s| segment_name(s, track.init_index(s).map(|i| inits[i])))
                .collect()
        })
        .collect()
}

fn segment_name(segment: &Segment, init: Option<Fingerprint>) -> SegmentName {
    SegmentName {
        session: 0,
        start: SessionStart::Fresh,
        sequence: segment.sequence,
        discontinuity: segment.discontinuity,
        init,
        duration_us: segment.duration_us,
        id: Fingerprint::of_segment(&segment.uri, segment.byte_range),
    }
}

/// 计划中的项按是否已在任务目录中分成两份。
struct Split {
    pending: Vec<Item>,
    /// 已完成的项与其字节数
    done: Vec<(Item, u64)>,
}

fn split(items: Vec<Item>) -> Result<Split, Error> {
    let mut split = Split {
        pending: Vec::new(),
        done: Vec::new(),
    };
    for item in items {
        match workdir::completed_len(&item.path)? {
            Some(len) => split.done.push((item, len)),
            None => split.pending.push(item),
        }
    }
    Ok(split)
}

/// 计划中的不连续段组换成任务目录中的文件；`pick` 从各组各轨分片的下标范围里取要的部分（不为空）。
fn group_input(
    plan: &Plan,
    names: &[Vec<SegmentName>],
    layout: &Layout,
    pick: impl Fn(&Range<usize>) -> Range<usize>,
) -> Vec<Vec<GroupTrack>> {
    plan.groups
        .iter()
        .map(|ranges| {
            ranges
                .iter()
                .enumerate()
                .map(|(t, range)| GroupTrack::of(layout, t, &names[t][pick(range)]))
                .collect()
        })
        .collect()
}
