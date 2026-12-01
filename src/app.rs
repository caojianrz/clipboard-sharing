//! Tauri 外壳：托盘图标、主窗口、原生确认框、命令注册。
//!
//! 关键约束：Tauri 的事件循环必须在主线程，所以引擎整个跑在独立线程里，
//! 两者只通过 `Ui` trait（引擎 → 界面）和命令（界面 → 引擎）通信。

use crate::engine::{self, Config, Prompter};
use crate::ui::{CacheInfo, HistoryItem, OfferInfo, PeerInfo, Progress, StateInfo, Ui};

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

#[derive(Serialize, Clone)]
struct PairRequest {
    key: String,
    name: String,
    sas: String,
}

pub struct AppUi {
    app: AppHandle,
    prompter: Arc<Prompter>,
    paused: AtomicBool,
    auto_accept: AtomicU64,
    /// 用户点了「清理缓存」，等引擎下一轮轮询取走
    clean: AtomicBool,
    cache: Mutex<Option<CacheInfo>>,
    snapshot: Mutex<Option<StateInfo>>,
}

impl AppUi {
    fn new(app: AppHandle, prompter: Arc<Prompter>, auto_accept: u64) -> Arc<Self> {
        Arc::new(Self {
            app,
            prompter,
            paused: AtomicBool::new(false),
            auto_accept: AtomicU64::new(auto_accept),
            clean: AtomicBool::new(false),
            cache: Mutex::new(None),
            snapshot: Mutex::new(None),
        })
    }

    fn fire<S: Serialize + Clone>(&self, name: &str, payload: S) {
        let _ = self.app.emit(name, payload);
    }
}

impl Ui for AppUi {
    fn state(&self, s: StateInfo) {
        *self.snapshot.lock().unwrap() = Some(s.clone());
        self.fire("state", s);
    }

    fn peers(&self, list: Vec<PeerInfo>) {
        self.fire("peers", list);
    }

    fn history(&self, h: HistoryItem) {
        self.fire("history", h);
    }

    fn offer(&self, o: OfferInfo) {
        self.fire("offer", o);
        show_window(&self.app);
    }

    fn offer_done(&self, id: &str) {
        self.fire("offer-done", id.to_string());
    }

    fn progress(&self, p: Progress) {
        self.fire("progress", p);
    }

    fn toast(&self, level: &str, text: &str) {
        self.fire(
            "toast",
            Toast {
                level: level.to_string(),
                text: text.to_string(),
            },
        );
    }

    /// 配对必须挡住会话线程，所以这里是阻塞的：登记 → 弹框 → 等答案（超时即拒绝）。
    fn ask_pair(&self, name: &str, sas: &str) -> bool {
        let key = format!("pair:{sas}");
        let rx = self.prompter.register(&key);
        self.fire(
            "pair-request",
            PairRequest {
                key: key.clone(),
                name: name.to_string(),
                sas: sas.to_string(),
            },
        );
        show_window(&self.app);
        let ok = rx.recv_timeout(Duration::from_secs(90)).unwrap_or(false);
        self.prompter.forget(&key);
        self.fire("pair-done", key);
        ok
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    fn auto_accept(&self) -> u64 {
        self.auto_accept.load(Ordering::Relaxed)
    }

    fn cache(&self, info: CacheInfo) {
        *self.cache.lock().unwrap() = Some(info.clone());
        self.fire("cache", info);
    }

    fn take_clean_request(&self) -> bool {
        self.clean.swap(false, Ordering::Relaxed)
    }
}

#[derive(Serialize, Clone)]
struct Toast {
    level: String,
    text: String,
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

// ---------- 命令：前端 → 引擎 ----------

#[tauri::command]
fn answer(ui: State<'_, Arc<AppUi>>, key: String, ok: bool) -> bool {
    ui.prompter.answer(&key, ok)
}

#[tauri::command]
fn get_state(ui: State<'_, Arc<AppUi>>) -> Option<StateInfo> {
    ui.snapshot.lock().unwrap().clone()
}

#[tauri::command]
fn set_paused(ui: State<'_, Arc<AppUi>>, paused: bool) -> bool {
    ui.paused.store(paused, Ordering::Relaxed);
    paused
}

#[tauri::command]
fn set_auto_accept(ui: State<'_, Arc<AppUi>>, mb: u64) -> u64 {
    let mb = mb.clamp(0, 10240);
    ui.auto_accept.store(mb * 1024 * 1024, Ordering::Relaxed);
    mb
}

#[tauri::command]
fn open_inbox(ui: State<'_, Arc<AppUi>>) -> Result<(), String> {
    let dir = ui
        .snapshot
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| std::path::PathBuf::from(&s.home).join("inbox"))
        .ok_or("引擎尚未就绪")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    open_path(&dir).map_err(|e| e.to_string())
}

#[tauri::command]
fn ui_ready() -> bool {
    // 前端加载完成并成功回调，说明 webview 与 IPC 都正常（无窗口环境下唯一的自检信号）
    eprintln!("[ui] 前端已就绪，IPC 正常");
    true
}

#[tauri::command]
fn get_cache(ui: State<'_, Arc<AppUi>>) -> Option<CacheInfo> {
    ui.cache.lock().unwrap().clone()
}

/// 只是举旗，真正删除在引擎线程里做——它才知道哪些目录不能被碰。
#[tauri::command]
fn clean_cache(ui: State<'_, Arc<AppUi>>) -> bool {
    ui.clean.store(true, Ordering::Relaxed);
    true
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

fn open_path(p: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(p)
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(p)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(p)
            .spawn()
            .map(|_| ())
    }
}

// ---------- 启动 ----------

pub fn run() -> anyhow::Result<()> {
    let cfg = Config::from_env();
    let prompter = Arc::new(Prompter::default());

    let builder = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            answer,
            get_state,
            set_paused,
            set_auto_accept,
            open_inbox,
            get_cache,
            clean_cache,
            ui_ready,
            quit_app
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let ui = AppUi::new(handle.clone(), prompter.clone(), cfg.auto_accept);
            app.manage(ui.clone());

            build_tray(&handle, ui.clone())?;
            engine::start(cfg.clone(), ui.clone(), prompter.clone())?;

            // 每次启动都亮面板。
            //
            // 这里原先用「首次启动」标记（~/.clipshare/welcomed）来决定要不要显示，
            // 后果是第二次以后启动窗口默认隐藏、桌面上什么都不出现——用户双击图标
            // 看到的就是「没有反应」。剪贴板工具常驻托盘不假，但「用户主动启动」
            // 和「开机自启」是两件事：前者必须给反馈，后者才应该安静。
            let hide_on_start = std::env::var("CLIPSHARE_HIDE_ON_START")
                .map(|v| v == "1")
                .unwrap_or(false);
            if !hide_on_start {
                show_window(&handle);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关窗口 = 收进托盘，同步不中断。这是剪贴板工具的常识行为。
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        });

    let app = builder.build(tauri::generate_context!())?;
    app.run(|app, event| {
        // macOS：窗口被关掉后会收进托盘，之后再点 Dock 图标或从访达「打开」，
        // 系统只会发 Reopen 事件，不处理的话就是「应用活着，但怎么点都看不到界面」——
        // 用户只能去翻菜单栏那个不起眼的托盘图标。这里把它接回面板。
        //
        // `RunEvent::Reopen` 只有 macOS 版本才存在（其它平台编译期就没有这个变体），
        // 所以必须 cfg 掉，否则 Linux/Windows 的界面 job 直接编译失败。
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_window(app);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app, event);
    });
    Ok(())
}

fn build_tray(app: &AppHandle, ui: Arc<AppUi>) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "打开面板", true, None::<&str>)?;
    let pause = CheckMenuItem::with_id(app, "pause", "暂停同步", true, false, None::<&str>)?;
    let inbox = MenuItem::with_id(app, "inbox", "打开收件箱", true, None::<&str>)?;
    let clean = MenuItem::with_id(app, "clean", "清理缓存", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出 ClipShare", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &pause, &inbox, &clean, &sep, &quit])?;

    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;

    let pause_for_menu = pause.clone();
    TrayIconBuilder::with_id("main")
        .icon_templated(icon)
        .tooltip("ClipShare")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => show_window(app),
            "inbox" => {
                if let Some(s) = ui.snapshot.lock().unwrap().as_ref() {
                    let _ = open_path(&std::path::PathBuf::from(&s.home).join("inbox"));
                }
            }
            "pause" => {
                let now = !ui.paused.load(Ordering::Relaxed);
                ui.paused.store(now, Ordering::Relaxed);
                let _ = pause_for_menu.set_checked(now);
                ui.fire("paused", now);
            }
            "clean" => {
                ui.clean.store(true, Ordering::Relaxed);
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}
