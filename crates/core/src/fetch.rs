//! 下载器：拉取分片，解密、校验后写入任务目录；另提供不排队、不写盘的拉取（init 段、核对用的分片）。
//!
//! 分片可以随时加入（点播一次加入全部，直播随刷新加入）；同时在途的不超过任务的并发数，其余排队。
//! 每项完成后由驱动方取走结果（[`Fetcher::next`] / [`Fetcher::drain`]），据此更新进度、决定失败如何处理。

mod timing;
pub(crate) use timing::Timelines;

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hs_m3u8_hls::{InitSection, Segment};
use hs_m3u8_remux::{Streams, Timeline, fmp4};
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::crypto::decrypt;
use crate::error::{corrupt_fmp4, io_error};
use crate::hooks::{HookKind, Hooks, Purpose, run_hook};
use crate::http::{Http, Permit};
use crate::request::KeyOverride;
use crate::subtitles::to_webvtt;
use crate::verify::{Container, ContentError, check, decrypt_failure};
use crate::workdir::{self, SegmentName, WorkDir};
use crate::{Error, Progress};

/// 一项下载：第 `track` 条轨的分片，`name` 为它在任务目录中的名字，`path` 为由名字得出的写入位置，`init` 为它所用的
/// init 段在任务目录里的文件（排入下载之前已落盘；分片没有 init 段、不是 fMP4 时为 None）。
pub(crate) struct Item {
    pub track: usize,
    pub segment: Box<Segment>,
    pub name: SegmentName,
    /// 该分片在所在轨道播放时间线上的起始时刻（微秒），供边下边播快进时多轨同步提权；直播恒为 0
    pub start_us: u64,
    pub path: PathBuf,
    pub init: Option<PathBuf>,
}

/// 随结果返回的项的信息：哪条轨的哪个分片（序号、声明时长、所在的组等见 `name`）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ItemInfo {
    pub track: usize,
    pub name: SegmentName,
}

impl ItemInfo {
    pub(crate) fn of(item: &Item) -> Self {
        ItemInfo {
            track: item.track,
            name: item.name,
        }
    }
}

/// 一项的结果：成功时为写入的字节数。失败包装为 [`Error::Segment`]（取消除外）。
pub(crate) type Finished = (ItemInfo, Result<u64, Error>);

struct Ctx {
    http: Arc<Http>,
    hooks: Arc<dyn Hooks>,
    /// 任务目录
    work_dir: PathBuf,
    /// 有值时加密的分片都用它，不取 key
    key_override: Option<KeyOverride>,
    /// 分片与 key 的请求占哪一份引擎名额
    permit: Permit,
    /// 按轨号：这条轨是字幕（分片换成 WebVTT）
    subtitles: Vec<bool>,
    keys: Mutex<Keys>,
}

/// key 缓存最多记的地址数：远多于常见的并发数（同时在用的 key 不超过在途的分片数）；被淘汰的下次用到时重新拉取。
const KEY_CACHE: usize = 256;

/// 一个地址处理后的 16 字节 key，拉到后填入；同时取同一地址的只拉一次。
type KeyCell = Arc<OnceCell<[u8; 16]>>;

/// key 地址 → 处理后的 key，满了淘汰最久没用到的（见 [`KEY_CACHE`]）；在缓存里的地址只拉取一次。
#[derive(Default)]
struct Keys {
    /// 地址 → (key 所在的单元, 最近一次取用时的 `clock`)
    cells: HashMap<Url, (KeyCell, u64)>,
    /// 每次取用加一
    clock: u64,
}

impl Keys {
    /// 地址 `url` 的 key 所在的单元；没有时新建，满了先淘汰最久没用到的。
    fn cell(&mut self, url: &Url) -> KeyCell {
        self.clock += 1;
        if !self.cells.contains_key(url) && self.cells.len() >= KEY_CACHE {
            let oldest = self
                .cells
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(url, _)| url.clone())
                .expect("满了即非空");
            self.cells.remove(&oldest);
        }
        let (cell, used) = self.cells.entry(url.clone()).or_default();
        *used = self.clock;
        cell.clone()
    }
}

struct Written {
    len: u64,
    timeline: Option<Timeline>,
    tried: u32,
}

/// 边下边播快进提权时，单次提到队头的主轨预读分片数。
const PRIORITY_WINDOW_SEGMENTS: u64 = 32;
/// 伴随音轨/字幕轨相对目标播放点向前/向后的同步提权时间窗（微秒）。
const PRIORITY_SYNC_BEFORE_US: u64 = 5_000_000;
const PRIORITY_SYNC_AFTER_US: u64 = 120_000_000;

/// 外部快进提权目标 `(track, sequence)` 的共享槽位。
pub(crate) type PriorityTarget = Arc<Mutex<Option<(usize, u64)>>>;

pub(crate) struct Fetcher {
    ctx: Arc<Ctx>,
    limit: usize,
    pending: VecDeque<Item>,
    running: JoinSet<(Item, Result<Written, Error>)>,
    /// 按轨、会话与序号核对相邻分片，完成顺序不限。仅明显偏短的保留请求，确认缺失后扣除相应进度。
    pub(crate) observed: Timelines,
    short: HashMap<(usize, u32, u64), (Item, u64, u32)>,
    /// 外部通过 [`crate::JobControl::prioritize_segment`] 传入的最新快进提权请求 `(track, sequence)`
    priority: Option<PriorityTarget>,
    /// 任务取消令牌的子令牌；[`Fetcher::abort`] 只取消下载，不影响任务的其他部分
    abort: CancellationToken,
}

impl Fetcher {
    /// `dir` 为任务目录：各项的 init 段在其中，记录的选轨定下哪些轨是字幕（分片换成 WebVTT）；`permit` 为分片与 key
    /// 的请求占哪一份引擎名额（点播的或直播的，见 [`crate::Engine::new`]）。
    pub(crate) fn new(
        http: Arc<Http>,
        hooks: Arc<dyn Hooks>,
        key_override: Option<KeyOverride>,
        limit: NonZeroUsize,
        dir: &WorkDir,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Self {
        let subtitles = dir
            .target_record()
            .streams()
            .iter()
            .map(|s| *s == Streams::Subtitles)
            .collect();
        Fetcher {
            ctx: Arc::new(Ctx {
                http,
                hooks,
                work_dir: dir.layout().root().to_path_buf(),
                key_override,
                permit,
                subtitles,
                keys: Mutex::new(Keys::default()),
            }),
            limit: limit.get(),
            pending: VecDeque::new(),
            running: JoinSet::new(),
            observed: Timelines::default(),
            short: HashMap::new(),
            priority: None,
            abort: cancel.child_token(),
        }
    }

    /// 绑定外部快进提权通道（点播任务用）。
    pub(crate) fn set_priority_source(&mut self, source: PriorityTarget) {
        self.priority = Some(source);
    }

    /// 同时下载的分片数上限（任务的并发数）。
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    pub(crate) fn push(&mut self, item: Item) {
        self.pending.push_back(item);
        self.fill();
    }

    /// 批量排入全部待下载项后再统一调度，确保进入主下载前积压的快进提权能看到完整队列。
    pub(crate) fn push_all(&mut self, items: impl IntoIterator<Item = Item>) {
        self.pending.extend(items);
        self.fill();
    }

    /// 下一项的结果；没有排队也没有在途的项时为 None。
    pub(crate) async fn next(&mut self) -> Option<Finished> {
        let joined = self.running.join_next().await?;
        self.fill();
        let (item, result) = match joined {
            Ok(finished) => finished,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => unreachable!("下载项不会被单独中止；运行时关闭时驱动方也不再被轮询"),
        };
        let id = ItemInfo::of(&item);
        Some((
            id,
            result.map(|written| {
                if let Some(timeline) = written.timeline {
                    self.observed.insert(item.track, item.name, timeline);
                    self.observe(item, written.len, written.tried);
                }
                written.len
            }),
        ))
    }

    /// 裁切试读过的首片也会出现在最终计划里，沿用第一次拉取时已用掉的请求次数。
    pub(crate) fn observe(&mut self, item: Item, len: u64, tried: u32) {
        let name = item.name;
        if self.observed.short(item.track, name) {
            self.short
                .entry((item.track, name.session, name.sequence))
                .or_insert((item, len, tried));
        }
    }

    /// 相邻片都到齐后核对。缺片、换 init 段或跨不连续段时，没有可比的时间线。
    /// 确认截断的全部先从已完成文件中移除，再按原来的重试策略补取。
    pub(crate) async fn verify(
        &mut self,
        progress: &watch::Sender<Progress>,
        mut finish: impl FnMut(ItemInfo, Result<u64, Error>, u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut missing = Vec::new();
        for (_, (item, len, tried)) in self.short.drain() {
            if let Some((at, this, next)) = self.observed.missing(item.track, item.name) {
                missing.push((item, tried, at, (this, next), len));
            }
        }
        missing.sort_by_key(|(i, ..)| (i.track, i.name.session, i.name.sequence));
        for (item, _, _, _, len) in &missing {
            let path = item.path.clone();
            crate::blocking(move || {
                crate::busy::retrying(|| std::fs::remove_file(&path))
                    .map_err(io_error("删除", &path))
            })
            .await??;
            progress.send_modify(|p| p.remove_segment(item.track, item.name.duration_us, *len));
        }
        for (item, mut tried, at, short, _) in missing {
            let id = ItemInfo::of(&item);
            let segment = &item.segment;
            let result = async {
                if tried > 0 {
                    let error = Error::Incomplete {
                        url: Box::new(segment.uri.clone()),
                    };
                    self.ctx
                        .http
                        .wait_to_retry(
                            Purpose::Segment,
                            &segment.uri,
                            error,
                            &mut tried,
                            &self.abort,
                        )
                        .await?;
                } else {
                    tried = 1;
                }
                let (data, _) = fetch_segment(
                    &self.ctx,
                    item.track,
                    segment,
                    item.init.as_deref(),
                    &self.abort,
                    &mut tried,
                    Some(short),
                )
                .await?;
                let len = data.len() as u64;
                workdir::write(item.path, data).await?;
                Ok(len)
            }
            .await
            .map_err(|e| segment_error(id.track, segment, e));
            finish(id, result, at)?;
        }
        Ok(())
    }

    /// 不排队、不写盘地拉取分片的句柄，与本下载器共用 key 缓存。
    pub(crate) fn direct(&self) -> Direct {
        Direct {
            ctx: self.ctx.clone(),
        }
    }

    /// 丢弃排队的项并取消在途的项；在途的项随后以 [`Error::Cancelled`] 结束。
    pub(crate) fn abort(&mut self) {
        self.pending.clear();
        self.abort.cancel();
    }

    /// 等排队与在途的项全部结束。`on_finished` 处理每项结果，返回 `Err` 时取消其余项；
    /// 返回第一个真正的失败，其余项因此以 Cancelled 结束不覆盖它。
    pub(crate) async fn drain(
        &mut self,
        mut on_finished: impl FnMut(ItemInfo, Result<u64, Error>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut outcome = Ok(());
        while let Some((id, result)) = self.next().await {
            if let Err(e) = on_finished(id, result) {
                self.abort();
                if matches!(outcome, Ok(()) | Err(Error::Cancelled)) {
                    outcome = Err(e);
                }
            }
        }
        outcome
    }

    fn fill(&mut self) {
        if let Some(source) = &self.priority
            && let Some((track, sequence)) =
                source.lock().expect("提权通道持锁期间不会 panic").take()
        {
            reprioritize_pending(&mut self.pending, track, sequence);
        }
        while self.running.len() < self.limit
            && let Some(item) = self.pending.pop_front()
        {
            self.running
                .spawn(run(self.ctx.clone(), item, self.abort.clone()));
        }
    }
}

/// 将 `pending` 中满足目标 `(target_track, target_seq)` 及其后预读窗口（以及伴随音轨/字幕轨同期时间窗）的待下载项
/// 提到队头并按 `(start_us, track, sequence)` 交错排序，其余项保持原相对顺序。
fn reprioritize_pending(pending: &mut VecDeque<Item>, target_track: usize, target_seq: u64) {
    if pending.is_empty() {
        return;
    }
    let seq_end = target_seq.saturating_add(PRIORITY_WINDOW_SEGMENTS);
    let target_us = pending
        .iter()
        .filter(|item| {
            item.track == target_track
                && item.name.sequence >= target_seq
                && item.name.sequence < seq_end
        })
        .min_by_key(|item| item.name.sequence)
        .map(|item| item.start_us);
    let sync_range = target_us.map(|t| {
        (
            t.saturating_sub(PRIORITY_SYNC_BEFORE_US),
            t.saturating_add(PRIORITY_SYNC_AFTER_US),
        )
    });

    let mut boosted = Vec::new();
    let mut rest = VecDeque::with_capacity(pending.len());
    for item in pending.drain(..) {
        let in_primary = item.track == target_track
            && item.name.sequence >= target_seq
            && item.name.sequence < seq_end;
        let in_companion = item.track != target_track
            && sync_range.is_some_and(|(lo, hi)| item.start_us >= lo && item.start_us < hi);
        if in_primary || in_companion {
            boosted.push(item);
        } else {
            rest.push_back(item);
        }
    }
    if boosted.is_empty() {
        *pending = rest;
        return;
    }
    boosted.sort_by_key(|item| (item.start_us, item.track, item.name.sequence));
    let mut next = VecDeque::with_capacity(boosted.len() + rest.len());
    next.extend(boosted);
    next.extend(rest);
    *pending = next;
}

/// 立即拉取分片（经回调、解密、校验）与 init 段（解密、校验）的句柄，可交给后台任务；用于拉 init 段与续传、续录时
/// 核对内容。
#[derive(Clone)]
pub(crate) struct Direct {
    ctx: Arc<Ctx>,
}

impl Direct {
    /// 任务的请求给了自定义 key。
    pub(crate) fn custom_key(&self) -> bool {
        self.ctx.key_override.is_some()
    }

    /// 拉取第 `track` 条轨的一个分片，不写盘；`init` 见 [`Item`]。失败同排队下载的分片一样包装为
    /// [`Error::Segment`]（取消除外）。
    pub(crate) async fn fetch(
        &self,
        track: usize,
        segment: &Segment,
        init: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, Error> {
        fetch_segment(&self.ctx, track, segment, init, cancel, &mut 1, None)
            .await
            .map(|(data, _)| data)
            .map_err(|e| segment_error(track, segment, e))
    }

    /// 拉取 init 段，经 `on_init` 回调后解密并校验（见 [`check`]，须为 fMP4）；没写完的与请求的临时故障一起重试。
    /// `permit` 为 init 段与它的 key 的请求占哪一份引擎名额。IV 依次取自定义的、EXT-X-KEY 写明的，都没有时用
    /// [`INIT_IV`]。
    pub(crate) async fn fetch_init(
        &self,
        init: &InitSection,
        permit: Permit,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, Error> {
        let ctx = &self.ctx;
        let key = match &init.key {
            Some(k) => {
                let iv = ctx.key_override.and_then(|given| given.iv).or(k.iv);
                Some((
                    key(ctx, k.uri.as_ref(), permit, cancel).await?,
                    iv.unwrap_or(INIT_IV),
                ))
            }
            None => None,
        };
        ctx.http
            .retrying(Purpose::Init, &init.uri, cancel, || async move {
                let response = ctx
                    .http
                    .get_once(Purpose::Init, &init.uri, init.byte_range, permit, cancel)
                    .await?;
                let body = nonempty(response.body, &init.uri)?;
                let url = init.uri.clone();
                let body = run_hook(&ctx.hooks, HookKind::Init, move |hooks| {
                    hooks.on_init(&url, body)
                })
                .await?;
                let content = |e: ContentError| e.into_error(&init.uri);
                let mut data = match key {
                    Some((key, iv)) => decrypt(body, &key, &iv)
                        .map_err(|e| content(decrypt_failure(e, &Container::Fmp4Init)))?,
                    None => body,
                };
                check(&mut data, &Container::Fmp4Init).map_err(content)?;
                Ok(data)
            })
            .await
    }
}

/// 分片失败包装为 [`Error::Segment`]，取消原样返回。
fn segment_error(track: usize, segment: &Segment, error: Error) -> Error {
    match error {
        Error::Cancelled => Error::Cancelled,
        cause => Error::Segment {
            track,
            sequence: segment.sequence,
            url: Box::new(segment.uri.clone()),
            cause: Box::new(cause),
        },
    }
}

/// 一个分片成功后计入进度；`len` 为写入的字节数。
pub(crate) fn count_done(progress: &watch::Sender<Progress>, id: ItemInfo, len: u64) {
    progress.send_modify(|p| p.count_segment(id.track, id.name.duration_us, len));
}

async fn run(
    ctx: Arc<Ctx>,
    item: Item,
    cancel: CancellationToken,
) -> (Item, Result<Written, Error>) {
    let mut tried = 1;
    let result = async {
        let (data, timeline) = fetch_segment(
            &ctx,
            item.track,
            &item.segment,
            item.init.as_deref(),
            &cancel,
            &mut tried,
            None,
        )
        .await
        .map_err(|e| segment_error(item.track, &item.segment, e))?;
        let len = data.len() as u64;
        workdir::write(item.path.clone(), data).await?;
        Ok(Written {
            len,
            timeline,
            tried,
        })
    }
    .await;
    (item, result)
}

/// 拉取分片，经 `on_segment` 回调后解密（有自定义的 key、IV 时用它们）并校验内容（见 [`check`]，`init` 见 [`Item`]；解
/// 密失败见 [`decrypt_failure`]），字幕换成 WebVTT（见 [`to_webvtt`]）。请求、回调、解密与校验作为一次尝试，没写完的与请求的临时故障一起重试。来源标了
/// EXT-X-GAP 的分片不取（RFC 8216 4.4.4.7），交到这里是本库的错误。
async fn fetch_segment(
    ctx: &Ctx,
    track: usize,
    segment: &Segment,
    init: Option<&Path>,
    cancel: &CancellationToken,
    tried: &mut u32,
    short: Option<(&Timeline, &Timeline)>,
) -> Result<(Vec<u8>, Option<Timeline>), Error> {
    assert!(!segment.gap, "EXT-X-GAP 的分片在排入下载与核对之前已排除");
    let key = match &segment.key {
        Some(k) => {
            let iv = ctx.key_override.and_then(|given| given.iv).unwrap_or(k.iv);
            Some((key(ctx, k.uri.as_ref(), ctx.permit, cancel).await?, iv))
        }
        None => None,
    };
    let is_subtitle = *ctx
        .subtitles
        .get(track)
        .expect("分片的轨号在选轨的轨数以内");
    let (init, container) = match init {
        Some(path) => {
            let (init, trex) = stored_init(&ctx.work_dir, path).await?;
            (Some(init), Container::Fmp4 { trex })
        }
        None if is_subtitle => (None, Container::Text),
        None => (None, Container::Standalone),
    };
    let (init, container) = (init.as_deref(), &container);
    ctx.http
        .retrying_from(
            Purpose::Segment,
            &segment.uri,
            cancel,
            tried,
            || async move {
                let response = ctx
                    .http
                    .get_once(
                        Purpose::Segment,
                        &segment.uri,
                        segment.byte_range,
                        ctx.permit,
                        cancel,
                    )
                    .await?;
                let body = nonempty(response.body, &segment.uri)?;
                let url = segment.uri.clone();
                let data = run_hook(&ctx.hooks, HookKind::Segment, move |hooks| {
                    hooks.on_segment(&url, body)
                })
                .await?;
                let content = |e: ContentError| e.into_error(&segment.uri);
                let mut data = match key {
                    Some((key, iv)) => decrypt(data, &key, &iv)
                        .map_err(|e| content(decrypt_failure(e, container)))?,
                    None => data,
                };
                check(&mut data, container).map_err(content)?;
                if is_subtitle {
                    data = to_webvtt(data, init, segment).map_err(content)?;
                    return Ok((data, None));
                }
                let timeline = Timeline::read(&data, init);
                if let Some((short, next)) = short
                    && timeline.as_ref().is_none_or(|t| !t.repairs(short, next))
                {
                    return Err(Error::Incomplete {
                        url: Box::new(segment.uri.clone()),
                    });
                }
                Ok((data, timeline))
            },
        )
        .await
}

/// 加密的 init 段所用的 EXT-X-KEY 没写 IV（RFC 8216 4.3.2.5 要求写明）、也没有自定义的 IV 时用的 IV：同 hls.js，按序号
/// 0 算。猜错时 CBC 只错第一块：错在 ftyp 的长度或类型上时 init 段的校验拦下；只错在品牌字段上时拦不下，不影响解码。
const INIT_IV: [u8; 16] = [0; 16];

/// 解密用的 key：有自定义 key 时用它，否则按 EXT-X-KEY 的地址 `uri` 取（见 [`key_for`]，请求占 `permit`）。
async fn key(
    ctx: &Ctx,
    uri: Option<&Url>,
    permit: Permit,
    cancel: &CancellationToken,
) -> Result<[u8; 16], Error> {
    if let Some(given) = ctx.key_override {
        return Ok(given.key);
    }
    let url =
        uri.expect("没写 URI 的 EXT-X-KEY 在收下播放列表时已报错（见 resolve::require_key_uris）");
    key_for(ctx, url, permit, cancel).await
}

/// 源站返回空的内容（多为文件刚建出、还没写进内容）时为取自 `url` 的内容没写完。
fn nonempty(body: Vec<u8>, url: &Url) -> Result<Vec<u8>, Error> {
    if body.is_empty() {
        return Err(Error::Incomplete {
            url: Box::new(url.clone()),
        });
    }
    Ok(body)
}

/// 任务目录 `work_dir` 里的 init 段 `path` 与其中各轨的默认样本长度（见 [`fmp4::trex_sample_sizes`]）。init 段落盘前校验过，解析
/// 不了即目录里的文件被改动过。
async fn stored_init(work_dir: &Path, path: &Path) -> Result<(Vec<u8>, HashMap<u32, u32>), Error> {
    let init = tokio::fs::read(path)
        .await
        .map_err(io_error("读取", path))?;
    let trex = fmp4::trex_sample_sizes(&init);
    let trex = trex.map_err(|problem| corrupt_fmp4(work_dir, path, problem))?;
    Ok((init, trex))
}

/// 取 key：在缓存里的地址只拉取一次（见 [`Keys`]），同一地址正在拉取时等那次请求（它可能占着别的名额）。请求占
/// `permit`。`on_key` 回调不改时拉到的必须是 16 字节。拉取失败不缓存，下次重新拉取。请求与回调的错误包装为
/// [`Error::Key`]（取消除外）。
async fn key_for(
    ctx: &Ctx,
    url: &Url,
    permit: Permit,
    cancel: &CancellationToken,
) -> Result<[u8; 16], Error> {
    let cell = ctx
        .keys
        .lock()
        .expect("持锁期间只做 HashMap 的查找、插入与删除，不会 panic")
        .cell(url);
    let key = cell
        .get_or_try_init(|| async {
            let wrap = |e: Error| match e {
                Error::Cancelled => Error::Cancelled,
                e => Error::Key {
                    url: Box::new(url.clone()),
                    cause: Box::new(e),
                },
            };
            let body = ctx
                .http
                .get(Purpose::Key, url, None, permit, cancel)
                .await
                .map_err(wrap)?
                .body;
            let hook_url = url.clone();
            let (body, transformed) = run_hook(&ctx.hooks, HookKind::Key, move |hooks| {
                let transformed = hooks.on_key(&hook_url, &body)?;
                Ok((body, transformed))
            })
            .await
            .map_err(wrap)?;
            match transformed {
                Some(key) => Ok(key),
                None => <[u8; 16]>::try_from(body.as_slice()).map_err(|_| Error::KeyLength {
                    url: Box::new(url.clone()),
                    length: body.len(),
                }),
            }
        })
        .await?;
    Ok(*key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_cache_evicts_the_least_recently_used_address() {
        let url = |n: usize| Url::parse(&format!("https://keys.example/{n}")).unwrap();
        let mut keys = Keys::default();
        let first = keys.cell(&url(0));
        for n in 1..KEY_CACHE {
            keys.cell(&url(n));
        }
        // 再取用第 0 个：满了之后新地址淘汰的是第 1 个
        assert!(Arc::ptr_eq(&first, &keys.cell(&url(0))));
        keys.cell(&url(KEY_CACHE));
        assert_eq!(keys.cells.len(), KEY_CACHE);
        assert!(keys.cells.contains_key(&url(0)));
        assert!(!keys.cells.contains_key(&url(1)));
    }

    #[test]
    fn reprioritize_pending_hoists_window_and_syncs_companion_tracks() {
        use crate::ident::Fingerprint;
        use crate::workdir::SessionStart;

        let mk = |track: usize, seq: u64, start_us: u64| {
            let uri = Url::parse(&format!("https://media.example/{track}/{seq}.ts")).unwrap();
            let seg = Segment {
                uri: uri.clone(),
                duration_us: 4_000_000,
                sequence: seq,
                discontinuity: 0,
                local_offset_us: 0,
                byte_range: None,
                key: None,
                init: None,
                gap: false,
            };
            let name = SegmentName {
                session: 0,
                start: SessionStart::Fresh,
                sequence: seq,
                discontinuity: 0,
                init: None,
                duration_us: 4_000_000,
                id: Fingerprint::of_segment(&uri, None),
            };
            Item {
                track,
                segment: Box::new(seg),
                name,
                start_us,
                path: PathBuf::new(),
                init: None,
            }
        };

        let mut pending = VecDeque::new();
        for seq in 0..60 {
            pending.push_back(mk(0, seq, seq * 4_000_000));
        }
        for seq in 0..60 {
            pending.push_back(mk(1, seq, seq * 4_000_000));
        }
        // 快进到第 0 轨第 40 片（160s）：主轨 40..60 与伴随音轨同步时间窗（155s..280s -> 39..60）应交错提到队头
        reprioritize_pending(&mut pending, 0, 40);
        let head: Vec<(usize, u64)> = pending
            .iter()
            .take(6)
            .map(|i| (i.track, i.name.sequence))
            .collect();
        assert_eq!(
            head,
            vec![(1, 39), (0, 40), (1, 40), (0, 41), (1, 41), (0, 42)]
        );
        // 其余未提权分片保持原序（第 0 轨 0..40 仍在后面且未丢失）
        assert_eq!(pending.len(), 120);
        assert!(
            pending
                .iter()
                .skip(41)
                .any(|i| i.track == 0 && i.name.sequence == 0)
        );

        // 主轨目标窗口（40..72）已全不在 pending，仅剩远处 80..90 时，不得错抓 80 的时间戳提权远处伴随轨
        let mut skewed = VecDeque::new();
        for seq in 80..90 {
            skewed.push_back(mk(0, seq, seq * 4_000_000));
        }
        for seq in 10..90 {
            skewed.push_back(mk(1, seq, seq * 4_000_000));
        }
        let before: Vec<(usize, u64)> = skewed.iter().map(|i| (i.track, i.name.sequence)).collect();
        reprioritize_pending(&mut skewed, 0, 40);
        let after: Vec<(usize, u64)> = skewed.iter().map(|i| (i.track, i.name.sequence)).collect();
        assert_eq!(after, before);
    }
}
