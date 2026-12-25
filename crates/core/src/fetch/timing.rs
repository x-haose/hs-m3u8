//! 已取回与任务目录中已有的分片共用时间线。序号只在同一轨、同一录制会话内可比。

use std::collections::HashMap;
use std::path::Path;

use hs_m3u8_remux::{Streams, Timeline};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::error::io_error;
use crate::workdir::{self, SegmentName, Stored, WorkDir};
use crate::{Error, FetchErrorKind, MissReason, Missed, Progress, blocking};

struct Entry {
    name: SegmentName,
    timeline: Timeline,
    /// 续录之前留下的分片没有本次请求的地址，不能用旧签名补取。
    recorded: bool,
}

#[derive(Default)]
pub(crate) struct Timelines(HashMap<(usize, u32, u64), Entry>);

impl Timelines {
    pub(super) fn insert(&mut self, track: usize, name: SegmentName, timeline: Timeline) {
        self.0.insert(
            (track, name.session, name.sequence),
            Entry {
                name,
                timeline,
                recorded: false,
            },
        );
    }

    fn get(&self, track: usize, name: SegmentName) -> Option<&Entry> {
        self.0
            .get(&(track, name.session, name.sequence))
            .filter(|e| e.name == name)
    }

    pub(super) fn short(&self, track: usize, name: SegmentName) -> bool {
        self.get(track, name)
            .is_some_and(|e| e.timeline.short(name.duration_us))
    }

    pub(crate) fn missing(
        &self,
        track: usize,
        name: SegmentName,
    ) -> Option<(u64, &Timeline, &Timeline)> {
        let this = &self.get(track, name)?.timeline;
        let next = self
            .0
            .get(&(track, name.session, name.sequence.checked_add(1)?))?;
        if name.discontinuity != next.name.discontinuity || name.init != next.name.init {
            return None;
        }
        let at = this.missing_before(&next.timeline, name.duration_us)?;
        Some((at, this, &next.timeline))
    }

    pub(crate) async fn recorded(
        &mut self,
        dir: &WorkDir,
        stored: &Stored,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let names = stored
            .segments
            .iter()
            .map(|files| files.iter().map(|f| f.name).collect())
            .collect();
        self.load(dir, names, cancel).await
    }

    /// 每次最多读入一片和它的 init 段。试读过的分片不再分析，字幕在任务目录中已转成文本。
    pub(crate) async fn load(
        &mut self,
        dir: &WorkDir,
        names: Vec<Vec<SegmentName>>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let layout = dir.layout().clone();
        let streams = dir.target_record().streams();
        let cancel = cancel.clone();
        let mut observed = std::mem::take(self);
        *self = blocking(move || {
            let read = |path: &Path| std::fs::read(path).map_err(io_error("读取", path));
            for (track, files) in names.into_iter().enumerate() {
                if streams[track] == Streams::Subtitles {
                    continue;
                }
                let mut init = None;
                for name in files {
                    if cancel.is_cancelled() {
                        return Err(Error::Cancelled);
                    }
                    if observed.get(track, name).is_some() {
                        continue;
                    }
                    let path = layout.segment(track, &name);
                    if workdir::completed_len(&path)?.is_none() {
                        continue;
                    }
                    if let Some(id) = name.init
                        && !matches!(&init, Some((known, _)) if *known == id)
                    {
                        init = Some((id, read(&layout.init(track, id))?));
                    }
                    let bytes = name
                        .init
                        .and_then(|_| init.as_ref().map(|(_, data)| data.as_slice()));
                    if let Some(timeline) = Timeline::read(&read(&path)?, bytes) {
                        observed.0.insert(
                            (track, name.session, name.sequence),
                            Entry {
                                name,
                                timeline,
                                recorded: true,
                            },
                        );
                    }
                }
            }
            Ok(observed)
        })
        .await??;
        Ok(())
    }

    /// 旧直播片也可能在中断前尚未和下一片核对。只从本次合并输入剔除，不改动离线原件。
    pub(crate) fn exclude(
        &self,
        stored: &mut Stored,
        progress: &watch::Sender<Progress>,
    ) -> Vec<Missed> {
        let mut missing = Vec::new();
        for (track, files) in stored.segments.iter_mut().enumerate() {
            files.retain(|file| {
                let name = file.name;
                if self.get(track, name).is_some_and(|e| e.recorded)
                    && self.missing(track, name).is_some()
                {
                    missing.push(Missed {
                        session: name.session,
                        track,
                        first: name.sequence,
                        last: name.sequence,
                        reason: MissReason::Failed(FetchErrorKind::Incomplete),
                    });
                    progress.send_modify(|p| {
                        p.remove_segment(track, name.duration_us, file.len);
                        p.segments_of(track, |s| s.failed += 1);
                    });
                    return false;
                }
                true
            });
        }
        missing
    }
}
