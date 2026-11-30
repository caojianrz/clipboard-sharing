# Linux / Windows 验证

引擎（发现、配对、加密、文本/图片/文件、缓存清理）与平台无关，可以在任何一台机器上跑；
托盘、窗口、系统集成只能真机看。分三层做。

## 第一层：自动化冒烟（任何一台机器）

```bash
cargo build --no-default-features      # 不含界面，不需要 webkit/GTK
bash tools/smoke.sh                    # macOS / Linux
powershell -File tools\smoke.ps1       # Windows
```

脚本在同一台机器上起一收一发两个实例，检查：互相发现 → 自动配对 → 文本到达对端剪贴板 →
3 MB 文件 sha256 一致 + 子目录结构保留 → `--gc --dry` 正常。约 20 秒。

Linux 无桌面时用 `xvfb-run -a bash tools/smoke.sh` 包一层。

## 第二层：CI 矩阵（GitHub）

`.github/workflows/ci.yml` 在 ubuntu-22.04 / windows-latest / macos-14 上各跑一遍：
引擎编译、单元测试、双实例冒烟；另有一个 job 装好 webkit 依赖编译托盘版本。

注意：Windows 托管 runner 是服务化会话，剪贴板 API 可能打不开，那一步设了
`continue-on-error`。**它通过不代表 Windows 能粘贴，真机验证不能省。**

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
| 配对 | 两端配对码一致才允许；拒绝后不能自动重连 |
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

1. 首次运行防火墙会弹窗，要允许**专用网络**；UDP 48620 + 随机 TCP 端口。
2. 路径超过 260 字符需要 `LongPathsEnabled`，否则落盘报错（当前未做 `\\?\` 处理）。
3. 高 DPI 缩放下托盘图标要检查不糊：`.ico` 里带了 16/24/32/48/64/128/256 七档。

**跨平台**

1. 路径分隔符已归一：发送端 `walk()` 把 `\` 换成 `/`，接收端 `safe_rel()` 只接受
   `Component::Normal`，`..` 和绝对路径一律拒绝。
2. **Windows 文件名非法字符**（`: * ? " < > |`）和保留名（`CON`、`NUL`）从 macOS/Linux
   发过去会创建失败——目前没有改名兜底。
3. **大小写**：Windows 不区分大小写，从 macOS 同时发 `a.txt` 和 `A.txt` 会互相覆盖。
