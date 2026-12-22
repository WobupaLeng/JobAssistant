//! 抓取编排（会话启停 / 重启策略 / 敏感库端口），从 `commands_scrape.rs` 下沉而来，不依赖 Tauri。
//! 只认 `SqliteStore` 与 `SidecarSession`；纯判定（[`restart_decision`] / [`tail_hint`] / [`finalize_idle_progress`] / [`plan_restart`]）是零副作用函数，可单独钉在单测里。
//! 按职责拆分为 launch / filters / sink / restart / tests 子模块，对外路径 `core::scrape::*` 不变（公开项全部 re-export 到本模块根，调用方 `use` 不用改）。

mod filters;
mod launch;
mod restart;
mod sink;
#[cfg(test)]
mod tests;

pub use filters::{exclude_rules_from_defaults, filters_from_defaults, ScrapeFilters};
pub use launch::{
    ensure_session_locked, ingest_config_for, launch_session, llm_for_spec, resolve_script_dir,
    ScrapeJobSpec, DEFAULT_PLATFORM,
};
pub use restart::{
    finalize_idle_progress, finish_restart, give_up_reason, plan_restart, restart_decision,
    restart_log_line, restart_session, tail_hint, RestartAction, RestartPlan,
    FALLBACK_STOP_REASON, MAX_AUTO_RESTARTS,
};
pub use sink::{make_lookup, make_sink};
