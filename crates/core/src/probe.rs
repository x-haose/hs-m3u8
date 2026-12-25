//! 探测：开始下载前拉取来源、按偏好选轨，看清来源有什么、会选中什么。

use tokio_util::sync::CancellationToken;

use crate::http::Http;
use crate::info::{MasterInfo, TrackInfo};
use crate::request::Source;
use crate::resolve::{Resolved, SubtitleScope};
use crate::{Error, resolve};

/// 探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// 来源是主播放列表时：可选的变体、音频与字幕（所选变体字幕组里的都读过媒体播放列表，标明能不能下），以及按
    /// [`Source::preference`] 选中的。新开的下载选的与它相同；探测
    /// 不读任务目录，续传时下载怎样选见 [`Source::preference`]，可能与它不同。来源本身是媒体播放列表时为 None
    pub master: Option<MasterInfo>,
    /// 所选各轨的概况，按轨号：第 0 条为所选变体（或来源本身），其后是各独立音频、各字幕（见 [`crate::Selected`]）
    pub tracks: Vec<TrackInfo>,
    /// 是否直播：有任一条音视频轨没有 EXT-X-ENDLIST（DASH 为 `type="dynamic"`；字幕播放列表写没写不算）。新开的下载按同一判定走直
    /// 播或点播；探测不读任务目录，续录中途直播已结束的，下载仍按直播继续
    pub live: bool,
}

/// 拉取来源并按偏好选轨；不下载分片，不碰任务目录。随返回的 future 被丢弃而取消。
pub(crate) async fn probe(http: &Http, source: &Source) -> Result<Probe, Error> {
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let resolved = resolve::resolve(
        http,
        source,
        None,
        resolve::ResolveMode::Normal { audio_only: false },
        SubtitleScope::Group,
        &cancel,
    )
    .await?
    .expect("没有记录的选轨时按偏好选，选不出即报错，不会是找不到记录");
    Ok(Probe::of(&resolved))
}

impl Probe {
    /// 没有记录的选轨、按偏好选出的 `resolved` 的概况。
    pub(crate) fn of(resolved: &Resolved) -> Probe {
        Probe {
            live: resolved.is_live(),
            master: resolved.master.as_ref().map(MasterInfo::of),
            tracks: resolved
                .tracks
                .iter()
                .map(|t| TrackInfo::of(&t.playlist))
                .collect(),
        }
    }
}
