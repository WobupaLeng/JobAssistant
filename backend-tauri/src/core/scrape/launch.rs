//! 会话启动编排：解析 sidecar 目录、抓取任务快照、起一个 sidecar 会话。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::core::domain::profile::DEFAULT_PROFILE;
use crate::core::domain::rules::ExcludeRules;
use crate::core::domain::scoring_llm::LlmClient;
use crate::core::infra::llm::HttpLlmClient;
use crate::core::infra::SqliteStore;
use crate::core::sidecar::ingest::IngestConfig;
use crate::core::sidecar::process::{locate_bundled_sidecar, SidecarConfig};
use crate::core::sidecar::protocol::Command;
use crate::core::sidecar::session::SidecarSession;

use super::filters::ScrapeFilters;
use super::sink::{make_lookup, make_sink};

/// 默认平台标识（`scrape_start` / `login_start` / `session_open` 的缺省值）。
pub const DEFAULT_PLATFORM: &str = "boss";

/// 解析 sidecar 目录：exe 同级优先，其次仓库开发树。
///
/// `manifest_dir` 传 [`crate::core::sidecar::process::locate_script_dir`] 要用的
/// `CARGO_MANIFEST_DIR`——真实调用方用编译期常量，单测可以传假的。
pub fn resolve_script_dir(
    exe_dir: Option<PathBuf>,
    manifest_dir: &Path,
) -> Result<PathBuf, String> {
    // 起不来时必须留下痕迹：界面只显示「启动抓取进程失败」，真正原因（找不到 sidecar.py / python 不在 PATH / ready 超时）全在这行里。
    eprintln!("[sidecar] 解析目录 exe_dir={exe_dir:?} manifest={}", manifest_dir.display());
    let located = crate::core::sidecar::process::locate_script_dir(exe_dir.as_deref(), manifest_dir);
    if let Some(dir) = located {
        return Ok(dir);
    }
    // 打包态不发布 sidecar.py：给一个合成的 `scraper/` 路径，`launch_session` 据父目录找到 sidecar-dist。
    if let Some(exe) = &exe_dir {
        let synthetic = exe.join("scraper");
        if crate::core::sidecar::process::locate_bundled_sidecar(&synthetic).is_some() {
            return Ok(synthetic);
        }
    }
    Err(format!(
        "找不到 scraper/sidecar.py（已查 exe 同级与 {} 的上级目录）。\
         开发态请在仓库根启动；打包态请确认 sidecar-dist/ 随应用发布。",
        manifest_dir.display()
    ))
}

/// 一次抓取任务的快照：崩溃重启时照原样再下发一遍。
/// 只存用户指令不存进度——进度在 [`SidecarSession`] 里，重启时旧计数搬到新会话，计数不会被清零。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeJobSpec {
    pub script_dir: PathBuf,
    pub platform: String,
    pub keywords: Vec<String>,
    /// `0` = 交给 sidecar 的默认上限
    pub max_jd: u32,
    pub min_score: u8,
    /// 用户筛选条件快照（来自 `scrape_defaults`，见 [`super::filters`]）；崩溃重启时照原样重发，不做二次解释。
    pub filters: ScrapeFilters,
    /// 排除规则快照：否决判定留在 Rust core（`ingest`），绝不下放 sidecar。
    pub rules: ExcludeRules,
    /// 是否对规则分 ≥ 门槛的岗位再调大模型打分（界面开关快照）。
    /// 客户端本身不在此结构里（`Arc<dyn>` 不可 `Eq`），由 [`launch_session`] 显式注入。
    pub use_llm: bool,
}

impl ScrapeJobSpec {
    /// 本次任务要下发的 `scrape.start` 命令。
    pub fn start_command(&self) -> Command {
        Command::ScrapeStart {
            platform: self.platform.clone(),
            keywords: self.keywords.clone(),
            max_jd: self.max_jd,
            min_score: self.min_score,
            city: self.filters.city.clone(),
            salary: self.filters.salary.clone(),
            experience: self.filters.experience.clone(),
            degree: self.filters.degree.clone(),
            scale: self.filters.scale.clone(),
            stage: self.filters.stage.clone(),
            industry: self.filters.industry.clone(),
            job_type: self.filters.job_type.clone(),
            max_pages: self.filters.max_pages,
        }
    }
}

/// 拉起一个 sidecar 会话。首次启动与崩溃重启共用此处，避免「重启版少配了某个参数」的分叉。
pub fn launch_session(
    spec: &ScrapeJobSpec,
    store: Arc<SqliteStore>,
    llm: Option<Arc<dyn LlmClient>>,
) -> Result<SidecarSession, String> {
    let scfg = SidecarConfig {
        program: None,
        script_dir: spec.script_dir.clone(),
        // data_dir 用 sidecar 默认值（%LOCALAPPDATA%\ai-job-assistant），改到别处用户会被迫重新扫码登录。
        data_dir: None,
        // 打包态优先跑内嵌解释器的 sidecar.exe；开发态返回 None，走 python。
        bundled: locate_bundled_sidecar(&spec.script_dir),
    };
    let mut icfg = ingest_config_for(spec);
    icfg.llm = llm;
    SidecarSession::start(
        scfg,
        DEFAULT_PROFILE.clone(),
        icfg,
        make_sink(Arc::clone(&store)),
        make_lookup(store),
    )
    .map_err(|e| {
        eprintln!("[sidecar] 启动失败：{e}");
        format!("启动抓取进程失败：{e}")
    })
}

/// 本轮抓取的入库口径（门槛 + 排除词）。抽成 `pub`：复用在跑会话下发新一轮时要用它更新 `SidecarSession::set_ingest`，两处各写一份迟早分叉。
pub fn ingest_config_for(spec: &ScrapeJobSpec) -> IngestConfig {
    IngestConfig {
        min_score: spec.min_score,
        // 用户自定义排除词在此生效：不再恒用 ExcludeRules::default()
        rules: spec.rules.clone(),
        // 客户端由 launch_session 注入；这里只带开关快照。
        llm: None,
        use_llm: spec.use_llm,
    }
}

/// 确保 `guard` 里有一个活着的 sidecar 会话，返回它的 pid。
/// 调用方须持有 `state.0` 的锁（这里不再加锁，否则会自锁）。
pub fn ensure_session_locked(
    guard: &mut Option<SidecarSession>,
    script_dir: PathBuf,
    store: Arc<SqliteStore>,
) -> Result<u32, String> {
    if guard.is_none() {
        let spec = ScrapeJobSpec {
            script_dir,
            // 只起浏览器、不下发抓取：平台/关键词/门槛无意义，但快照要有个合法值。
            platform: DEFAULT_PLATFORM.to_string(),
            keywords: Vec::new(),
            max_jd: 0,
            min_score: crate::core::scoring::SCORE_MIN_DEFAULT,
            filters: ScrapeFilters::default(),
            rules: ExcludeRules::default(),
            // 只起浏览器不打分，不注入大模型客户端。
            use_llm: false,
        };
        let session = launch_session(&spec, store, None)?;
        eprintln!("[sidecar] 已启动 pid={}", session.pid());
        *guard = Some(session);
    }
    Ok(guard.as_ref().expect("刚刚已保证存在").pid())
}

/// 把具体的 `HttpLlmClient` 快照转成 `dyn LlmClient` 句柄；仅 `spec.use_llm` 为真且客户端已配置时返回 `Some`，否则纯规则运行。
pub fn llm_for_spec(
    spec: &ScrapeJobSpec,
    client: &Option<Arc<HttpLlmClient>>,
) -> Option<Arc<dyn LlmClient>> {
    if !spec.use_llm {
        return None;
    }
    client
        .as_ref()
        .map(|c| Arc::clone(c) as Arc<dyn LlmClient>)
}
