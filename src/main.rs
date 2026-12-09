#[cfg(feature = "gui")]
mod app;
mod cache;
mod channel;
mod clip;
mod crypto;
mod devices;
mod engine;
mod files;
mod net;
mod platform;
mod proto;
mod settings;
mod ui;

use clip::ClipContent;
use engine::{Config, Prompter};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const HELP: &str = "\
clipshare — 局域网剪贴板共享

直接运行（无参数）   打开托盘界面
--headless           不开窗口，纯终端模式（调试协议用）
--dump               打印当前剪贴板的真实格式
--set-text <文本>     把文本放进剪贴板（模拟复制）
--set-files <路径...> 把文件放进剪贴板（模拟复制文件）
--gc                 清理一次收件箱缓存（默认按 TTL，--all 忽略 TTL，--dry 只看不删）

环境变量
CLIPSHARE_HOME            数据目录，默认 ~/.clipshare（Windows 为 %USERPROFILE%\\.clipshare）
CLIPSHARE_NAME            设备显示名
CLIPSHARE_PORT            监听端口，默认 48621（对方只填 IP 时用它）
CLIPSHARE_PEERS           启动时主动连接的地址，逗号分隔，如 192.168.1.7
CLIPSHARE_AUTO_ACCEPT_MB  小于该值自动接收，默认 20
CLIPSHARE_AUTO_PAIR=1     自动接受配对（仅开发用，正式环境别有）
CLIPSHARE_AUTO_RECONNECT=0/1  启动时自动重连已配对设备（覆盖 settings.json 里的开关）
CLIPSHARE_NO_SEND=1       只接收不同步出去（展示机 / 联调时定住方向）
CLIPSHARE_HIDE_ON_START=1  启动时不显示面板，只驻留托盘（开机自启用）
CLIPSHARE_CACHE_TTL_HOURS 收件箱保留小时数，默认 24
CLIPSHARE_CACHE_MAX_MB    收件箱容量上限，默认 2048
CLIPSHARE_GC_INTERVAL_SEC 后台清理间隔秒数，默认 300
CLIPSHARE_HOLD_SEC        --set-text / --set-files 写完剪贴板后停留秒数
                          （Linux 的剪贴板由写入进程应答，退出即失效，脚本里必须给）
CLIPSHARE_DEBUG=1         打印每次剪贴板事件，排查「复制了却没反应」
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first().map(|s| s.as_str());

    match first {
        Some("--help") | Some("-h") => {
            print!("{HELP}");
            return;
        }
        Some("--dump") => {
            dump();
            return;
        }
        Some("--set-text") => {
            let text = args[1..].join(" ");
            let ctx = platform::new_ctx().expect("剪贴板不可用");
            platform::write_content(&ctx, &ClipContent::Text { text }).expect("写入失败");
            println!("已放入文本");
            hold(0);
            return;
        }
        Some("--set-files") => {
            set_files(&args[1..]);
            return;
        }
        Some("--gc") => {
            gc(&args[1..]);
            return;
        }
        Some("--headless") => {
            if let Err(e) = headless() {
                eprintln!("启动失败: {e:#}");
                std::process::exit(1);
            }
            return;
        }
        _ => {}
    }

    // 无参数 = 起托盘。没编 GUI 的构建（CI 里的引擎测试）走到这里说明用错了。
    #[cfg(feature = "gui")]
    {
        if let Err(e) = app::run() {
            eprintln!("启动失败: {e:#}");
            std::process::exit(1);
        }
    }
    #[cfg(not(feature = "gui"))]
    {
        eprintln!("这个构建没有图形界面，请用 --headless 或 --gc 等命令行模式");
        std::process::exit(2);
    }
}

/// 纯终端模式：引擎 + 终端 UI，用来在没有窗口的环境里验证同步链路。
fn headless() -> anyhow::Result<()> {
    let cfg = Config::from_env();
    let prompter = Arc::new(Prompter::default());
    let ui: Arc<dyn ui::Ui> = Arc::new(ui::CliUi::new(
        cfg.auto_accept,
        cfg.offer_timeout_secs,
        prompter.clone(),
    ));
    engine::start(cfg, ui, prompter)?;
    engine::block_forever();
    Ok(())
}

fn dump() {
    use clipboard_rs::common::RustImage;
    use clipboard_rs::Clipboard;
    let ctx = platform::new_ctx().expect("剪贴板不可用");
    println!("formats: {:?}", ctx.available_formats());
    println!("files:   {:?}", ctx.get_files());
    println!(
        "text:    {:?}",
        ctx.get_text()
            .map(|t| t.chars().take(40).collect::<String>())
    );
    println!("image:   {:?}", ctx.get_image().map(|i| i.get_size()));
    match platform::read_current(&ctx) {
        Some(c) => println!("read_current => {:?}", engine::fingerprint(&c)),
        None => println!("read_current => None"),
    }
}

/// 命令行清理一次收件箱，用来验证策略和排查「文件不见了」的现场。
fn gc(args: &[String]) {
    let force = args.iter().any(|a| a == "--all");
    let dry = args.iter().any(|a| a == "--dry");
    let cfg = Config::from_env();
    let inbox = cfg.home.join("inbox");
    let policy = cache::Policy::from_env();

    // 剪贴板当前引用的路径要保护起来，否则命令行清理会把用户正要粘的东西删掉
    let clip_paths = match platform::new_ctx() {
        Ok(ctx) => platform::read_files(&ctx),
        Err(_) => Vec::new(),
    };

    let r = cache::sweep(
        &inbox,
        &policy,
        &std::collections::HashSet::new(),
        &clip_paths,
        force,
        dry,
    );

    println!("收件箱  {}", inbox.display());
    println!(
        "策略    TTL {} 小时 / 上限 {} / 最小保留 {} 分钟",
        policy.ttl.as_secs() / 3600,
        cache::human(policy.max_bytes),
        policy.grace.as_secs() / 60
    );
    println!(
        "清理前  {} 项 / {}",
        r.before.entries,
        cache::human(r.before.bytes)
    );
    println!(
        "{} {} 项 / {}",
        if dry { "可删除 " } else { "已删除 " },
        r.removed,
        cache::human(r.freed)
    );
    println!(
        "保留    {} 项 / {}（其中 {} 项正被接收或剪贴板引用）",
        r.after.entries,
        cache::human(r.after.bytes),
        r.frozen
    );
}

fn set_files(paths: &[String]) {
    let paths: Vec<String> = paths
        .iter()
        .map(|p| {
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| PathBuf::from(p))
                .to_string_lossy()
                .to_string()
        })
        .collect();
    let n = paths.len();
    let ctx = platform::new_ctx().expect("剪贴板不可用");
    platform::write_content(&ctx, &ClipContent::Files { paths }).expect("写入失败");
    println!("已把 {} 个路径放进剪贴板", n);
    hold(15);
}

/// 写完剪贴板后停留一会儿。
///
/// 这一条是为了 Linux：X11 的剪贴板内容由「owner 进程」应答请求，
/// 写入方一退出，内容立刻变空（Windows 会把数据拷进系统剪贴板，不受影响；
/// macOS 的 pasteboard 同样由写入方持有）。所以模拟一次复制必须保持进程存活，
/// 否则 `--set-text` 在 Linux 上等于什么都没做。
fn hold(default_secs: u64) {
    let secs = std::env::var("CLIPSHARE_HOLD_SEC")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_secs);
    if secs == 0 {
        return;
    }
    println!("保持 {} 秒后退出…", secs);
    thread::sleep(Duration::from_secs(secs));
}
