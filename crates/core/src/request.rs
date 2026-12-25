//! 请求配置与校验：来源与访问它的方式、下载任务、调用接口。

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use hs_m3u8_remux::Clip;
use url::Url;

use crate::cookies::CookieStore;
use crate::hooks::{Hooks, NoHooks};
use crate::ident::bare_url;
use crate::output::{OutputOptions, ResolvedOutput};
use crate::{Error, hls};

/// 来源与访问它的方式；探测（[`crate::Engine::probe`]）与下载（[`JobRequest::source`]）共用。
#[derive(Clone)]
pub struct Source {
    /// 主播放列表、媒体播放列表或 DASH 清单（MPD）的地址，续传时可以与上次的不同（换了令牌、主机或路径）。续传先核对这次取到的与已下载的是
    /// 同一份内容：点播每条轨已完成的字节数最多的至多 16 个不连续段组，各取已完成的分片里字节数最大的重新下载（取不到的
    /// 换次大的），与已存的逐字节比较，分片都已下完、地址与所选的轨也与上次相同时不核对；直播见 [`LiveOptions`]。不是时
    /// 报 [`crate::WorkDirProblem::SourceUnverified`]。点播的轨 init 段内容变了时，已完成的分片不沿用，重新下载
    pub url: Url,
    /// 选轨偏好。来源是主播放列表时，与任务目录记录的不同报 [`crate::WorkDirProblem::PreferenceChanged`]（只加减一条字幕
    /// 也算：任务目录不能只补新轨）；任务目录里有
    /// 已完成的分片时按记录的身份找回同一条轨，不按偏好重新选（[`JobRequest::reselect`] 时重新选）；找回的变体分辨率、
    /// 编码种类须与记录的相符，来源把同一稳定 ID 给了另一档时不算同一条。按身份选的（`Matching`）续传时要给当初那个：重
    /// 新探测后再 `choice()` 得到的身份可能不同（来源没写稳定 ID 时身份含码率等属性），选的仍是同一内容时用
    /// [`JobRequest::reselect`]。按语言选的（`Languages`、`FirstLanguage`）还认同一种语言的别的代码：`zh` 也匹配 `chi`、`zho`
    pub preference: hls::Preference,
    /// 高级选轨。硬条件在续传找回原轨后仍须满足。
    pub rules: crate::TrackRules,
    pub http: HttpOptions,
    pub hooks: Arc<dyn Hooks>,
}

impl Source {
    pub fn new(url: Url) -> Self {
        Source {
            url,
            preference: hls::Preference::default(),
            rules: crate::TrackRules::default(),
            http: HttpOptions::default(),
            hooks: Arc::new(NoHooks),
        }
    }

    /// 校验地址（[`Source::check_url`]）、选轨偏好（[`Source::check_preference`]）与 `http`
    /// （[`HttpOptions::validate`]），不合要求时报 [`Error::InvalidInput`]。探测与开始任务时也会校验。
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_playlist(false)
    }

    pub(crate) fn validate_playlist(&self, local: bool) -> Result<(), Error> {
        if !local || self.url.scheme() != "file" {
            Self::check_url(&self.url)?;
        } else if self.http.headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")
        }) {
            return Err(Error::InvalidInput(
                "本地清单带 Cookie 或 Authorization 时须指定 HTTP(S) 基准地址".into(),
            ));
        }
        Self::check_preference(&self.preference)?;
        self.rules.validate(&self.preference)?;
        self.http.validate()
    }

    /// 来源地址只支持 http/https。
    pub fn check_url(url: &Url) -> Result<(), Error> {
        check_scheme(url).map_err(Error::InvalidInput)
    }

    /// 逐个指定或按语言选音频、字幕时至少一项；按语言选的音频、字幕的语言不能有换行：选轨偏好的摘要按行编码，
    /// 播放列表里的语言也不会有换行。
    pub fn check_preference(preference: &hls::Preference) -> Result<(), Error> {
        if matches!(preference.subtitles, hls::Renditions::Muxed(_)) {
            return Err(Error::InvalidInput(
                hls::SelectError::MuxedSubtitles.to_string(),
            ));
        }
        for (what, renditions) in [("音频", &preference.audio), ("字幕", &preference.subtitles)]
        {
            let (count, languages): (usize, Vec<&String>) = match renditions {
                hls::Renditions::These(choices) => {
                    let languages = choices.iter().filter_map(|choice| match choice {
                        hls::RenditionChoice::Language(language) => Some(language),
                        _ => None,
                    });
                    (choices.len(), languages.collect())
                }
                hls::Renditions::Languages(languages)
                | hls::Renditions::FirstLanguage(languages) => {
                    (languages.len(), languages.iter().collect())
                }
                _ => continue,
            };
            if count == 0 {
                return Err(Error::InvalidInput(format!(
                    "指定{what}时一项也没给：一条也不要时选不要"
                )));
            }
            if let Some(language) = languages.iter().find(|l| l.contains(['\n', '\r'])) {
                return Err(Error::InvalidInput(format!(
                    "{what}语言不合法：{language:?}"
                )));
            }
        }
        Ok(())
    }
}

/// 发请求的方式。不实现 `Debug`：请求头常带 Cookie 与令牌，代理地址可能带口令（[`Proxy`] 同理）。
#[derive(Clone, Default)]
pub struct HttpOptions {
    /// 附加到请求的请求头。其中的 Cookie（`名=值; 名=值`）记进本任务的 Cookie 存储，作为只属于来源地址的主机、路径为
    /// `/` 的 Cookie：只发往这个主机（不论端口），来源是 https 时只发往它的 https 地址（主机是 localhost 或回环地址时
    /// http 地址也算）；服务器给这个主机下发同名、路径为 `/` 的（不带 Domain 或 Domain 即这个主机）即被替换，路径或域不
    /// 同的与它并存、一同发出（不带 Path 的路径为请求地址所在的目录）。Authorization 只附加到与来源地址协议、主机、端口
    /// 都相同的请求，按 [`crate::Hooks::on_request`] 改写之前的地址判断：回调把地址改到别的源时由它去掉。其余的发往所有
    /// 地址。跟随重定向时照样带上，跳到别的主机（或端口、协议）时去掉 Authorization。
    ///
    /// 经 [`crate::Hooks::on_request`] 回调改后仍没有 User-Agent 的请求，按本机平台的桌面版 Chrome 补没给的：
    /// User-Agent、Accept-Language（系统的首选语言，读不出时为 `en-US,en;q=0.9`），https 地址另补 Sec-CH-UA、
    /// Sec-CH-UA-Mobile、Sec-CH-UA-Platform；Accept 为 `*/*`。识别、探测与下载时，没给 Accept 和 User-Agent 的请求收到 406 后，
    /// 按在地址栏打开再请求一次，另补网页导航的 Accept 与 Upgrade-Insecure-Requests，https 地址在没给 Referer 与任一 Sec-Fetch-* 时补
    /// Sec-Fetch-Site、Sec-Fetch-Mode、Sec-Fetch-User、Sec-Fetch-Dest。有 User-Agent 时一个都不补。文件任务随后各段
    /// 沿用首个成功响应的协商结果，调用方与回调给的请求头始终优先
    pub headers: Vec<(String, String)>,
    /// 调用方持有的 Cookie 存储，跨任务保存；None 时每个任务各用一个，任务结束即丢。给了它时 `headers` 里不能有 Cookie
    pub cookies: Option<Arc<dyn CookieStore>>,
    pub proxy: Proxy,
    /// 不校验 TLS 证书
    pub insecure: bool,
    pub timeouts: Timeouts,
    pub retry: RetryPolicy,
}

impl HttpOptions {
    /// 校验请求头、超时（[`Timeouts::validate`]）与代理，不合要求时报 [`Error::InvalidInput`]：请求头的名或值放不进
    /// HTTP 请求，是不能另给的头（见 [`check_option_header`]），Cookie 不是 `名=值; 名=值` 的写法，或给了 Cookie 存储
    /// 又在请求头里带 Cookie。
    pub fn validate(&self) -> Result<(), Error> {
        for (name, value) in &self.headers {
            check_option_header(name, value).map_err(Error::InvalidInput)?;
            if name.eq_ignore_ascii_case("cookie") && self.cookies.is_some() {
                return Err(Error::InvalidInput(
                    "给了 Cookie 存储时 Cookie 经存储传，请求头里不能再带 Cookie".to_owned(),
                ));
            }
        }
        self.timeouts.validate()?;
        if let Proxy::Url(proxy) = &self.proxy {
            Proxy::check_url(proxy)?;
        }
        Ok(())
    }
}

/// 请求经不经代理、经哪个。
#[derive(Clone, Default, PartialEq, Eq)]
pub enum Proxy {
    /// 按系统代理设置（见 [`crate::system_proxy`]）：先看环境变量（规则同 curl，另认大写的 `HTTP_PROXY`），没设代理时看
    /// macOS 的系统设置或 Windows 的 Internet 选项，其他平台即直连。探测与开始任务时读取，任务中每隔几秒重读，设置改了
    /// 之后的请求照新设置走；值用不了（写错、用了 PAC 或自动发现）或读不出时报 [`Error::SystemProxy`]，可改用 `Direct`
    /// 或 `Url`
    #[default]
    System,
    /// 不经代理，系统设置了代理也直连
    Direct,
    /// 经这个 HTTP 或 SOCKS 代理，协议为 http、https、socks4、socks4a、socks5、socks5h
    Url(Url),
}

impl Proxy {
    /// 代理地址 HTTP 库用不用得上：协议为 http、https、socks4、socks4a、socks5、socks5h，且主机名合法。它用不上的
    /// 地址不报错、请求直连，所以先拒绝。
    pub fn check_url(url: &Url) -> Result<(), Error> {
        match crate::proxy::unusable(url) {
            Some(reason) => Err(Error::InvalidInput(reason)),
            None => Ok(()),
        }
    }
}

/// 一个下载任务的配置。用 [`JobRequest::new`] 取默认值后按需修改字段。
#[derive(Clone)]
pub struct JobRequest {
    pub source: Source,
    pub output: OutputOptions,
    /// 自定义 key；None 时按播放列表取 key
    pub key: Option<KeyOverride>,
    /// 本任务同时下载的分片数
    pub concurrency: NonZeroUsize,
    /// 本任务的下载速度上限，字节每秒；None 不限。限的是分片，直播的也限：低于码率时分片会滑出窗口、永久缺失。运行中用
    /// [`crate::JobControl::set_speed_limit`] 改；引擎另有总上限，见 [`crate::Engine::set_speed_limit`]
    pub speed_limit: Option<NonZeroU64>,
    /// 点播只要这一段，时刻从播放列表开头算起（声明的时长累计）；None 要全部。只下与它重叠的分片，进度的总数与时长也只算它
    /// 们；要合并文件、而开头没有够早的关键帧时往前多取几个。合并文件再裁到不晚于起点的最近一个关键帧，末尾可能多出几帧，实
    /// 际的起止见合并报告的 [`crate::remux::MediaReport::clip`]。本地 HLS 按整个分片，不裁；只输出本地 HLS 时不往前多取，
    /// 分片不以关键帧开头的来源开头几秒可能没有画面。
    ///
    /// 终点不晚于起点时开始任务即报 [`Error::InvalidInput`]；起点在内容结束之后报 [`Error::ClipBeyondEnd`]，来源是直播报
    /// [`Error::ClipLive`]，都要拉了播放列表才知道，经 [`crate::Job::wait`] 返回。续传要给同一段，任务目录里有另一段已完成的
    /// 分片时报 [`crate::WorkDirProblem::PlanChanged`]
    pub clip: Option<Clip>,
    /// 只要音频：有独立音频时只下它，不下视频分片；音频混在视频里时照样下那些分片，合并文件只写音频（不改选纯音频的变体，
    /// 它的音质通常更低，要它时点名选）。只能输出合并文件，有
    /// 本地 HLS 输出或选轨偏好不要音频时报 [`Error::InvalidInput`]。与任务目录记录的不同时报
    /// [`crate::WorkDirProblem::TracksMismatch`]
    pub audio_only: bool,
    /// 直播的录制方式；None 时拒绝直播（[`Error::LiveNotEnabled`]）
    pub live: Option<LiveOptions>,
    /// 任务目录里有已完成的分片时按这次的选轨偏好重新选轨，不按记录找回，选轨偏好与记录的不同也不报错。用于选的仍是同一
    /// 内容而记录找不回、或偏好的写法变了（如重新探测后再选）；换清晰度另开任务目录。选出的轨与记录的身份不同时（含来源
    /// 从主播放列表换成某一档的媒体播放列表，或反过来），与地址变了一样先核对已下载的是同一份内容（见 [`Source::url`]、
    /// [`LiveOptions`]），核对上才沿用目录、改记，否则报 [`crate::WorkDirProblem::SourceUnverified`]、记录不变；身份相
    /// 同只差偏好时直接改记。已有录制改选轨内音频时须指定合并文件，核对录制内容后才改记。轨道结构与记录的不同仍报
    /// [`crate::WorkDirProblem::TracksMismatch`]，点播的分片与记录的不一致仍报 [`crate::WorkDirProblem::PlanChanged`]
    pub reselect: bool,
    /// 要求实际所选变体声明该分辨率。未声明或不符时在下载前失败，None 不检查。
    pub expected_resolution: Option<hls::Resolution>,
    /// 要求只选这些独立音轨，核对组、身份、语言和顺序。None 不检查，不改变每个输入内的取流方式。
    pub expected_audio: Option<Vec<crate::AudioInfo>>,
    /// 合并时额外导入的本地音轨文件（只能输出合并文件时使用）
    pub external_audio: Vec<crate::remux::ExternalAudio>,
    /// 合并时额外导入的本地文本字幕文件（WebVTT / SRT / TTML，只能输出合并文件时使用）
    pub external_subtitles: Vec<crate::remux::ExternalSubtitle>,
    /// 按轨增量补下：允许在已有同源、同变体、同裁切范围的点播任务目录上追加新独立音轨或新字幕轨，复用已落盘完整轨道
    /// 而不重新下载其分片与 init 段。
    pub append: bool,
}

/// 已完成的本地成品文件，用于按轨补下而不重新下载视频（见 [`SupplementRequest`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingFile {
    /// 本地成品路径（MP4 或 Matroska）
    pub path: std::path::PathBuf,
    /// 期望的文件 SHA-256 摘要（32 字节）；提供时在联网前核对，不符即报 [`Error::BaseFileMismatch`] 拒绝复用
    pub expected_sha256: Option<[u8; 32]>,
    /// 该成品对应的播放列表裁切区间（如当初 [`crate::remux::MediaReport::clip`] 报告的实际起止），用于按同一时间线裁切
    /// 新补的字幕与音轨
    pub clip: Option<Clip>,
    /// 是否保留成品中原有的内置文本字幕流（SubRip / mov_text）
    pub keep_subtitles: bool,
}

impl ExistingFile {
    pub fn new(path: std::path::PathBuf) -> Self {
        ExistingFile {
            path,
            expected_sha256: None,
            clip: None,
            keep_subtitles: true,
        }
    }
}

/// 对已有成品文件补下字幕与/或独立音轨，或混入本地外部轨道的请求：绝不请求视频媒体播放列表与视频分片（视频流量严格 0 字节）。
#[derive(Clone)]
pub struct SupplementRequest {
    pub base: ExistingFile,
    /// 远程或本地清单来源（从中只下载所选字幕与独立音轨；纯离线混入本地外部轨道时可为 None）
    pub source: Option<Source>,
    pub output: OutputOptions,
    /// 自定义 key；None 时按播放列表取 key
    pub key: Option<KeyOverride>,
    /// 本任务同时下载的分片数
    pub concurrency: NonZeroUsize,
    /// 本任务的下载速度上限，字节每秒；None 不限
    pub speed_limit: Option<NonZeroU64>,
    /// 同时混入的本地外部音轨
    pub external_audio: Vec<crate::remux::ExternalAudio>,
    /// 同时混入的本地外部字幕
    pub external_subtitles: Vec<crate::remux::ExternalSubtitle>,
}

impl SupplementRequest {
    pub fn new(base: ExistingFile, source: Option<Source>, output: OutputOptions) -> Self {
        SupplementRequest {
            base,
            source,
            output,
            key: None,
            concurrency: JobRequest::DEFAULT_CONCURRENCY,
            speed_limit: None,
            external_audio: Vec::new(),
            external_subtitles: Vec::new(),
        }
    }

    pub(crate) fn validate(&self, local: bool) -> Result<ResolvedOutput, Error> {
        if self.base.path.as_os_str().is_empty() {
            return Err(Error::InvalidInput("已有成品路径为空".into()));
        }
        if self.base.clip.is_some_and(|clip| clip.is_empty()) {
            return Err(Error::InvalidInput(
                "已有成品的裁切区间终点不晚于起点".into(),
            ));
        }
        if let Some(source) = &self.source {
            source.validate_playlist(local)?;
            if source.rules.video.is_some() {
                return Err(Error::InvalidInput(
                    "对已有成品补轨不支持设置视频选轨规则（video_rule）".into(),
                ));
            }
            if source.preference.audio == hls::Renditions::None
                && source.rules.audio.is_none()
                && source.preference.subtitles == hls::Renditions::None
                && source.rules.subtitles.is_none()
                && self.external_audio.is_empty()
                && self.external_subtitles.is_empty()
            {
                return Err(Error::InvalidInput(
                    "按轨补下至少需要选择要补的音频、字幕或本地外部轨道".into(),
                ));
            }
        } else if self.external_audio.is_empty() && self.external_subtitles.is_empty() {
            return Err(Error::InvalidInput(
                "未提供来源清单时至少需要一条本地外部音轨或外部字幕".into(),
            ));
        }
        check_external_audio(&self.external_audio)?;
        for ext in &self.external_subtitles {
            if ext.path.as_os_str().is_empty() {
                return Err(Error::InvalidInput("外部字幕路径为空".into()));
            }
        }
        let output = self.output.resolve()?;
        if output.merged().is_none() || output.get(crate::workdir::OutputKind::Hls).is_some() {
            return Err(Error::InvalidInput(
                "对已有成品补轨只能输出单个合并文件（MP4 或 MKV）".into(),
            ));
        }
        let has_subtitles = self.base.keep_subtitles
            || !self.external_subtitles.is_empty()
            || self.source.as_ref().is_some_and(|s| {
                s.rules.subtitles.is_some() || s.preference.subtitles != hls::Renditions::None
            });
        if has_subtitles {
            output.require_subtitle_use()?;
        }
        Ok(output)
    }
}

fn check_external_audio(audio: &[crate::remux::ExternalAudio]) -> Result<(), Error> {
    for ext in audio {
        if ext.path.as_os_str().is_empty() {
            return Err(Error::InvalidInput("外部音轨路径为空".into()));
        }
        let pure_audio = matches!(
            ext.streams,
            crate::remux::Streams::Audio
                | crate::remux::Streams::AllAudio { video: false }
                | crate::remux::Streams::AudioIndex { video: false, .. }
                | crate::remux::Streams::DeclaredAudio { video: false, .. }
        );
        if !pure_audio {
            return Err(Error::InvalidInput(
                "外部音轨只能选择纯音频流，不能包含视频或字幕".into(),
            ));
        }
    }
    Ok(())
}

/// 自定义 key：加密的分片与 init 段一律用它解密，不请求播放列表里的 key 地址，也不经过 [`crate::Hooks::on_key`]。用于
/// key 地址取不到、没写（EXT-X-KEY 没有 URI）或返回的不是真正的 key，而调用方已知 key 的站点；不加密的分片不受影响。
/// 不实现 `Debug`：key 不进日志。
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyOverride {
    pub key: [u8; 16],
    /// 所有加密的分片与 init 段都用这个 IV；None 时用各自的：分片为播放列表写明的或由媒体序号推出的，init 段为它的
    /// EXT-X-KEY 写明的、没写时为全零（同 hls.js）。IV 只影响解密后的头 16 字节，给错了校验多半发现不了、错的内容照样
    /// 写进输出，只在确知时给
    pub iv: Option<[u8; 16]>,
}

impl JobRequest {
    /// `concurrency` 的默认值：与常见下载器同一量级；站点限流时由调用方调低。
    pub const DEFAULT_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(16).unwrap();

    pub fn new(source: Source, output: OutputOptions) -> Self {
        JobRequest {
            source,
            output,
            key: None,
            concurrency: Self::DEFAULT_CONCURRENCY,
            speed_limit: None,
            clip: None,
            audio_only: false,
            live: Some(LiveOptions::default()),
            reselect: false,
            expected_resolution: None,
            expected_audio: None,
            external_audio: Vec::new(),
            external_subtitles: Vec::new(),
            append: false,
        }
    }

    pub(crate) fn check_selection(&self, selected: Option<&crate::Selected>) -> Result<(), Error> {
        if let Some(resolution) = self.expected_resolution
            && selected.and_then(|s| s.variant.resolution) != Some(resolution)
        {
            return Err(Error::InvalidInput(
                "变体分辨率与预期不符，请重新探测".into(),
            ));
        }
        if let Some(expected) = &self.expected_audio {
            let matches = selected.is_some_and(|s| {
                !s.muxed_audio
                    && s.audio.len() == expected.len()
                    && s.audio.iter().zip(expected).all(|(a, b)| {
                        b.separate
                            && a.group == b.group
                            && a.key == b.key
                            && a.language == b.language
                    })
            });
            if !matches {
                return Err(Error::InvalidInput(
                    "独立音轨或顺序与预期不符，请重新探测".into(),
                ));
            }
        }
        Ok(())
    }

    /// 校验请求，返回补全为绝对路径的输出配置（见 [`OutputOptions::resolve`]）。
    pub(crate) fn validate(&self, local: bool) -> Result<ResolvedOutput, Error> {
        self.source.validate_playlist(local)?;
        if self.clip.is_some_and(|clip| clip.is_empty()) {
            return Err(Error::InvalidInput("只要的一段终点不晚于起点".to_owned()));
        }
        if let Some(live) = self.live {
            live.validate()?;
        }
        let output = self.output.resolve()?;
        if self.audio_only {
            output.require_no_hls()?;
            if self.source.preference.audio == hls::Renditions::None {
                return Err(Error::InvalidInput(
                    "只要音频，选轨偏好却不要音频".to_owned(),
                ));
            }
        }
        if output.subtitles_only.is_some() {
            if self.audio_only {
                return Err(Error::InvalidInput("仅下字幕不能与只要音频同时开启".into()));
            }
            if self.source.rules.video.is_some() || self.source.rules.audio.is_some() {
                return Err(Error::InvalidInput(
                    "仅下字幕不支持设置视频或音频选轨规则".into(),
                ));
            }
            if !self.external_audio.is_empty() || !self.external_subtitles.is_empty() {
                return Err(Error::InvalidInput(
                    "仅下字幕不支持导入外部音轨或外部字幕".into(),
                ));
            }
        }
        if !self.external_audio.is_empty() || !self.external_subtitles.is_empty() {
            if output.merged().is_none() {
                return Err(Error::InvalidInput(
                    "导入外部音轨或外部字幕需要指定合并文件输出".into(),
                ));
            }
            check_external_audio(&self.external_audio)?;
            for ext in &self.external_subtitles {
                if ext.path.as_os_str().is_empty() {
                    return Err(Error::InvalidInput("外部字幕路径为空".into()));
                }
            }
            if !self.external_subtitles.is_empty() {
                output.require_subtitle_use()?;
            }
        }
        if self.append && self.reselect {
            return Err(Error::InvalidInput(
                "按轨增量补下（append）不能与 reselect 同时开启".into(),
            ));
        }
        if self.source.rules.subtitles.is_some()
            || self.source.preference.subtitles != hls::Renditions::None
        {
            output.require_subtitle_use()?;
        }
        Ok(output)
    }
}

/// 调用接口（[`crate::Engine::call`]）的请求。
#[derive(Clone)]
pub struct Call {
    pub method: Method,
    /// None 时不带请求体；GET 不能带
    pub body: Option<Body>,
    /// 响应体的上限，字节：超过时读到即停，报 [`Error::ResponseTooLarge`]
    pub limit: u64,
}

impl Call {
    /// 校验请求体，`http` 为发请求用的设置；不合要求时报 [`Error::InvalidInput`]：GET 带了请求体，Content-Type 放不进
    /// HTTP 请求，或带了请求体而 `http` 的请求头里另有 Content-Type。
    pub(crate) fn validate(&self, http: &HttpOptions) -> Result<(), Error> {
        let Some(body) = &self.body else {
            return Ok(());
        };
        if self.method == Method::Get {
            return Err(Error::InvalidInput("GET 不能带请求体".to_owned()));
        }
        check_header("content-type", &body.content_type).map_err(Error::InvalidInput)?;
        if http.headers.iter().any(|(name, _)| is_content_type(name)) {
            return Err(Error::InvalidInput(
                "带了请求体时 Content-Type 随请求体给出，请求头里不能再带".to_owned(),
            ));
        }
        Ok(())
    }
}

/// 调用接口的请求方法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl Method {
    /// RFC 9110 9.2.1 的安全方法：不改服务器上的状态，可能已发出时可以重发，可以跟随重定向。
    pub(crate) fn safe(self) -> bool {
        self == Method::Get
    }
}

/// 请求体。不实现 `Debug`：常带口令与令牌。
#[derive(Clone)]
pub struct Body {
    /// 作为请求的 Content-Type 发出
    pub content_type: String,
    /// 原样发出
    pub data: Vec<u8>,
}

/// 请求头名 `name` 是 Content-Type（不分大小写）。
pub(crate) fn is_content_type(name: &str) -> bool {
    name.eq_ignore_ascii_case("content-type")
}

/// 不能另给的请求头（`name` 为小写）及原因。
fn forbidden(name: &str) -> Option<&'static str> {
    match name {
        "proxy-authorization" => Some("代理的认证写在代理地址里，放在请求头里会发给源站"),
        "accept-encoding" => Some("本库不解压，服务器按它压缩的内容读不了"),
        "content-length" | "transfer-encoding" => {
            Some("请求体的长度与分块由本库定，另给的会让服务器读错请求体或一直等它")
        }
        "range" => Some("要取的字节范围由本库定"),
        "if-none-match" | "if-modified-since" | "if-match" | "if-unmodified-since" | "if-range" => {
            Some("条件请求会让服务器不返回内容（304、412）")
        }
        _ => None,
    }
}

/// Cookie 请求头 `value` 里的各项（`名=值`），按分号分开、去掉两边的空白；名为空或没有等号的项为 None。
pub(crate) fn cookie_pairs(value: &str) -> impl Iterator<Item = Option<&str>> {
    value
        .split(';')
        .map(str::trim)
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            pair.split_once('=')
                .is_some_and(|(name, _)| !name.trim().is_empty())
                .then_some(pair)
        })
}

/// 地址是 http/https（本库只发这两种请求）；不是时返回原因。
pub(crate) fn check_scheme(url: &Url) -> Result<(), String> {
    if matches!(url.scheme(), "http" | "https") {
        return Ok(());
    }
    Err(format!("只支持 http/https 地址：{}", bare_url(url)))
}

/// 请求头名与值能否放进 HTTP 请求、且不在 [`forbidden`] 列出的头里（回调改出的请求头也按它查）；不能时返回原因。
pub(crate) fn check_header(name: &str, value: &str) -> Result<(), String> {
    let parsed = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| format!("请求头名不合法：{name:?}"))?;
    if let Some(why) = forbidden(parsed.as_str()) {
        return Err(format!("请求头 {name} 不能另给：{why}"));
    }
    reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| format!("请求头 {name} 的值不合法"))?;
    Ok(())
}

/// 一条请求头能否放进 [`HttpOptions::headers`]，不能时返回原因：名与值要能放进 HTTP 请求；不能是决定响应体是什么、
/// 怎么编码的头（Accept-Encoding、Range 与条件请求的 If-*，从浏览器复制的请求头常带着），不能是描述请求体长度与分块的
/// 头（Content-Length、Transfer-Encoding，由本库按请求体定），也不能是 Proxy-Authorization（代理的认证写在代理地址里，
/// 放在请求头里会发给源站）；Cookie 还要是 `名=值; 名=值` 的写法（它要记进 Cookie 存储）。
pub fn check_option_header(name: &str, value: &str) -> Result<(), String> {
    check_header(name, value)?;
    if name.eq_ignore_ascii_case("cookie") && cookie_pairs(value).any(|pair| pair.is_none()) {
        return Err("请求头 Cookie 应为 `名=值; 名=值` 的写法".to_owned());
    }
    Ok(())
}

/// 直播录制方式。
///
/// 录制从当前播放列表里的分片开始（从哪个起见 [`LiveStart`]），按 RFC 8216 6.3.4 的节奏刷新，直到所有轨出现 EXT-X-ENDLIST、调用
/// [`crate::JobControl::stop`]、各轨都录满 `max_duration`、任一轨停滞，或音视频轨不止一条时其中一条的播放列表前后接
/// 不上（序号回退、同一序号换了分片；只有一条音视频轨时另起会话接着录，字幕轨跟着进新会话，见
/// [`crate::NewSession`]）。结束后把已拉到的播放列表处理完、已列出的分片下完再合并，结束原因见 [`crate::LiveEnd`]。
///
/// 停滞：任一轨持续 `stall_timeout` 没有录到新分片（有分片还在排队或下载时不算；一份播放列表列出的新分片全是来源标了
/// EXT-X-GAP 的也不算：直播还在，只是这段没有内容）。结论依据那之后各轨的刷新结果（请求在途的，察觉停滞后再等一个目标时
/// 长；服务器要求等待的照它的意思等，要等过察觉停滞后一个目标时长的以那次失败为据），进程被挂起醒来时不凭挂起前的情况下
/// 结论：这条轨的播放列表不再出新分片或已被删除（404/410），且其他轨也不再出，视为直播已结束，照常合并；有轨刷新失败或
/// 一直不返回，这条轨仍在出新分片却一个都下载不成功，或只有这条轨不再出新分片，任务失败
/// （[`crate::Error::LiveStalled`]），任务目录保留，可稍后续录。
///
/// 字幕轨不参与这些判定（ENDLIST、录满、停滞、续录接着哪个会话都只看音视频轨），它的外部故障只影响它自己：照常刷新，
/// 刷新失败（含 401、403 与不是播放列表的内容）等下次刷新；分片取不到（含 401、403 与不是 WebVTT 的内容）记为缺失；
/// 前后接不上时停下它（它不能单独另起会话：同一会话里序号会重），唯一的音视频轨随后另起会话时它跟着重新开始；随画面进了
/// 新会话、还没在新会话里处理过分片就接不上的，在新会话里按新窗口重新开始，不停。停滞了或停了的报为尾部没录到
/// （[`crate::LiveReport::unrecorded_tails`]）。
///
/// 窗口已滑过、来源标了 EXT-X-GAP 或取不到（404/410、重试后仍失败的临时故障）的分片记为缺失（见
/// [`crate::Output::missed`]），录制继续。音视频轨的其他失败（如 403、key 失败、校验失败）使任务失败。字幕轨的以下情形
/// 同样使任务失败：key 长度不对、加密分片缺 key 地址、组内 init 段变了、播放列表用了不支持的功能（EXT-X-SKIP、
/// EXT-X-I-FRAMES-ONLY）、DRM、回调出错。简化：这些多为来源中途改了加密或格式，没有按字幕轨只影响它自己处理；key
/// 服务器返回错误页（长度不对）这类常见时，改为把字幕分片记为缺失。
///
/// 续录：任务中断后用同样的请求再次运行。至少一条轨当前的窗口与之前录到的接得上（重叠的分片重新下载后内容相同；已录满、
/// 这次不录的轨同样核对），且没有一条轨内容不同时，接着录：补上窗口内之前没录完的分片，时间线连续，之前没录到的轨从窗口
/// 起点并入；否则另起一段，与之前的首尾相接（中断期间的内容不在输出中），之前录过的分片不重录，另起的一段里有轨这次不录
/// （已录满或没有内容）时报 [`crate::WorkDirProblem::Unaligned`]。最后一并合并。地址与记录的不同时，接着录才改记，另起
/// 一段报 [`crate::WorkDirProblem::SourceUnverified`]，这次没有要录的轨时核对一致才改记，未核实的改选报错；重新选
/// 出的轨身份与记录的不同（见 [`JobRequest::reselect`]）而目录里已有它的分片时，须它自己接得上（已录满的同样核对），
/// 别的轨接得上不算，否则同样报错；字幕轨不参与核对，这种情况一定报错。不联网、只合并已录到的部分用
/// [`crate::Engine::merge_recorded`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveOptions {
    /// 每条轨的分片声明时长之和达到此值后不再录，各轨都达到即结束；计入之前各会话已录到的、本次排入下载的、
    /// 本次列出了但取不到的，不计窗口已滑过的（时长未知）与之前运行里缺失的。None 不限，不能为 0
    pub max_duration: Option<Duration>,
    /// 停滞判定的时长，不能为 0；实际至少等三个目标时长（目标时长比它还长时，正常的直播两次出新分片之间
    /// 也会超过它）。大到无法表示的时长视为不限
    pub stall_timeout: Duration,
    /// 新开始的录制从哪里起。续录（任务目录里已有录到的分片）时不看：接着录，还没录到的轨从已录的轨当初的起点起
    pub start: LiveStart,
}

/// 直播从当前播放列表的哪里开始录。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveStart {
    /// 最早的分片：服务器还保留着的都录
    #[default]
    WindowStart,
    /// 从末尾往回这么久，取整到分片（往多了取）；至少录最新的一个分片，比播放列表长时同 `WindowStart`。
    ///
    /// 简化：各轨（含字幕）从各自播放列表的末尾算，服务器更新各轨的时刻不同时起点会差一个分片左右（音画仍按时间戳对
    /// 齐）；要起点也对齐时按 EXT-X-PROGRAM-DATE-TIME 算
    FromEnd(Duration),
}

/// 默认 stall_timeout：直播结束时播放列表多半直接 404 或不再更新，等一分钟足以排除临时故障。
const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(60);

impl LiveOptions {
    /// `stall_timeout` 与 `max_duration` 不能为 0，否则报 [`Error::InvalidInput`]。
    pub fn validate(&self) -> Result<(), Error> {
        if self.stall_timeout.is_zero() {
            return Err(Error::InvalidInput("直播的 stall_timeout 不能为 0".into()));
        }
        if self.max_duration.is_some_and(|d| d.is_zero()) {
            return Err(Error::InvalidInput("直播的 max_duration 不能为 0".into()));
        }
        Ok(())
    }
}

impl Default for LiveOptions {
    fn default() -> Self {
        LiveOptions {
            max_duration: None,
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            start: LiveStart::default(),
        }
    }
}

/// 单个请求的重试策略：可重试的失败按指数退避重试。
///
/// 默认 8 次、0.5 秒起、上限 15 秒：重试前的等待合计约 45 秒（随抖动在 34 到 57 秒之间，不含各次请求本身的
/// 耗时），足以越过常见的短时故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// 总尝试次数（含首次）
    pub attempts: NonZeroU32,
    /// 第 n 次重试前等待 base_delay × 2^(n-1)
    pub base_delay: Duration,
    /// 指数等待的上限；实际等待再乘以 [0.75, 1.25) 的随机抖动。
    /// 服务器在 429/503 中要求（Retry-After）的等待超过此值时不再重试，直接失败
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            attempts: NonZeroU32::new(8).unwrap(),
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(15),
        }
    }
}

/// 超时，都不能为 0。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    /// 两次读到数据之间的最长间隔，等限速的时间不算
    pub read_idle: Duration,
    /// 单次尝试从发出到读完的上限，等限速的时间不算（服务器没给响应体长度时算）；默认 600 秒，几 MB 的分片在几十 KB/s 时仍能读完
    pub request: Duration,
}

impl Timeouts {
    /// 都不能为 0，否则报 [`Error::InvalidInput`]。
    pub fn validate(&self) -> Result<(), Error> {
        if self.connect.is_zero() || self.read_idle.is_zero() || self.request.is_zero() {
            return Err(Error::InvalidInput("超时不能为 0".into()));
        }
        Ok(())
    }
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(15),
            read_idle: Duration::from_secs(30),
            request: Duration::from_secs(600),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_the_library_controls_are_rejected_in_any_case() {
        for name in [
            "Accept-Encoding",
            "range",
            "If-None-Match",
            "IF-MODIFIED-SINCE",
            "Proxy-Authorization",
            "Content-Length",
            "transfer-encoding",
        ] {
            assert!(check_header(name, "x").is_err(), "{name}");
        }
        for name in ["Referer", "Cookie", "Authorization", "X-Token"] {
            assert_eq!(check_option_header(name, "x=1"), Ok(()), "{name}");
        }
        // 选项里的 Cookie 要是 `名=值; 名=值` 的写法；回调改出的不查
        assert!(check_option_header("cookie", "abc123").is_err());
        assert_eq!(check_header("cookie", "abc123"), Ok(()));
    }

    #[test]
    fn cookie_headers_split_into_name_value_pairs() {
        let pairs: Vec<_> = cookie_pairs(" a=1; b=x=y ;; c= ").collect();
        assert_eq!(pairs, [Some("a=1"), Some("b=x=y"), Some("c=")]);
        let pairs: Vec<_> = cookie_pairs("a=1; HttpOnly; =2").collect();
        assert_eq!(pairs, [Some("a=1"), None, None]);
    }
}
