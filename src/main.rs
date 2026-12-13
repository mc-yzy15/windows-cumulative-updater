//! `wcu` 命令行入口。

use std::process::ExitCode;

use anyhow::anyhow;
use chrono::{Datelike, Local, Utc};
use clap::{Parser, Subcommand};

use windows_cumulative_updater::catalog::{
    Arch, CatalogEntry, CatalogSource, SearchCriteria, SourceKind, build_source, filter,
};
use windows_cumulative_updater::detect;
use windows_cumulative_updater::download;
use windows_cumulative_updater::install;
use windows_cumulative_updater::paths;
use windows_cumulative_updater::state::State;
use windows_cumulative_updater::verify;
use windows_cumulative_updater::version_map;

#[derive(Parser)]
#[command(
    name = "wcu",
    version,
    about = "当 Windows Update / ESU 不再推送累积更新时，从 Microsoft Update Catalog 安装最新累积更新"
)]
struct Cli {
    /// Catalog 数据来源
    #[arg(long, value_enum, default_value_t = SourceKind::Auto, global = true)]
    source: SourceKind,
    /// 允许 Preview（“C”版）更新
    #[arg(long, global = true)]
    allow_preview: bool,
    /// 并行下载线程数（微软 CDN 支持分段并行，断流时每段独立续传；实际会被封顶到 8）
    #[arg(long, global = true, default_value_t = 8)]
    connections: usize,
    /// 详细日志
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 只检查：显示本机版本与 Catalog 最新可用更新，不做任何改动
    Check,
    /// 列出 Catalog 上匹配本机的候选更新
    List,
    /// 下载并校验最新累积更新（不安装）
    Download {
        /// 指定 KB 号（默认自动选择最新的安全 B 版）
        #[arg(long)]
        kb: Option<u32>,
    },
    /// 下载（若需要）并静默安装最新累积更新；需要管理员权限；永不自动重启
    Install {
        /// 指定 KB 号（默认自动选择最新的安全 B 版）
        #[arg(long)]
        kb: Option<u32>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match windows_cumulative_updater::log::init(cli.verbose) {
        // guard 必须保活到 run 结束，否则缓冲日志可能丢失
        Ok(guard) => {
            let result = run(&cli);
            drop(guard);
            match result {
                Ok(code) => code,
                Err(e) => {
                    eprintln!("错误: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("错误: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> anyhow::Result<ExitCode> {
    let sys = detect::detect_system()?;
    let target = version_map::require_target(&sys.display_version, sys.build_number)?;
    println!(
        "本机: {} {} build {} ({:?}, {})",
        target.product_family,
        sys.display_version,
        sys.full_build(),
        sys.arch,
        sys.edition_id
    );

    let source = build_source(cli.source)?;
    let mut state = State::load();
    state.last_check = Some(Utc::now().to_rfc3339());

    match &cli.command {
        Command::Check => {
            let criteria = base_criteria(cli, target, sys.arch, None);
            let entries = filter::filter_entries(source.search(&criteria)?, &criteria);
            let Some(best) = filter::pick_latest(&entries) else {
                println!(
                    "未在 Catalog 找到匹配的累积更新（来源 {}）。",
                    source.name()
                );
                return Ok(ExitCode::SUCCESS);
            };
            print_entry(best);
            if let Some(pin) = state.verified_hash(best.kb) {
                println!(
                    "已验证缓存: SHA256 {}（记录于 {}）",
                    pin.sha256, pin.verified_at
                );
            }
            state.save()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::List => {
            let criteria = base_criteria(cli, target, sys.arch, None);
            let mut entries = filter::filter_entries(source.search(&criteria)?, &criteria);
            entries.sort_by_key(|e| (e.parsed.year, e.parsed.month));
            if entries.is_empty() {
                println!("未找到候选更新（来源 {}）。", source.name());
                return Ok(ExitCode::SUCCESS);
            }
            for e in &entries {
                print_entry(e);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Download { kb } => {
            let (_, dl, v) = fetch_and_verify(&*source, cli, target, sys.arch, *kb, &mut state)?;
            println!("下载完成: {}", dl.path.display());
            println!("SHA256: {}", v.sha256);
            println!("签名者: {}", v.signer);
            state.save()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Install { kb } => {
            if !detect::is_elevated()? {
                return Err(anyhow!(
                    "install 需要管理员权限：请以管理员身份打开终端后重试（本工具不会自行提权）"
                ));
            }
            let (entry, dl, v) =
                fetch_and_verify(&*source, cli, target, sys.arch, *kb, &mut state)?;
            println!("安装包就绪: {}（SHA256 {}）", dl.path.display(), v.sha256);
            let outcome = install::install_msu(&dl.path)?;
            state.last_installed_kb = Some(entry.kb);
            state.save()?;
            match outcome {
                install::InstallOutcome::Installed => println!("KB{} 安装完成。", entry.kb),
                install::InstallOutcome::InstalledRebootRequired => {
                    println!("KB{} 安装完成，需要重启后生效。", entry.kb);
                }
                install::InstallOutcome::AlreadyInstalled => {
                    println!("KB{} 之前已经安装过。", entry.kb);
                }
                install::InstallOutcome::NotApplicable => {
                    println!("KB{} 不适用于本机（可能已被更新版本取代）。", entry.kb);
                }
            }
            if detect::reboot_pending()? {
                println!(
                    "注意：存在待重启生效的更新。是否重启、何时重启由你决定，本工具不会自动重启。"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// 由本机检测结果构造搜索条件（当月 1 日为窗口起点）。
fn base_criteria(
    cli: &Cli,
    target: &'static version_map::VersionTarget,
    arch: Arch,
    kb: Option<u32>,
) -> SearchCriteria {
    let today = Local::now().date_naive();
    SearchCriteria {
        target,
        arch,
        allow_preview: cli.allow_preview,
        kb,
        month_start: today.with_day(1).unwrap_or(today),
    }
}

/// 查找 → 下载 → 校验的公共流程；已有通过校验的本地缓存时直接复用。
fn fetch_and_verify(
    source: &dyn CatalogSource,
    cli: &Cli,
    target: &'static version_map::VersionTarget,
    arch: Arch,
    kb: Option<u32>,
    state: &mut State,
) -> anyhow::Result<(CatalogEntry, download::DownloadResult, verify::Verification)> {
    let criteria = base_criteria(cli, target, arch, kb);
    let entries = filter::filter_entries(source.search(&criteria)?, &criteria);
    let best = filter::pick_latest(&entries)
        .ok_or_else(|| anyhow!("Catalog 上没有匹配的累积更新（来源 {}）", source.name()))?
        .clone();
    let kb = best.kb;

    // 已有通过校验的本地缓存且哈希一致 → 跳过下载
    if let Some(pin) = state.verified_hash(kb) {
        let path = paths::downloads_dir()?.join(format!("KB{kb}.msu"));
        if path.exists() && verify::sha256_file(&path).is_ok_and(|sha| sha == pin.sha256) {
            tracing::info!("使用已验证的本地缓存 KB{kb}");
            let v = verify::verify_msu(&path, kb, state)?;
            let dl = download::DownloadResult {
                path,
                sha256: v.sha256.clone(),
                size_bytes: v.size_bytes,
            };
            return Ok((best, dl, v));
        }
    }

    let urls = source.download_urls(&best)?;
    let dir = paths::downloads_dir()?;
    // 分段逻辑本身以 MAX_SEGMENTS(8) 封顶；这里再把非正值归一
    let connections = cli.connections.clamp(1, 16);
    let dl = download::download_msu(&best, &urls, &dir, connections)?;
    let v = verify::verify_msu(&dl.path, kb, state)?;
    state.record_verified(kb, v.sha256.clone(), v.size_bytes);
    Ok((best, dl, v))
}

fn print_entry(e: &CatalogEntry) {
    println!(
        "KB{}  {}-{:02}  {} MB  分类:{}  发布:{}",
        e.kb,
        e.parsed.year,
        e.parsed.month,
        e.size_bytes / 1_000_000,
        if e.classification.is_empty() {
            "?"
        } else {
            e.classification.as_str()
        },
        e.last_updated
    );
    println!("    {}", e.title);
}
