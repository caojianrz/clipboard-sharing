# Linux / Windows 验证

引擎（连接、配对码、加密、文本/图片/文件、缓存清理）与平台无关，可以在任何一台机器上跑；
托盘、窗口、系统集成只能真机看。分三层做。

## 第一层：自动化冒烟（任何一台机器）

```bash
cargo build --no-default-features      # 不含界面，不需要 webkit/GTK
bash tools/smoke.sh                    # macOS / Linux
powershell -File tools\smoke.ps1       # Windows
```

脚本在同一台机器上起一收一发两个实例，检查：填地址连接 → 配对码先错一次再输对 →
用同一份数据目录重启，验证「启动时自动重连」开关开着会自己连回去、关着不会自己拨号 →
文本被对端收下 → 3 MB 文件 sha256 一致 + 子目录结构保留 → `--gc --dry` 正常。约 40 秒。

两端用 `CLIPSHARE_PORT` 各占一个端口，发送端用 `CLIPSHARE_PEERS=127.0.0.1:<接收端端口>`
主动拨号；配对码这一步靠 FIFO 喂 stdin（两个进程必须各一个 FIFO，读同一个会抢数据）。

Linux 无桌面时用 `xvfb-run -a bash tools/smoke.sh` 包一层。

> 一个踩过的坑：判断「文本同步成功」不能去读接收端的剪贴板——同一台机器上两端共用
> 系统剪贴板，读到的就是 setter 自己写进去的内容，永远为真。必须看接收端日志里有没有
> 那条随机的文本标记。

## 第二层：CI 矩阵（GitHub）

`.github/workflows/ci.yml` 在 ubuntu-22.04 / windows-latest / macos-latest 上各跑一遍：
引擎编译、单元测试、双实例冒烟；另有一个 job 装好 webkit 依赖编译托盘版本。

三个平台的冒烟都是真跑（Linux 用 Xvfb 提供 X11，Windows 与 macOS 用 runner 自带的桌面会话），
每一项断言都是硬门禁，没有 `continue-on-error`。

它有它测不到的东西：托盘图标、菜单项、粘到资源管理器的效果、防火墙弹窗、开机自启——
这些只能真机点。

## 第三层：真机清单

### 编译

```bash
# Linux，GUI 依赖
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev \
                 libayatana-appindicator3-dev librsvg2-dev
cargo build --release

# Windows（需要 WebView2，Win10 1803+ 一般自带）
cargo build --release
```

### 必测项

| 项 | 怎么算通过 |
|---|---|
| 文本互传 | 两端互粘，中文/emoji/多行不串行 |
| 图片互传 | 截图 → 对端粘贴，透明通道保留 |
| 文件互传 | 单文件、多层目录、含空目录；粘到文件管理器能落盘 |
| 大文件 | 500 MB 以上，进度条连续，sha256 一致 |
| 中断恢复 | 传输中拔网线，对端不留半截目录，下一轮 `--gc` 能收走 |
| 接收确认窗 | 主面板收进托盘时，A 发文件 → B 直接弹出确认窗（置顶、不在任务栏多一个条目），不用打开面板就能点「接收」/「拒绝」；点完窗口自己关，文件落在收件箱 |
| 清单顶替 | A 复制 30 MB 文件等 B 确认，再复制另一个文件：B 的确认窗换成新的，A 的旧记录标「已被新的复制替换」 |
| 取消发送 | A 面板点「等待对方确认」那行的「取消」：行消失，B 的确认窗跟着关闭 |
| 关窗即拒收 | B 直接关掉确认窗：A 那边提示「对方拒绝」，B 不会残留等待中的半截目录 |
| 配对 | 两端配对码一致才允许；拒绝后不能自动重连 |
| 自动重连 | 打开开关后重启，只连已配对设备、不弹配对码；关掉后启动不拨号、失败不弹错误 |
| 托盘 | 图标显示正常、菜单项可用、暂停/自动接收开关生效 |
| 开机自启 | 重启后进程在、托盘在、不再弹第二个实例 |
| 守卫 | 对端离线时复制内容不报错、不阻塞 |

### 平台坑（按经验排序）

**Linux**

1. **Wayland 下剪贴板只对 XWayland 应用可见**。clipboard-rs 走 X11；GNOME 不提供
   `wlr-data-control`，纯 Wayland 原生应用（如新版 GNOME 文本编辑器）互传会失败。
   X11 会话或 XWayland 应用之间正常。这一条是当前最大不确定性，先确认目标发行版用哪种会话。
2. **GNOME 默认不显示托盘**，要装 AppIndicator 扩展；KDE/XFCE 正常。
3. `libayatana-appindicator3` 与旧的 `libappindicator3` 不能同时装，编译报冲突时二选一。

**Windows**

1. 首次运行防火墙会弹窗，要允许**专用网络**：只有一条入站 TCP 48621（改过 `CLIPSHARE_PORT`
   就是那个端口），已经没有任何 UDP 广播了。
2. 路径超过 260 字符需要 `LongPathsEnabled`，否则落盘报错（当前未做 `\\?\` 处理）。
3. 高 DPI 缩放下托盘图标要检查不糊：`.ico` 里带了 16/24/32/48/64/128/256 七档。
   托盘用的是彩色小牌子（`icons/tray-color.png`）——Linux / Windows 没有 macOS 那套
   template 反色，黑色剪影在深色任务栏上会看不见，所以这两个平台统一走彩色。
4. 数据目录：Windows 没有 `HOME`，按 `%USERPROFILE%\.clipshare` 解析（早先读不到
   `HOME` 会退回当前目录，双击启动就变成 exe 旁边一份数据，换目录启动等于换台机器）。

**跨平台**

1. 路径分隔符已归一：发送端 `walk()` 把 `\` 换成 `/`，接收端 `safe_rel()` 只接受
   `Component::Normal`，`..` 和绝对路径一律拒绝。
2. **Windows 文件名非法字符**（`: * ? " < > |`）和保留名（`CON`、`NUL`）从 macOS/Linux
   发过去会创建失败——目前没有改名兜底。
3. **大小写**：Windows 不区分大小写，从 macOS 同时发 `a.txt` 和 `A.txt` 会互相覆盖。

## CI 头几轮抓到的东西

真机矩阵的价值就在这里——下面是本机 macOS 上一直没暴露的问题：

| 现象 | 根因 |
|---|---|
| Linux 上复制文件没反应，文本正常 | `get_files()` 在 X11 返回 `file://` URI，被当成字面路径去 `symlink_metadata`，必然失败；缓存保护也认不出剪贴板引用 |
| Windows 上 4 个缓存测试挂 3 个 | 测试里 `File::open(目录)` 在 Windows 不可用；顺带发现 `last_use` 取 `max(标记, 目录mtime)` 会被写文件顶高，改成标记优先 |
| 复制文件时对端收到一行路径文字 | 读文件列表抢在写入完成前，`get_files()` 返回空 → 降级读文本，把兜底的路径串当正文发了 |
| 偶发「复制了没反应」 | 剪贴板监听漏事件（macOS 上文件变更收到、紧接着的文本变更没回调）；主循环加了 2 秒一次的只读文本轮询兜底 |
| 冒烟脚本报「全部通过」但其实没跑 | PowerShell 参数名撞了只读自动变量 `$home`，异常被吞；改成 `Stop` + 检查项计数 |

## macOS：为什么「编译完双击打不开」

实机上踩到的两个独立问题，都会表现成同一句话——**双击了，界面不出来**。

### 1. `cargo build --release` 不产出 macOS 应用

`target/release/clipshare` 是个裸 Mach-O。双击它等于让终端执行一段程序：
没有 `Info.plist`（拿不到 Bundle ID、图标、版本号）、没有 Dock 图标、
窗口抢不到前台，LaunchServices 里只算一个后台进程。看起来就是「点了没反应」。

`tools/bundle_macos.sh` 把它组装成 `target/release/ClipShare.app`：
`Contents/MacOS/ClipShare` + `Contents/Resources/AppIcon.icns` + `Info.plist`，
最后 ad-hoc 签名。等价于 `cargo tauri build` 的 Mac 产物，只是不依赖额外工具。

### 2. 面板只在「首次启动」显示

原先是「`~/.clipshare/welcomed` 不存在才亮面板」，于是第二次以后启动，
进程起来了、托盘图标也有了，桌面上却什么都没有——用户能看到的只有「没反应」。
现在改成**每次启动都亮面板**，只有显式设 `CLIPSHARE_HIDE_ON_START=1`
（开机自启场景）才静默驻留。

### 3. 关掉面板后如何回来

关窗口 = 收进托盘（同步不中断），这没问题；问题是不接住 macOS 的 `Reopen` 事件时，
**点 Dock 图标也回不来**，只能去翻菜单栏那个很小的托盘图标。
`app.run` 里补了 `RunEvent::Reopen → show_window`。

### 验证方式

```bash
bash tools/bundle_macos.sh
open target/release/ClipShare.app        # 等价于双击
# 确认进程真被当成前台应用登记：
lsappinfo list | grep -A3 ClipShare      # type="Foreground" fileType="APPL"
```
