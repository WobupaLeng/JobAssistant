//! 业务核心 crate。分层铁律：本 crate **不得依赖 `tauri`**，[`domain`] 不得依赖 `rusqlite` / `reqwest` 等具体技术。
//! 这样领域规则可以用纯 `cargo test` 毫秒级验证，不必启动窗口或浏览器。

pub mod domain;
pub mod infra;
/// 抓取编排（会话启停 / 重启策略 / 敏感库端口）。
/// 从命令层下沉而来：本模块只依赖 `infra` 与 `sidecar`，不依赖 `tauri`。
pub mod scrape;
pub mod sidecar;

/// 打分口径常量：唯一来源。前端**禁止硬编码**这两个值，必须通过 `get_scoring_spec` 命令获取，否则会再现静默错分。
pub mod scoring {
    /// 分数上限。100 分制（SPEC-002 D3 决策）。
    pub const SCORE_MAX: u8 = 100;
    /// 低于此分数的 JD 不入库。
    pub const SCORE_MIN_DEFAULT: u8 = 70;
}
