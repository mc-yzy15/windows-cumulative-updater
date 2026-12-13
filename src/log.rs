//! 日志初始化：控制台 + 按日滚动文件。

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::Result;
use crate::paths;

/// 初始化全局 tracing。返回的 guard 必须在 `main` 中保活到进程退出，
/// 否则缓冲中的日志可能丢失。
pub fn init(verbose: bool) -> Result<WorkerGuard> {
    // -v 只把本 crate 调到 debug，避免第三方 crate（hyper/html5ever）刷屏；
    // RUST_LOG 仍可完全覆盖
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if verbose {
            "info,windows_cumulative_updater=debug"
        } else {
            "info"
        })
    });
    let (file_writer, guard) = tracing_appender::non_blocking(tracing_appender::rolling::daily(
        paths::logs_dir()?,
        "wcu.log",
    ));
    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false);
    let console_layer = tracing_subscriber::fmt::layer();
    tracing_subscriber::registry()
        .with(filter)
        .with(console_layer)
        .with(file_layer)
        .init();
    Ok(guard)
}
