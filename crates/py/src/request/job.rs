//! 任务：自定义 key、直播录制方式、只要的一段与一个下载任务的配置。

use std::hash::{Hash, Hasher};
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use hs_m3u8_core as core;
use pyo3::PyTraverseError;
use pyo3::gc::PyVisit;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyTuple};
use pyo3_stub_gen::derive::{gen_stub_pyclass, gen_stub_pymethods};

use super::{OutputOptions, Source};
use crate::convert::{Positive, PyPath, Seq, Span};
use crate::error::{invalid_input, to_pyerr};
use crate::record::{field_names, record, reduce};

/// 自定义 key：加密的分片与 init 段一律用它解密，不请求播放列表里的 key 地址，也不经过 `Hooks.on_key`。用于 key 地址取
/// 不到、没写（EXT-X-KEY 没有 URI）或返回的不是真正的 key，而调用方已知 key 的站点；不加密的分片不受影响。`repr` 不显示
/// key 与 IV。
#[gen_stub_pyclass]
#[pyclass(module = "hs_m3u8._native", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct KeyOverride {
    key: [u8; 16],
    iv: Option<[u8; 16]>,
}

#[gen_stub_pymethods]
#[pymethods]
impl KeyOverride {
    /// `key`、`iv` 须为 16 字节，否则抛 `InvalidInputError`。
    #[new]
    #[pyo3(signature = (key, *, iv = None))]
    fn new(
        py: Python<'_>,
        key: &Bound<'_, PyBytes>,
        iv: Option<&Bound<'_, PyBytes>>,
    ) -> PyResult<Self> {
        let block = |what: &str, bytes: &Bound<'_, PyBytes>| {
            let bytes = bytes.as_bytes();
            <[u8; 16]>::try_from(bytes).map_err(|_| {
                invalid_input(
                    py,
                    format!("{what} 应为 16 字节，实际 {} 字节", bytes.len()),
                )
            })
        };
        Ok(KeyOverride {
            key: block("key", key)?,
            iv: iv.map(|iv| block("iv", iv)).transpose()?,
        })
    }

    /// 16 字节的 key
    #[getter]
    fn key<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.key)
    }

    /// 所有加密的分片与 init 段都用的 IV；None 时用各自的：分片为播放列表写明的或由媒体序号推出的，init 段为它的
    /// EXT-X-KEY 写明的、没写时为全零（同 hls.js）。IV 只影响解密后的头 16 字节，给错了校验多半发现不了、错的内容照样
    /// 写进输出，只在确知时给
    #[getter]
    fn iv<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.iv.map(|iv| PyBytes::new(py, &iv))
    }

    fn __repr__(&self) -> String {
        let iv = if self.iv.is_some() { "..." } else { "None" };
        format!("KeyOverride(key=..., iv={iv})")
    }

    #[gen_stub(skip)]
    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        reduce(slf.as_any(), field_names!(KeyOverride { key, iv }))
    }
}

record! {
    @custom_new
    /// 直播的录制方式。
    ///
    /// 录制从当前播放列表里的分片开始（从哪个起见 `from_end`），按 RFC 8216 6.3.4 的节奏刷新，直到所有轨出现
    /// EXT-X-ENDLIST、调用 `Job.stop`、各轨都录满 `max_duration`、任一轨停滞，或录的不止一条轨时某条轨的播放列表前后接
    /// 不上（序号回退、同一序号换了分片；只录一条轨时另起会话接着录，见 `NewSession`）。结束后把已拉到的播放列表处理
    /// 完、已列出的分片下完再合并，结束原因见 `LiveEnd`。
    ///
    /// 停滞：任一轨持续 `stall_timeout` 没有录到新分片（有分片还在排队或下载时不算；一份播放列表列出的新分片全是来源标
    /// 了 EXT-X-GAP 的也不算：直播还在，只是这段没有内容）。结论依据那之后各轨的刷新结果（请求在途的，察觉停滞后再等一
    /// 个目标时长；服务器要求等待的照它的意思等，要等过察觉停滞后一个目标时长的以那次失败为据），进程被挂起醒来时不凭挂
    /// 起前的情况下结论：这条轨的播放列表不再出新分片或已被删除（404/410），且其他轨也不再出，视为直播已结束，照常合
    /// 并；有轨刷新失败或一直不返回，这条轨仍在出新分片却一个都下载不成功，或只有这条轨不再出新分片，任务失败
    /// （`LiveStalledError`），任务目录保留，可稍后续录。
    ///
    /// 窗口已滑过、来源标了 EXT-X-GAP 或取不到（404/410、重试后仍失败的临时故障）的分片记为缺失（见 `Output.missed`），
    /// 录制继续。其他失败（如 403、key 失败、校验失败）使任务失败。
    ///
    /// 续录：任务中断后用同样的请求再次运行。至少一条轨当前的窗口与之前录到的接得上（重叠的分片重新下载后内容相同；已录
    /// 满、这次不录的轨同样核对），且没有一条轨内容不同时，接着录：补上窗口内之前没录完的分片，时间线连续，之前没录到的
    /// 轨从窗口起点并入；否则另起一段，与之前的首尾相接（中断期间的内容不在输出中），之前录过的分片不重录，另起的一段里
    /// 有轨这次不录（已录满或没有内容）时报 `WorkDirProblem.Unaligned`。最后一并合并。地址与记录的不同时，接着录才改
    /// 记，另起一段报 `WorkDirProblem.SourceUnverified`，这次没有要录的轨时不改记，直接合并；重新选出的轨身份与记录的不
    /// 同（见 `JobRequest.reselect`）而目录里已有它的分片时，须它自己接得上（已录满的同样核对），别的轨接得上不算，否则
    /// 同样报错。不联网、只合并已录到的部分用 `Engine.merge_recorded`。
    pub struct LiveOptions {
        /// 每条轨的分片声明时长之和达到此值后不再录，各轨都达到即结束；计入之前各会话已录到的、本次排入下载的、本次
        /// 列出了但取不到的，不计窗口已滑过的与之前运行里缺失的。None 不限，不能为 0
        pub max_duration: Option<Duration>,
        /// 停滞判定的时长，默认 60 秒，不能为 0；实际至少等三个目标时长
        pub stall_timeout: Duration,
        /// 新开始的录制从当前播放列表的末尾往回这么久开始，取整到分片（往多了取）；至少录最新的一个分片，比播放列表长时
        /// 从最早的录起。None 从最早的分片开始：服务器还保留着的都录。续录（任务目录里已有录到的分片）时不看：接着录，
        /// 还没录到的轨从已录的轨当初的起点起
        pub from_end: Option<Duration>,
    }
}

// 签名手写，默认值写 `...`，见 crate 文档
pyo3_stub_gen::inventory::submit! {
    pyo3_stub_gen::derive::gen_methods_from_python! {
        r#"
        import datetime
        import typing

        class LiveOptions:
            def __new__(
                cls,
                *,
                max_duration: typing.Optional[datetime.timedelta] = None,
                stall_timeout: datetime.timedelta = ...,
                from_end: typing.Optional[datetime.timedelta] = None,
            ) -> LiveOptions:
                """各项的默认值见同名属性；为负，或 `max_duration`、`stall_timeout` 为 0 时抛 `InvalidInputError`。"""
        "#
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl LiveOptions {
    #[new]
    #[gen_stub(skip)]
    #[pyo3(signature = (
        *,
        max_duration = None,
        stall_timeout = Span(core::LiveOptions::default().stall_timeout),
        from_end = None,
    ))]
    fn new(
        py: Python<'_>,
        max_duration: Option<Span>,
        stall_timeout: Span,
        from_end: Option<Span>,
    ) -> PyResult<Self> {
        let live = LiveOptions {
            max_duration: max_duration.map(|span| span.0),
            stall_timeout: stall_timeout.0,
            from_end: from_end.map(|span| span.0),
        };
        live.to_core()
            .validate()
            .map_err(|error| to_pyerr(py, error))?;
        Ok(live)
    }
}

impl LiveOptions {
    fn to_core(&self) -> core::LiveOptions {
        core::LiveOptions {
            max_duration: self.max_duration,
            stall_timeout: self.stall_timeout,
            start: self
                .from_end
                .map_or(core::LiveStart::WindowStart, core::LiveStart::FromEnd),
        }
    }
}

record! {
    @custom_new
    /// 内容里的一段。时刻从内容开头算起。
    pub struct Clip {
        /// 起点
        pub start: Duration,
        /// 终点；None 为到结尾
        pub end: Option<Duration>,
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl Clip {
    /// 各参数即同名属性；`start` 为 None 时从开头起，为负时抛 `InvalidInputError`。
    #[new]
    #[pyo3(signature = (*, start = None, end = None))]
    fn new(start: Option<Span>, end: Option<Span>) -> Self {
        Clip {
            start: start.map_or(Duration::ZERO, |span| span.0),
            end: end.map(|span| span.0),
        }
    }
}

impl From<core::Clip> for Clip {
    fn from(clip: core::Clip) -> Self {
        Clip {
            start: clip.start,
            end: clip.end,
        }
    }
}

record! {
    @custom_new
    /// 导入的本地外部音轨文件。
    pub struct ExternalAudio {
        /// 本地音频文件路径
        pub path: PyPath,
        /// 语言标签（如 `"zh"`、`"en"`）；None 时沿用文件自带语言
        pub language: Option<String>,
        /// 轨道名称；None 时默认使用语言标签
        pub name: Option<String>,
        /// 是否标记为默认音轨
        pub default: bool,
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl ExternalAudio {
    /// 各参数即同名属性。
    #[new]
    #[pyo3(signature = (path, *, language = None, name = None, default = false))]
    fn new(path: PyPath, language: Option<String>, name: Option<String>, default: bool) -> Self {
        ExternalAudio {
            path,
            language,
            name,
            default,
        }
    }
}

impl ExternalAudio {
    pub(crate) fn to_core(&self) -> core::remux::ExternalAudio {
        core::remux::ExternalAudio {
            path: self.path.0.clone(),
            streams: core::remux::Streams::AllAudio { video: false },
            label: core::remux::Label {
                language: self.language.clone(),
                name: self.name.clone(),
                default: self.default,
                forced: false,
            },
        }
    }
}

record! {
    @custom_new
    /// 导入的本地外部文本字幕文件（WebVTT、SRT 或 TTML）。
    pub struct ExternalSubtitle {
        /// 本地字幕文件路径
        pub path: PyPath,
        /// 语言标签（如 `"zh-Hans"`、`"en"`）
        pub language: Option<String>,
        /// 轨道名称
        pub name: Option<String>,
        /// 是否标记为默认字幕
        pub default: bool,
        /// 是否标记为强制字幕
        pub forced: bool,
        /// 时间偏移，毫秒（正值延后，负值提前）
        pub offset_ms: i64,
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl ExternalSubtitle {
    /// 各参数即同名属性；`offset_ms` 默认 0，换算为微秒溢出时抛 `InvalidInputError`。
    #[new]
    #[pyo3(signature = (path, *, language = None, name = None, default = false, forced = false, offset_ms = 0))]
    fn new(
        py: Python<'_>,
        path: PyPath,
        language: Option<String>,
        name: Option<String>,
        default: bool,
        forced: bool,
        offset_ms: i64,
    ) -> PyResult<Self> {
        if offset_ms.checked_mul(1000).is_none() {
            return Err(invalid_input(py, "offset_ms 超出有效微秒范围".to_owned()));
        }
        Ok(ExternalSubtitle {
            path,
            language,
            name,
            default,
            forced,
            offset_ms,
        })
    }
}

impl ExternalSubtitle {
    pub(crate) fn to_core(&self) -> core::remux::ExternalSubtitle {
        core::remux::ExternalSubtitle {
            path: self.path.0.clone(),
            label: core::remux::Label {
                language: self.language.clone(),
                name: self.name.clone(),
                default: self.default,
                forced: self.forced,
            },
            offset_us: self
                .offset_ms
                .checked_mul(1000)
                .expect("ExternalSubtitle::new 已校验 offset_ms 不溢出"),
        }
    }
}

/// 已完成的本地成品文件，用于按轨补下而不重新下载视频。
#[gen_stub_pyclass]
#[pyclass(module = "hs_m3u8._native", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ExistingFile {
    path: PyPath,
    expected_sha256: Option<[u8; 32]>,
    clip: Option<Clip>,
    keep_subtitles: bool,
}

#[gen_stub_pymethods]
#[pymethods]
impl ExistingFile {
    /// `expected_sha256` 须为 32 字节（可由 `file_sha256` 计算），否则抛 `InvalidInputError`。
    #[new]
    #[pyo3(signature = (path, *, expected_sha256 = None, clip = None, keep_subtitles = true))]
    fn new(
        py: Python<'_>,
        path: PyPath,
        expected_sha256: Option<&Bound<'_, PyBytes>>,
        clip: Option<Clip>,
        keep_subtitles: bool,
    ) -> PyResult<Self> {
        let expected_sha256 = expected_sha256
            .map(|b| {
                <[u8; 32]>::try_from(b.as_bytes()).map_err(|_| {
                    invalid_input(
                        py,
                        format!(
                            "expected_sha256 应为 32 字节，实际 {} 字节",
                            b.as_bytes().len()
                        ),
                    )
                })
            })
            .transpose()?;
        Ok(ExistingFile {
            path,
            expected_sha256,
            clip,
            keep_subtitles,
        })
    }

    /// 已有成品文件的本地路径
    #[getter]
    fn path(&self) -> PyPath {
        self.path.clone()
    }

    /// 预期的 32 字节 SHA-256 摘要；不符时抛 `BaseFileMismatchError`，None 不校验
    #[getter]
    fn expected_sha256<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.expected_sha256.map(|b| PyBytes::new(py, &b))
    }

    /// 生成该成品时使用的裁切范围；None 表示整片
    #[getter]
    fn clip(&self) -> Option<Clip> {
        self.clip.clone()
    }

    /// 是否保留原成品内的文本字幕流（SubRip / mov_text）
    #[getter]
    fn keep_subtitles(&self) -> bool {
        self.keep_subtitles
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let path = self.path.clone().into_pyobject(py)?.repr()?;
        let sha = if self.expected_sha256.is_some() {
            "..."
        } else {
            "None"
        };
        let clip = self.clip.clone().into_pyobject(py)?.repr()?;
        let keep = if self.keep_subtitles { "True" } else { "False" };
        Ok(format!(
            "ExistingFile(path={path}, expected_sha256={sha}, clip={clip}, keep_subtitles={keep})"
        ))
    }

    #[gen_stub(skip)]
    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        reduce(
            slf.as_any(),
            field_names!(ExistingFile {
                path,
                expected_sha256,
                clip,
                keep_subtitles,
            }),
        )
    }
}

impl ExistingFile {
    fn to_core(&self) -> core::ExistingFile {
        core::ExistingFile {
            path: self.path.0.clone(),
            expected_sha256: self.expected_sha256,
            clip: self.clip.as_ref().map(|c| core::Clip {
                start: c.start,
                end: c.end,
            }),
            keep_subtitles: self.keep_subtitles,
        }
    }
}

/// 对已有成品文件补下字幕与/或独立音轨，或混入本地外部轨道的请求（视频流量严格 0 字节）。
#[gen_stub_pyclass]
#[pyclass(module = "hs_m3u8._native", frozen, eq, hash, get_all)]
pub struct SupplementRequest {
    /// 已有成品文件与校验/时间线信息
    pub base: ExistingFile,
    /// 输出到哪里与任务目录设置
    pub output: OutputOptions,
    /// 要补下远端字幕或独立音轨的来源；只混入本地外部轨道时为 None
    pub source: Option<Py<Source>>,
    /// 自定义解密 key；None 时按播放列表取 key
    pub key: Option<KeyOverride>,
    /// 本任务同时下载的分片数，至少 1，默认 16
    pub concurrency: Positive<NonZeroUsize>,
    /// 本任务的下载速度上限，字节每秒，至少 1；None 不限
    pub speed_limit: Option<Positive<NonZeroU64>>,
    /// 额外导入的本地外部音轨
    pub external_audio: Seq<ExternalAudio>,
    /// 额外导入的本地外部文本字幕
    pub external_subtitles: Seq<ExternalSubtitle>,
}

impl PartialEq for SupplementRequest {
    fn eq(&self, other: &Self) -> bool {
        self.base == other.base
            && self.output == other.output
            && self.source.as_ref().map(Py::get) == other.source.as_ref().map(Py::get)
            && self.key == other.key
            && self.concurrency == other.concurrency
            && self.speed_limit == other.speed_limit
            && self.external_audio == other.external_audio
            && self.external_subtitles == other.external_subtitles
    }
}

impl Eq for SupplementRequest {}

impl Hash for SupplementRequest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.base.hash(state);
        self.output.hash(state);
        self.source.as_ref().map(Py::get).hash(state);
        self.key.hash(state);
        self.concurrency.hash(state);
        self.speed_limit.hash(state);
        self.external_audio.hash(state);
        self.external_subtitles.hash(state);
    }
}

pyo3_stub_gen::inventory::submit! {
    pyo3_stub_gen::derive::gen_methods_from_python! {
        r#"
        import builtins
        import typing

        class SupplementRequest:
            def __new__(
                cls,
                base: ExistingFile,
                output: OutputOptions,
                *,
                source: typing.Optional[Source] = None,
                key: typing.Optional[KeyOverride] = None,
                concurrency: builtins.int = ...,
                speed_limit: typing.Optional[builtins.int] = None,
                external_audio: typing.Sequence[ExternalAudio] = ...,
                external_subtitles: typing.Sequence[ExternalSubtitle] = ...,
            ) -> SupplementRequest:
                """对已有成品文件补轨或混入外部轨道；`concurrency` 默认 16。"""
        "#
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl SupplementRequest {
    #[new]
    #[gen_stub(skip)]
    #[pyo3(signature = (
        base,
        output,
        *,
        source = None,
        key = None,
        concurrency = Positive(core::JobRequest::DEFAULT_CONCURRENCY),
        speed_limit = None,
        external_audio = Seq::default(),
        external_subtitles = Seq::default(),
    ))]
    fn new(
        base: ExistingFile,
        output: OutputOptions,
        source: Option<Py<Source>>,
        key: Option<KeyOverride>,
        concurrency: Positive<NonZeroUsize>,
        speed_limit: Option<Positive<NonZeroU64>>,
        external_audio: Seq<ExternalAudio>,
        external_subtitles: Seq<ExternalSubtitle>,
    ) -> Self {
        SupplementRequest {
            base,
            output,
            source,
            key,
            concurrency,
            speed_limit,
            external_audio,
            external_subtitles,
        }
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let base = Bound::new(py, self.base.clone())?.repr()?;
        let output = Bound::new(py, self.output.clone())?.repr()?;
        let source = match &self.source {
            Some(s) => s.bind(py).repr()?.to_string(),
            None => "None".to_owned(),
        };
        let key = self.key.clone().into_pyobject(py)?.repr()?;
        let speed_limit = self.speed_limit.into_pyobject(py)?.repr()?;
        let external_audio = self.external_audio.clone().into_pyobject(py)?.repr()?;
        let external_subtitles = self.external_subtitles.clone().into_pyobject(py)?.repr()?;
        Ok(format!(
            "SupplementRequest(base={base}, output={output}, source={source}, key={key}, \
             concurrency={}, speed_limit={speed_limit}, external_audio={external_audio}, \
             external_subtitles={external_subtitles})",
            self.concurrency.0
        ))
    }

    #[gen_stub(skip)]
    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        reduce(
            slf.as_any(),
            field_names!(SupplementRequest {
                base,
                output,
                source,
                key,
                concurrency,
                speed_limit,
                external_audio,
                external_subtitles,
            }),
        )
    }

    #[gen_stub(skip)]
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(source) = &self.source {
            visit.call(source)?;
        }
        Ok(())
    }
}

impl SupplementRequest {
    pub(crate) fn to_core(&self, py: Python<'_>) -> PyResult<core::SupplementRequest> {
        let source = self
            .source
            .as_ref()
            .map(|s| s.get().to_core(py))
            .transpose()?;
        let mut req =
            core::SupplementRequest::new(self.base.to_core(), source, self.output.to_core());
        req.key = self.key.as_ref().map(|k| core::KeyOverride {
            key: k.key,
            iv: k.iv,
        });
        req.concurrency = self.concurrency.0;
        req.speed_limit = self.speed_limit.map(|l| l.0);
        req.external_audio = self
            .external_audio
            .0
            .iter()
            .map(ExternalAudio::to_core)
            .collect();
        req.external_subtitles = self
            .external_subtitles
            .0
            .iter()
            .map(ExternalSubtitle::to_core)
            .collect();
        Ok(req)
    }
}

/// 一个下载任务的配置。按值比较（见 `Source`）。
#[gen_stub_pyclass]
#[pyclass(module = "hs_m3u8._native", frozen, eq, hash, get_all)]
pub struct JobRequest {
    /// 来源与访问它的方式
    pub source: Py<Source>,
    /// 输出到哪里、任务目录在哪里
    pub output: OutputOptions,
    /// 自定义 key；None 时按播放列表取 key
    pub key: Option<KeyOverride>,
    /// 本任务同时下载的分片数，至少 1，默认 16；站点限流时调低
    pub concurrency: Positive<NonZeroUsize>,
    /// 直播的录制方式；None 时遇到直播抛 `LiveNotEnabledError`
    pub live: Option<LiveOptions>,
    /// 本任务的下载速度上限，字节每秒，至少 1；None 不限。限的是分片，直播的也限：低于码率时分片会滑出窗口、永久缺失。
    /// 运行中用 `Job.set_speed_limit` 改；引擎另有总上限，见 `Engine.set_speed_limit`
    pub speed_limit: Option<Positive<NonZeroU64>>,
    /// 点播只要这一段，时刻按播放列表声明的时长累计；None 要全部。只下与它重叠的分片，进度的总数与时长也只算它们；要合
    /// 并文件、而开头没有够早的关键帧时往前多取几个。合并文件再裁到不晚于起点的最近一个关键帧，末尾可能多出几帧，实际的
    /// 起止见 `MediaReport.clip`。本地 HLS 按整个分片，不裁；只输出本地 HLS 时不往前多取，分片不以关键帧开头的来源开头
    /// 几秒可能没有画面。终点不晚于起点、起点在内容结束之后、来源是直播时抛 `InvalidInputError`，后两种要拉了播放列表才
    /// 知道，经 `Job.wait` 抛出。续传要给同一段，任务目录里有另一段已完成的分片时抛 `WorkDirError`
    /// （`WorkDirProblem.PlanChanged`）
    pub clip: Option<Clip>,
    /// 只要音频：有独立音频时只下它，不下视频分片；音频混在视频里时照样下那些分片，合并文件只写音频（不改选纯音频的变
    /// 体，它的音质通常更低，要它时点名选）。只能输出合并文件，有本地 HLS 输出或选轨偏好不要音频时抛
    /// `InvalidInputError`。与任务目录记录的不同时抛 `WorkDirError`（`WorkDirProblem.TracksMismatch`）
    pub audio_only: bool,
    /// 任务目录里有已完成的分片时按这次的选轨偏好重新选轨，不按记录找回，选轨偏好与记录的不同也不报错。用于选的仍是同一
    /// 内容而记录找不回、或偏好的写法变了（如重新探测后再选）；换清晰度另开任务目录。选出的轨与记录的身份不同时（含来源
    /// 从主播放列表换成某一档的媒体播放列表，或反过来），与地址变了一样先核对已下载的是同一份内容（见 `Source.url`、
    /// `LiveOptions`），核对上才沿用目录、改记，否则报 `WorkDirProblem.SourceUnverified`、记录不变；身份相同只差偏好时
    /// 直接改记。轨道结构（有无独立音频）与记录的不同仍报 `WorkDirProblem.TracksMismatch`，点播的分片与记录的不一致仍报
    /// `WorkDirProblem.PlanChanged`
    pub reselect: bool,
    /// 合并时额外导入的本地外部音轨
    pub external_audio: Seq<ExternalAudio>,
    /// 合并时额外导入的本地外部文本字幕
    pub external_subtitles: Seq<ExternalSubtitle>,
    /// 按轨增量补下：复用已有同源点播任务目录中已落盘的轨道并只下载新增轨道
    pub append: bool,
}

impl PartialEq for JobRequest {
    fn eq(&self, other: &Self) -> bool {
        self.source.get() == other.source.get()
            && self.output == other.output
            && self.key == other.key
            && self.concurrency == other.concurrency
            && self.live == other.live
            && self.speed_limit == other.speed_limit
            && self.clip == other.clip
            && self.audio_only == other.audio_only
            && self.reselect == other.reselect
            && self.external_audio == other.external_audio
            && self.external_subtitles == other.external_subtitles
            && self.append == other.append
    }
}

impl Eq for JobRequest {}

impl Hash for JobRequest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.source.get().hash(state);
        self.output.hash(state);
        self.key.hash(state);
        self.concurrency.hash(state);
        self.live.hash(state);
        self.speed_limit.hash(state);
        self.clip.hash(state);
        self.audio_only.hash(state);
        self.reselect.hash(state);
        self.external_audio.hash(state);
        self.external_subtitles.hash(state);
        self.append.hash(state);
    }
}

// 签名手写，默认值写 `...`，见 crate 文档
pyo3_stub_gen::inventory::submit! {
    pyo3_stub_gen::derive::gen_methods_from_python! {
        r#"
        import builtins
        import typing

        class JobRequest:
            def __new__(
                cls,
                source: Source,
                output: OutputOptions,
                *,
                key: typing.Optional[KeyOverride] = None,
                concurrency: builtins.int = ...,
                live: typing.Optional[LiveOptions] = ...,
                reselect: builtins.bool = False,
                speed_limit: typing.Optional[builtins.int] = None,
                clip: typing.Optional[Clip] = None,
                audio_only: builtins.bool = False,
                external_audio: typing.Sequence[ExternalAudio] = ...,
                external_subtitles: typing.Sequence[ExternalSubtitle] = ...,
                append: builtins.bool = False,
            ) -> JobRequest:
                """`concurrency` 默认 16，它与 `speed_limit` 小于 1 时抛 `InvalidInputError`；`live` 默认 `LiveOptions()`。"""
        "#
    }
}

#[gen_stub_pymethods]
#[pymethods]
impl JobRequest {
    #[new]
    #[gen_stub(skip)]
    #[pyo3(signature = (
        source,
        output,
        *,
        key = None,
        concurrency = Positive(core::JobRequest::DEFAULT_CONCURRENCY),
        live = Some(LiveOptions::from(core::LiveOptions::default())),
        reselect = false,
        speed_limit = None,
        clip = None,
        audio_only = false,
        external_audio = Seq::default(),
        external_subtitles = Seq::default(),
        append = false,
    ))]
    fn new(
        source: Py<Source>,
        output: OutputOptions,
        key: Option<KeyOverride>,
        concurrency: Positive<NonZeroUsize>,
        live: Option<LiveOptions>,
        reselect: bool,
        speed_limit: Option<Positive<NonZeroU64>>,
        clip: Option<Clip>,
        audio_only: bool,
        external_audio: Seq<ExternalAudio>,
        external_subtitles: Seq<ExternalSubtitle>,
        append: bool,
    ) -> Self {
        JobRequest {
            source,
            output,
            key,
            concurrency,
            live,
            speed_limit,
            clip,
            audio_only,
            reselect,
            external_audio,
            external_subtitles,
            append,
        }
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let source = self.source.bind(py).repr()?;
        let output = Bound::new(py, self.output.clone())?.repr()?;
        let key = self.key.clone().into_pyobject(py)?.repr()?;
        let live = self.live.clone().into_pyobject(py)?.repr()?;
        let speed_limit = self.speed_limit.into_pyobject(py)?.repr()?;
        let clip = self.clip.clone().into_pyobject(py)?.repr()?;
        let external_audio = self.external_audio.clone().into_pyobject(py)?.repr()?;
        let external_subtitles = self.external_subtitles.clone().into_pyobject(py)?.repr()?;
        let flag = |value| if value { "True" } else { "False" };
        Ok(format!(
            "JobRequest(source={source}, output={output}, key={key}, concurrency={}, live={live}, \
             speed_limit={speed_limit}, clip={clip}, audio_only={}, reselect={}, \
             external_audio={external_audio}, external_subtitles={external_subtitles}, append={})",
            self.concurrency.0,
            flag(self.audio_only),
            flag(self.reselect),
            flag(self.append),
        ))
    }

    #[gen_stub(skip)]
    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        reduce(
            slf.as_any(),
            field_names!(JobRequest {
                source,
                output,
                key,
                concurrency,
                live,
                speed_limit,
                clip,
                audio_only,
                reselect,
                external_audio,
                external_subtitles,
                append,
            }),
        )
    }

    /// 见 `Source.__traverse__`。
    #[gen_stub(skip)]
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.source)
    }
}

impl JobRequest {
    /// 换成 core 的请求；接上回调时读取它的属性，出错时抛那个异常。
    pub(crate) fn to_core(&self, py: Python<'_>) -> PyResult<core::JobRequest> {
        let mut request =
            core::JobRequest::new(self.source.get().to_core(py)?, self.output.to_core());
        request.key = self.key.as_ref().map(|key| core::KeyOverride {
            key: key.key,
            iv: key.iv,
        });
        request.concurrency = self.concurrency.0;
        request.live = self.live.as_ref().map(LiveOptions::to_core);
        request.speed_limit = self.speed_limit.map(|limit| limit.0);
        request.clip = self.clip.as_ref().map(|clip| core::Clip {
            start: clip.start,
            end: clip.end,
        });
        request.audio_only = self.audio_only;
        request.reselect = self.reselect;
        request.external_audio = self
            .external_audio
            .0
            .iter()
            .map(ExternalAudio::to_core)
            .collect();
        request.external_subtitles = self
            .external_subtitles
            .0
            .iter()
            .map(ExternalSubtitle::to_core)
            .collect();
        request.append = self.append;
        Ok(request)
    }
}

impl From<core::LiveOptions> for LiveOptions {
    fn from(live: core::LiveOptions) -> Self {
        LiveOptions {
            max_duration: live.max_duration,
            stall_timeout: live.stall_timeout,
            from_end: match live.start {
                core::LiveStart::WindowStart => None,
                core::LiveStart::FromEnd(back) => Some(back),
            },
        }
    }
}
