//! sidecar 进程管理：spawn / 写 stdin / 按行读事件 / 优雅退出。纯 `std` 实现，不依赖 Tauri，可独立 `cargo test`。
//! 设计要点：stdin 与 stdout 各由专用线程持有（共享锁 + 管道满会互相等待，表现为「界面卡死但进程还活着」）；读线程读到 EOF 立刻发 `Exited`；崩溃不自动重启（重启策略由调用方决定）；关停有超时上限，绝不让应用退出时挂住。
//! 按职责拆分为 config / handle / codec / job / tests 子模块，对外路径 `core::sidecar::process::*` 不变。

mod codec;
mod config;
mod handle;
mod job;
#[cfg(test)]
mod tests;

pub use codec::{parse_line, protocol_line, LineParse};
pub use config::{
    locate_bundled_sidecar, locate_script_dir, SidecarConfig, BUNDLED_SIDECAR,
    BUNDLED_SIDECAR_DIR, DEFAULT_READY_TIMEOUT, PYTHON_ENV,
};
pub use handle::{SidecarError, SidecarEvent, SidecarHandle};

// 回执类型与读线程既被 `handle` 用、也被 `codec` 用，公开面只有
// `SidecarReply`（`request` 的返回值载体）与 `LineParse`。
pub use handle::SidecarReply;
