//! 续录时的会话判定期间：等各轨拿到候选（第一份有分片的播放列表），核对能否接着它最近的会话录，各轨都有
//! 结论后定下会话（规则见 [`super::session`]），再开始录。判定期间各轨照常刷新，拉到的都暂存起来，会话定下后
//! 按顺序处理；已有候选的轨在等本任务，不算停滞。字幕轨不参与判定（见 [`super::session`]）：拉到的照样暂存，不等它。

use std::time::Duration;

use hs_m3u8_hls::MediaPlaylist;
use tokio::time::Instant;

use super::session::{Decision, Start, Undecided, Verdict, Verdicts};
use super::track::Fetched;
use super::window::overlaps;
use super::{Phase, Recorder};
use crate::fetch::Timelines;
use crate::recheck::{Candidate, Recheck};
use crate::workdir::{SessionStart, WorkDir};
use crate::{Error, WorkDirProblem};

impl Recorder<'_> {
    /// 开始录制，`first` 为各轨首次拉到的播放列表。目录里没有录过的分片时直接定下第 0 个会话；否则开始判定：
    /// 已录满的轨这次不录，拿它核对作证据，其余以 `first` 作为判定期间拉到的第一份。
    pub(super) async fn start(
        &mut self,
        first: Vec<Fetched>,
        observed: &Timelines,
    ) -> Result<(), Error> {
        if matches!(self.phase, Phase::Decided { .. }) {
            let tracks = first.len();
            for (track, fetched) in first.into_iter().enumerate() {
                self.tracks[track].hold(fetched);
            }
            return self
                .enter_session(Decision::first(tracks, self.options.start))
                .await;
        }
        let max_us = self.max_us();
        for (track, fetched) in first.into_iter().enumerate() {
            if self.tracks[track].is_full(max_us) {
                self.verdicts().mark_full(track);
                if self.verdicts().judges(track) {
                    self.check(track, &fetched.playlist, observed);
                }
            } else {
                self.note(track, fetched, observed);
            }
        }
        self.decide_if_complete().await
    }

    /// 会话定下之前第 `track` 条轨刷新拿到一份播放列表。
    pub(super) async fn undecided(
        &mut self,
        track: usize,
        fetched: Fetched,
        observed: &Timelines,
    ) -> Result<(), Error> {
        self.note(track, fetched, observed);
        self.decide_if_complete().await
    }

    /// 第 `track` 条轨重叠的分片核对完：都已取不到时，要录的轨按接不上算（它们也录不到，另起会话不会重复），已录满
    /// 的轨为核对不了。
    pub(super) async fn checked(&mut self, track: usize, overlap: Recheck) -> Result<(), Error> {
        let verdicts = self.verdicts();
        let verdict = match overlap {
            Recheck::Same => Verdict::Matches,
            Recheck::Gone if verdicts.is_full(track) => Verdict::Unverifiable,
            Recheck::Different | Recheck::Gone => Verdict::Differs,
        };
        verdicts.conclude(track, verdict);
        self.decide_if_complete().await
    }

    /// 会话定下之前直播看起来已结束：还没拿到候选（也没有已录满）的音视频轨都没有内容，这次不录，不影响判定。
    pub(super) async fn drop_waiting(&mut self) -> Result<(), Error> {
        for track in 0..self.tracks.len() {
            let verdicts = self.verdicts();
            if !verdicts.judges(track) || verdicts.has_concluded(track) {
                continue;
            }
            if self.tracks[track].has_candidate() {
                continue;
            }
            self.tracks[track].end_undecided();
            self.verdicts().conclude(track, Verdict::Ended);
        }
        self.decide_if_complete().await
    }

    fn verdicts(&mut self) -> &mut Verdicts {
        match &mut self.phase {
            Phase::Deciding(verdicts) => verdicts,
            Phase::Decided { .. } => panic!("只有判定期间才收集各轨的结论"),
        }
    }

    /// 记下第 `track` 条轨拉到的播放列表是否列出了新分片、安排下次刷新；有分片时暂存，其中第一份开始核对。
    /// 还没拿到候选就拉到已结束而没有分片的，这条轨这次没有可录的，不影响判定。字幕轨只暂存（空而没结束的不暂存），会话定下后按顺序处理。
    fn note(&mut self, track: usize, fetched: Fetched, observed: &Timelines) {
        let judges = self.verdicts().judges(track);
        let t = &mut self.tracks[track];
        t.note_undecided(&fetched.playlist, fetched.started, Instant::now());
        if !judges {
            // 没有分片又没结束的不用处理：之后的刷新会再列出
            if !fetched.playlist.segments.is_empty() || fetched.playlist.ended {
                t.hold(fetched);
            }
            return;
        }
        if fetched.playlist.segments.is_empty() {
            if fetched.playlist.ended && !t.has_candidate() {
                t.end_undecided();
                self.verdicts().conclude(track, Verdict::Ended);
            }
            return;
        }
        if !t.has_candidate() {
            t.mark_candidate();
            self.check(track, &fetched.playlist, observed);
        }
        self.tracks[track].hold(fetched);
    }

    /// 核对第 `track` 条轨的 `playlist` 能否接着它最近的会话录；没有录过分片时没有可核对的，没有可核对的重叠（见
    /// [`overlaps`]）时直接得出：要录的轨接不上，已录满的轨核对不了。
    fn check(&mut self, track: usize, playlist: &MediaPlaylist, observed: &Timelines) {
        let dir: &WorkDir = self.dir;
        let verdicts = self.verdicts();
        let Some(recorded) = verdicts.recorded(track) else {
            verdicts.conclude(track, Verdict::Unrecorded);
            return;
        };
        let found: Vec<Candidate> = overlaps(recorded, playlist)
            .into_iter()
            // 截断片保留原序号供会话接续与缺口统计，不能用来逐字节核对来源。
            .filter(|segment| {
                observed
                    .missing(track, recorded.segments()[&segment.sequence])
                    .is_none()
            })
            .map(|segment| {
                let name = &recorded.segments()[&segment.sequence];
                Candidate {
                    stored: dir.layout().segment(track, name),
                    init: dir.layout().segment_init(track, name),
                    segment: segment.clone(),
                }
            })
            .collect();
        if found.is_empty() {
            let verdict = if verdicts.is_full(track) {
                Verdict::Unverifiable
            } else {
                Verdict::Differs
            };
            verdicts.conclude(track, verdict);
        } else {
            self.tasks.check(self.direct.clone(), track, found);
        }
    }

    /// 各轨都有结论时定下会话；本次的记录有须核对的差别而核对不上、会话编号已达上限时目录无法再用、另起的会话合并不进去
    /// 时报错（见 [`Undecided`]）。
    async fn decide_if_complete(&mut self) -> Result<(), Error> {
        let Phase::Deciding(verdicts) = &mut self.phase else {
            return Ok(());
        };
        if !verdicts.is_complete() {
            return Ok(());
        }
        let mut decision = match verdicts.decide() {
            Ok(decision) => decision,
            Err(Undecided::SessionsExhausted) => return Err(self.sessions_exhausted()),
            Err(Undecided::Unverified) => {
                return Err(Error::WorkDir {
                    path: self.dir.layout().root().to_path_buf(),
                    problem: WorkDirProblem::SourceUnverified,
                });
            }
            Err(Undecided::Unaligned(track)) => {
                return Err(Error::WorkDir {
                    path: self.dir.layout().root().to_path_buf(),
                    problem: WorkDirProblem::Unaligned { track },
                });
            }
        };
        if let Some(back) = self.continued_from(&decision) {
            for start in decision.tracks.iter_mut().flatten() {
                if matches!(start, Start::New(SessionStart::Fresh)) {
                    *start = Start::FromEnd(back);
                }
            }
        }
        self.enter_session(decision).await
    }

    /// 接着之前的会话录、而那个会话不是从窗口起点录的（见 [`crate::LiveStart`]）：它的起点离播放列表末尾多久，这个会话里还
    /// 没录到的轨也从那里起。有音视频轨从窗口起点录的，或不接着之前的会话时为 None，照旧从窗口起点录。
    fn continued_from(&self, decision: &Decision) -> Option<Duration> {
        let mut earliest = None;
        for ((start, track), &media) in decision.tracks.iter().zip(&self.tracks).zip(&self.media) {
            if let Some(Start::Continue(recorded)) = start
                && media
            {
                let back = track.held_after(recorded.skipped_through()?);
                earliest = earliest.max(Some(back));
            }
        }
        earliest
    }

    /// 定下会话：本次的记录有须核对的差别（见 [`WorkDir::source_change`]）而已核对上时改记；记下要录的轨的起点；各轨按
    /// 起点建窗口（这次不录的不建），开始逐份处理暂存的播放列表。
    async fn enter_session(&mut self, decision: Decision) -> Result<(), Error> {
        if decision.adopt && self.dir.source_change().is_some() {
            self.dir.adopt_record().await?;
        }
        self.decide(decision.session);
        let now = Instant::now();
        let max_us = self.max_us();
        for (track, start) in decision.tracks.into_iter().enumerate() {
            let t = &mut self.tracks[track];
            match start {
                None if !self.media[track] && !t.is_full(max_us) => t.skip_session(),
                start => t.enter_session(start, now),
            }
            self.prepare_next(track);
        }
        Ok(())
    }
}
