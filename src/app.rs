//! Tauri 外壳：托盘图标、主窗口、原生确认框、命令注册。
//!
//! 关键约束：Tauri 的事件循环必须在主线程，所以引擎整个跑在独立线程里，
//! 两者只通过 `Ui` trait（引擎 → 界面）和命令（界面 → 引擎）通信。

use crate::engine::{self, Answer, Config, Prompter};
use crate::ui::{
    CacheInfo, DeviceOp, HistoryItem, OfferInfo, Outgoing, PeerInfo, Progress, StateInfo, Ui,
};

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};

/// 文件确认窗的 label。它和主面板是两个窗口：确认窗只是「收不收」这一件事，
/// 关掉它不影响主面板，主面板收进托盘时它也能单独弹出来。
const OFFER_WINDOW: &str = "offer";

#[derive(Serialize, Clone)]
struct PairRequest {
    key: String,
    name: String,
    addr: String,
    sas: String,
}

/// 主动连入时给前端的载荷：**故意不带 sas**，让用户只能从对方屏幕上抄。
#[derive(Serialize, Clone)]
struct CodeRequest {
    key: String,
    name: String,
    addr: String,
}

pub struct AppUi {
    app: AppHandle,
    prompter: Arc<Prompter>,
    paused: AtomicBool,
    auto_accept: AtomicU64,
    /// 接收文件确认框倒计时（秒），0 = 不自动
    offer_timeout: AtomicU64,
    /// 用户点了「清理缓存」，等引擎下一轮轮询取走
    clean: AtomicBool,
    cache: Mutex<Option<CacheInfo>>,
    snapshot: Mutex<Option<StateInfo>>,
    /// 用户填的地址，等引擎下一轮 tick 取走
    connect: Mutex<Vec<String>>,
    /// 用户点了「断开」的设备 id，等引擎下一轮 tick 关掉那条连接
    disconnects: Mutex<Vec<String>>,
    /// 设备改名 / 删除请求，等引擎下一轮 tick 取走
    device_ops: Mutex<Vec<DeviceOp>>,
    /// 用户点了「取消发送」的清单 id，等引擎下一轮 tick 撤回
    cancels: Mutex<Vec<String>>,
    /// 待输入的配对码：prompt key → 期望值。校验在 Rust 侧做，前端拿不到。
    expect: Mutex<std::collections::HashMap<String, String>>,
    /// 最后一条需要用户回答的提示。前端加载完成前发出的事件会丢，
    /// 所以留一份，`ui_ready` 时补发（引擎在 setup 里就拨号，很容易抢在页面之前）。
    pending: Mutex<Option<(String, serde_json::Value)>>,
    /// 每个配对码输入弹窗已经试了几次。连错 5 次直接放弃，不给无限猜的机会。
    tries: Mutex<std::collections::HashMap<String, u8>>,
    /// 设备列表快照：启动时引擎会比 webview 先推送，事件没人接，
    /// 所以留一份让前端能主动来拉。
    devices: Mutex<Vec<crate::ui::DeviceInfo>>,
    /// 还没被回答的文件提议，按到达顺序排队。确认窗是后建的窗口，
    /// 建窗那一刻前端还没加载完，事件必然收不到，所以列表由 Rust 持有、窗口来拉。
    offers: Mutex<Vec<OfferInfo>>,
    /// 面板上会被改、且要跨重启记住的偏好
    settings: Mutex<crate::settings::Settings>,
    /// settings.json 的落盘位置
    home: std::path::PathBuf,
}

impl AppUi {
    fn new(
        app: AppHandle,
        prompter: Arc<Prompter>,
        auto_accept: u64,
        offer_timeout_secs: u64,
        port: u16,
        home: std::path::PathBuf,
        auto_reconnect: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            app,
            prompter,
            paused: AtomicBool::new(false),
            auto_accept: AtomicU64::new(auto_accept),
            offer_timeout: AtomicU64::new(offer_timeout_secs),
            clean: AtomicBool::new(false),
            cache: Mutex::new(None),
            snapshot: Mutex::new(None),
            connect: Mutex::new(Vec::new()),
            disconnects: Mutex::new(Vec::new()),
            device_ops: Mutex::new(Vec::new()),
            cancels: Mutex::new(Vec::new()),
            expect: Mutex::new(std::collections::HashMap::new()),
            pending: Mutex::new(None),
            tries: Mutex::new(std::collections::HashMap::new()),
            devices: Mutex::new(Vec::new()),
            offers: Mutex::new(Vec::new()),
            settings: Mutex::new(crate::settings::Settings {
                auto_reconnect,
                offer_timeout_secs,
                port,
            }),
            home,
        })
    }

    fn fire<S: Serialize + Clone>(&self, name: &str, payload: S) {
        let _ = self.app.emit(name, payload);
    }

    /// 需要用户回答的提示：记一份再发，前端晚了能补上。
    fn fire_prompt<S: Serialize + Clone>(&self, name: &str, payload: S) {
        if let Ok(v) = serde_json::to_value(&payload) {
            *self.pending.lock().unwrap() = Some((name.to_string(), v));
        }
        self.fire(name, payload);
    }

    fn clear_prompt(&self) {
        *self.pending.lock().unwrap() = None;
    }

    /// 前端就绪：把没送到的提示补发一次。
    fn replay_prompt(&self) {
        let pending = self.pending.lock().unwrap().take();
        if let Some((name, payload)) = pending {
            let _ = self.app.emit(&name, payload);
        }
    }

    fn check_code(&self, key: &str, code: &str) -> bool {
        let expect = self.expect.lock().unwrap();
        expect
            .get(key)
            .map(|want| want == code.trim())
            .unwrap_or(false)
    }

    /// 一条提议有了结论（接收/拒绝/超时/被撤回）：从队列里摘掉，
    /// 队列空了就把确认窗收起来。窗口只看这份队列，自己不留状态。
    fn drop_offer(&self, id: &str) {
        let empty = {
            let mut list = self.offers.lock().unwrap();
            list.retain(|o| o.id != id);
            list.is_empty()
        };
        if !empty {
            return;
        }
        // 稍等一下再收：刚点完「接收」时窗口正显示「已接收，正在传输…」，
        // 立刻消失会像是点了个没反应的按钮。这期间可能又来了新提议，收之前再确认一次。
        let app = self.app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(450));
            let still_empty = app
                .try_state::<Arc<AppUi>>()
                .map(|ui| ui.offers.lock().unwrap().is_empty())
                .unwrap_or(true);
            if still_empty {
                hide_offer_window(&app);
            }
        });
    }

    /// 用户直接关掉确认窗 = 全部拒收。
    ///
    /// 不这么做的话，等待线程要一直挂到倒计时结束，发起方那边也一直显示「等待对方确认」，
    /// 而收方屏幕上已经什么都没有了——那才是最让人困惑的状态。
    fn reject_all_offers(&self) {
        let ids: Vec<String> = {
            let mut list = self.offers.lock().unwrap();
            let ids = list.iter().map(|o| o.id.clone()).collect();
            list.clear();
            ids
        };
        for id in ids {
            self.prompter.answer(&id, false);
        }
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

    fn history_note(&self, id: &str, note: &str) {
        self.fire(
            "history-note",
            serde_json::json!({ "id": id, "note": note }),
        );
    }

    fn offer(&self, o: OfferInfo) {
        {
            let mut list = self.offers.lock().unwrap();
            match list.iter_mut().find(|x| x.id == o.id) {
                Some(slot) => *slot = o.clone(),
                None => list.push(o.clone()),
            }
        }
        self.fire("offer", o.clone());
        // 只弹确认窗，不再把主面板拽到前台——收文件这件事跟面板没关系。
        show_offer_window(&self.app, &o);
    }

    fn offer_done(&self, id: &str) {
        self.fire("offer-done", id.to_string());
        self.drop_offer(id);
    }

    fn offer_sent(&self, o: Outgoing) {
        self.fire("offer-sent", o);
    }

    fn offer_settled(&self, id: &str) {
        self.fire("offer-settled", id.to_string());
    }

    fn take_cancel_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.cancels.lock().unwrap())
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

    /// 主动连入：弹输入框让用户抄对方屏幕上的码。这里**不把 sas 发给前端**，
    /// 校验留在 Rust 侧——前端能拿到就等于「自己念给自己听」，配对码也就没意义了。
    fn ask_pair_code(&self, name: &str, addr: &str, sas: &str) -> bool {
        let key = format!("code:{sas}");
        self.expect
            .lock()
            .unwrap()
            .insert(key.clone(), sas.to_string());
        self.tries.lock().unwrap().insert(key.clone(), 0);
        let rx = self.prompter.register(&key);
        self.fire_prompt(
            "pair-code",
            CodeRequest {
                key: key.clone(),
                name: name.to_string(),
                addr: addr.to_string(),
            },
        );
        show_window(&self.app);
        let ok = rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or(Answer::Reject)
            == Answer::Accept;
        self.expect.lock().unwrap().remove(&key);
        self.tries.lock().unwrap().remove(&key);
        self.prompter.forget(&key);
        self.fire("pair-done", key);
        ok
    }

    /// 被连入：把码显示出来让用户决定。
    fn confirm_pair(&self, name: &str, addr: &str, sas: &str) -> bool {
        let key = format!("pair:{sas}");
        let rx = self.prompter.register(&key);
        self.fire_prompt(
            "pair-request",
            PairRequest {
                key: key.clone(),
                name: name.to_string(),
                addr: addr.to_string(),
                sas: sas.to_string(),
            },
        );
        show_window(&self.app);
        let ok = rx
            .recv_timeout(Duration::from_secs(90))
            .unwrap_or(Answer::Reject)
            == Answer::Accept;
        self.prompter.forget(&key);
        self.fire("pair-done", key);
        ok
    }

    fn devices(&self, list: Vec<crate::ui::DeviceInfo>) {
        *self.devices.lock().unwrap() = list.clone();
        self.fire("devices", list);
    }

    fn take_connect_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.connect.lock().unwrap())
    }

    fn take_disconnect_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.disconnects.lock().unwrap())
    }

    fn take_device_ops(&self) -> Vec<DeviceOp> {
        std::mem::take(&mut *self.device_ops.lock().unwrap())
    }

    fn offer_timeout_secs(&self) -> u64 {
        self.offer_timeout.load(Ordering::Relaxed)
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

/// 确认窗的初始高度，按清单行数估：只发一个文件时窗口就该小一点，像个对话框；
/// 行数多了到上限后列表自己滚，窗口不再长。这个值只用于建窗那一刻，
/// 建好之后页面会量出真实高度再改（见 `fit_offer_window`）。
///
/// 这里算的是**客户端**高度（标题栏由系统另加），常量来自 `ui/offer.html` 的
/// 排版：上下留白 32 + 头像行 40 + 提示条 58 + 倒计时 26 + 按钮行 48 + 列表上边距 10。
fn offer_window_height(o: &OfferInfo) -> f64 {
    let rows = o.entries.len().max(1) as f64;
    let list = (rows * 28.0).clamp(32.0, 380.0);
    (214.0 + list).clamp(246.0, 640.0)
}

/// 弹出「收不收这批文件」的确认窗。
///
/// 窗口是懒建的：平时不存在，第一次有提议才创建，之后复用。放在主窗口里做模态框
/// 有个硬伤——主面板经常在托盘里（`visible: false`），用户必须先被打扰地叫出面板
/// 才能看到确认框；而这一步恰好是他最不想做的。
///
/// 置顶 + 不出现在任务栏，是「像个对话框」的关键：任务栏里多一个条目会被当成
/// 第二个应用窗口，而置顶保证它不会一弹出来就被别的窗口盖住。
fn show_offer_window(app: &AppHandle, o: &OfferInfo) {
    let height = offer_window_height(o);
    if let Some(w) = app.get_webview_window(OFFER_WINDOW) {
        resize_offer_window(&w, height);
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    } else {
        let built = WebviewWindowBuilder::new(
            app,
            OFFER_WINDOW,
            WebviewUrl::App("offer.html".into()),
        )
        .title("接收文件")
        .inner_size(432.0, height)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .center()
        .focused(true)
        .build();
        if let Err(e) = built {
            // 建不出来就只能靠倒计时兜底了，至少要留下线索
            eprintln!("[ui] 确认窗创建失败: {e}");
            return;
        }
    }
    // macOS：应用在后台时，光 set_focus 未必能把窗口带到最前，得先把整个应用亮出来
    #[cfg(target_os = "macos")]
    let _ = app.show();
}

/// 收起来，不销毁。
///
/// 销毁看着更省资源，但踩过一个坑：`destroy()` 之后窗口句柄在 Tauri 的注册表里
/// 还会存活一小会儿，紧接着下一条提议进来 `get_webview_window` 仍然返回 Some，
/// 于是「以为已存在 → show()」作用在一个正在销毁的窗口上，结果是**什么都不显示**。
/// 隐藏没有这个问题，而且复用同一个 webview 比重新建一个快——确认框要的是「立刻出现」。
fn hide_offer_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(OFFER_WINDOW) {
        let _ = w.hide();
    }
}

// ---------- 命令：前端 → 引擎 ----------

#[tauri::command]
fn answer(ui: State<'_, Arc<AppUi>>, key: String, ok: bool) -> bool {
    ui.clear_prompt();
    ui.prompter.answer(&key, ok)
}

/// 面板上点了「连接」。真正拨号在引擎线程，这里只摆进队列。
#[tauri::command]
fn connect(ui: State<'_, Arc<AppUi>>, addr: String) -> bool {
    let addr = addr.trim().to_string();
    if addr.is_empty() {
        return false;
    }
    ui.connect.lock().unwrap().push(addr);
    true
}

/// 面板上点了「断开」。真正的 shutdown 在引擎线程做——只有它握着 Peer。
#[tauri::command]
fn disconnect_device(ui: State<'_, Arc<AppUi>>, id: String) -> bool {
    let id = id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    ui.disconnects.lock().unwrap().push(id);
    true
}

/// 面板上点了「取消发送」。引擎下一轮 tick 撤回清单，并让对端关掉确认框。
#[tauri::command]
fn cancel_offer(ui: State<'_, Arc<AppUi>>, id: String) -> bool {
    let id = id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    ui.cancels.lock().unwrap().push(id);
    true
}

/// 提交配对码。校验在 Rust 侧，错了不清弹窗，让用户重试；连错 5 次直接判失败。
#[tauri::command]
fn submit_code(ui: State<'_, Arc<AppUi>>, key: String, code: String) -> bool {
    let tries = {
        let mut m = ui.tries.lock().unwrap();
        let n = m.entry(key.clone()).or_insert(0);
        *n += 1;
        *n
    };
    if ui.check_code(&key, &code) {
        ui.clear_prompt();
        ui.prompter.answer(&key, true);
        true
    } else {
        if tries >= 5 {
            ui.clear_prompt();
            ui.prompter.answer(&key, false);
        }
        false
    }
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

/// 启动时自动重连的开关。当场写盘——这类开关如果重启就丢，
/// 用户会以为「开了没生效」，而真正的生效时机恰恰是下一次启动。
#[tauri::command]
fn set_auto_reconnect(ui: State<'_, Arc<AppUi>>, on: bool) -> bool {
    let mut s = ui.settings.lock().unwrap();
    s.auto_reconnect = on;
    s.save(&ui.home);
    on
}

/// 接收文件确认框倒计时（秒）。当场写盘，下次启动仍生效；0 = 不自动拒收。
#[tauri::command]
fn set_offer_timeout(ui: State<'_, Arc<AppUi>>, secs: u64) -> u64 {
    let secs = secs.min(3600);
    ui.offer_timeout.store(secs, Ordering::Relaxed);
    let mut s = ui.settings.lock().unwrap();
    s.offer_timeout_secs = secs;
    s.save(&ui.home);
    secs
}

/// 监听端口。写盘即可，真正绑定要等下次启动——监听套接字是启动时建的，
/// 所以这里如实告诉前端「重启后生效」，别假装当场生效。
#[tauri::command]
fn set_port(ui: State<'_, Arc<AppUi>>, port: u16) -> Result<bool, String> {
    if port < crate::settings::MIN_PORT {
        return Err(format!(
            "端口要 ≥ {}（更小的端口需要管理员权限）",
            crate::settings::MIN_PORT
        ));
    }
    let mut s = ui.settings.lock().unwrap();
    if s.port == port {
        return Ok(false);
    }
    s.port = port;
    s.save(&ui.home);
    Ok(true)
}

/// 重启整个应用。改完端口用它生效，比让用户自己去托盘里「退出」再双击快。
///
/// 返回类型写成 bool 只是给 tauri 的命令宏看：`restart()` 是 `!`，不会真的返回。
#[tauri::command]
fn restart_app(app: AppHandle) -> bool {
    app.restart()
}

/// 给设备改本地别名（空串 = 恢复对方原名）。真正落地在引擎线程。
#[tauri::command]
fn rename_device(ui: State<'_, Arc<AppUi>>, id: String, alias: String) -> bool {
    let id = id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    ui.device_ops.lock().unwrap().push(DeviceOp::Rename {
        id,
        alias: alias.trim().to_string(),
    });
    true
}

/// 删除设备：引擎会移除记录、撤销信任，并在该设备在线时断开连接。
#[tauri::command]
fn delete_device(ui: State<'_, Arc<AppUi>>, id: String) -> bool {
    let id = id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    ui.device_ops.lock().unwrap().push(DeviceOp::Delete { id });
    true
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
fn ui_ready(ui: State<'_, Arc<AppUi>>) -> bool {
    // 前端加载完成并成功回调，说明 webview 与 IPC 都正常（无窗口环境下唯一的自检信号）
    eprintln!("[ui] 前端已就绪，IPC 正常");
    // 加载期间可能有连接进来、配对提示已经发过但没人接，这里补一次
    ui.replay_prompt();
    true
}

#[tauri::command]
fn get_devices(ui: State<'_, Arc<AppUi>>) -> Vec<crate::ui::DeviceInfo> {
    ui.devices.lock().unwrap().clone()
}

/// 把确认窗的高度设成 `inner`（客户区）。
///
/// 平台差异是真事：同一个 `set_size`，macOS 上按外框算（标题栏那 30 多像素会从内容里
/// 扣掉），Windows/Linux 上按客户区算。这里不猜也不纠偏——真正量得到窗口大小的是页面
/// （`window.innerHeight`），补偿在 `ui/offer.html` 的 `fitWindow` 里做。
fn resize_offer_window(w: &tauri::WebviewWindow, inner: f64) {
    let _ = w.set_size(tauri::Size::Logical(tauri::LogicalSize::new(432.0, inner)));
}

/// 确认窗自己量出来的内容高度。按行数估算总会差几像素（字体、行高、系统缩放各不相同），
/// 差出来的结果是莫名多一条滚动条或多一块空白，所以让页面把实测值报回来。
#[tauri::command]
fn fit_offer_window(window: tauri::WebviewWindow, height: f64) -> bool {
    if window.label() != OFFER_WINDOW || !height.is_finite() {
        return false;
    }
    resize_offer_window(&window, height.clamp(200.0, 760.0));
    true
}

/// 还没被回答的文件提议。确认窗加载完成比自己被创建晚，事件赶不上，
/// 所以窗口一就绪就来拉这份权威列表。
#[tauri::command]
fn get_offers(ui: State<'_, Arc<AppUi>>) -> Vec<OfferInfo> {
    ui.offers.lock().unwrap().clone()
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
            connect,
            disconnect_device,
            submit_code,
            get_state,
            set_paused,
            set_auto_accept,
            set_auto_reconnect,
            set_offer_timeout,
            set_port,
            restart_app,
            rename_device,
            delete_device,
            cancel_offer,
            open_inbox,
            get_cache,
            get_devices,
            get_offers,
            fit_offer_window,
            clean_cache,
            ui_ready,
            quit_app
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let ui = AppUi::new(
                handle.clone(),
                prompter.clone(),
                cfg.auto_accept,
                cfg.offer_timeout_secs,
                cfg.port,
                cfg.home.clone(),
                cfg.auto_reconnect,
            );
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
                if window.label() == OFFER_WINDOW {
                    // 确认窗没有「最小化到托盘」这回事：要么收、要么不收。
                    // 关掉它就当拒收，否则等待线程要挂到倒计时结束，发起方一直干等。
                    api.prevent_close();
                    if let Some(ui) = window.app_handle().try_state::<Arc<AppUi>>() {
                        ui.reject_all_offers();
                    }
                    let _ = window.hide();
                    return;
                }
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

    // 托盘图标分两份：
    //   macOS 用纯黑 + alpha 的模板图，系统按菜单栏深浅色自动反色；
    //   Windows / Linux 没有这套机制（Tauri 在非 macOS 上把 icon_templated 当 icon 处理），
    //   黑色剪影画在 Ubuntu 默认的深色顶栏上等于隐形，所以换一块自带蓝底的小牌子。
    #[cfg(target_os = "macos")]
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    #[cfg(not(target_os = "macos"))]
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray-color.png"))?;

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
