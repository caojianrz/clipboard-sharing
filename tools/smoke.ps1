# 双实例冒烟测试（Windows）：同一台机器上一收一发，验证按地址连接 → 文本 → 文件。
#
#   powershell -ExecutionPolicy Bypass -File tools\smoke.ps1
#   powershell -File tools\smoke.ps1 -Bin C:\path\to\clipshare.exe
#
# 需要交互桌面会话。注意别用 $home 之类的自动变量当参数名——那是只读的，
# 一撞上就直接报错。

param(
    [string]$Bin = "target\debug\clipshare.exe"
)

# Stop 是关键：脚本自己出 bug 时必须炸出来，绝不能一路「全部通过」蒙混过去
$ErrorActionPreference = "Stop"

if (-not (Test-Path $Bin)) {
    Write-Host "找不到可执行文件：$Bin"
    Write-Host "先编译：cargo build --no-default-features"
    exit 1
}
$Bin = (Resolve-Path $Bin).Path

$work = Join-Path ([IO.Path]::GetTempPath()) ("clipshare-smoke-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
$A = Join-Path $work "a"
$B = Join-Path $work "b"
$SRC = Join-Path $work "src"
New-Item -ItemType Directory -Force -Path $A, $B, $SRC, (Join-Path $SRC "sub") | Out-Null

$procs = @()
$script:failed = 0
$script:checks = 0

function Pass($msg) { $script:checks++; Write-Host "  ok    $msg" }
function Fail($msg) { $script:checks++; $script:failed = 1; Write-Host "  FAIL  $msg" }

# 等日志里出现某段文字，避免写死 sleep
function Wait-Log([string]$Path, [string]$Pattern, [int]$Seconds) {
    for ($i = 0; $i -lt $Seconds; $i++) {
        if ((Test-Path $Path) -and (Select-String -Path $Path -Pattern $Pattern -Quiet -Encoding utf8)) {
            return $true
        }
        Start-Sleep -Seconds 1
    }
    return $false
}

function Start-Peer([string]$Name, [string]$ClipHome, [string]$Log, [int]$Port, [string]$Peers = "", [switch]$NoSend, [switch]$AutoReconnect) {
    $env:CLIPSHARE_HOME = $ClipHome
    $env:CLIPSHARE_NAME = $Name
    $env:CLIPSHARE_PORT = "$Port"
    # 客户端模式：启动时按地址主动连（界面上是用户自己点「连接」）
    if ($Peers) { $env:CLIPSHARE_PEERS = $Peers } else { Remove-Item Env:CLIPSHARE_PEERS -ErrorAction SilentlyContinue }
    $env:CLIPSHARE_AUTO_PAIR = "1"
    $env:CLIPSHARE_AUTO_ACCEPT_MB = "500"
    # 启动时自动重连的开关；不给就是关
    if ($AutoReconnect) { $env:CLIPSHARE_AUTO_RECONNECT = "1" }
    else { Remove-Item Env:CLIPSHARE_AUTO_RECONNECT -ErrorAction SilentlyContinue }
    if ($NoSend) { $env:CLIPSHARE_NO_SEND = "1" }
    else { Remove-Item Env:CLIPSHARE_NO_SEND -ErrorAction SilentlyContinue }
    $p = Start-Process -FilePath $Bin -ArgumentList "--headless" `
        -RedirectStandardOutput $Log -RedirectStandardError "$Log.err" -NoNewWindow -PassThru
    $script:procs += $p
    return $p
}

function Get-Dump([string]$ClipHome) {
    $env:CLIPSHARE_HOME = $ClipHome
    return (& $Bin --dump 2>&1 | Out-String)
}

try {
    Write-Host "二进制  $Bin"
    Write-Host "工作区  $work"
    Write-Host ""

    Start-Peer "接收端" $B (Join-Path $work "b.log") -Port 48641 -NoSend | Out-Null
    Start-Sleep -Seconds 2
    $aProc = Start-Peer "发送端" $A (Join-Path $work "a.log") -Port 48642 -Peers "127.0.0.1:48641"

    $aLog = Join-Path $work "a.log"
    $bLog = Join-Path $work "b.log"

    # ---------- 1. 按地址连接 ----------
    # 没有局域网自动发现：发送端是拿着 127.0.0.1:48641 主动拨过来的。
    # 配对码的输入流程由 shell 版覆盖（Windows 这版用 AUTO_PAIR 跳过交互）。
    if (Wait-Log $aLog "当前在线 1" 25) {
        Pass "连接：填地址后连上 1 台"
    } else {
        Fail "连接：25 秒内没连上"
        Get-Content $aLog -ErrorAction SilentlyContinue | Select-Object -Last 15
        throw "连接阶段失败，后面没有意义"
    }

    # ---------- 1b. 启动时自动重连 ----------
    # 用同一份 home 重启：devices.json 记着地址和公钥，trusted.json 记着信任关系，
    # 开关打开就该自己连回去——不用再给地址，也不用再来一遍配对。
    Stop-Process -Id $aProc.Id -Force -ErrorAction SilentlyContinue
    # 等接收端把那条死连接清掉：同一个设备 id 的第二条连接会被判成重复而关掉
    Start-Sleep -Seconds 2
    $a2Log = Join-Path $work "a2.log"
    Start-Peer "发送端" $A $a2Log -Port 48642 -AutoReconnect | Out-Null
    if (Wait-Log $a2Log "^\[连接\] 接收端" 25) {
        Pass "自动重连：开关打开时启动即连回已配对设备"
    } else {
        Fail "自动重连：开关打开了却没有自己连回去"
        Get-Content (Join-Path $A "devices.json") -ErrorAction SilentlyContinue
        Get-Content $a2Log -ErrorAction SilentlyContinue | Select-Object -Last 12
    }

    # ---------- 2. 文本 ----------
    # 同一台机器上两端共用系统剪贴板，读剪贴板等于读 setter 自己写的内容，证明不了什么。
    # 必须看接收端日志里的「收到」记录。
    $text = "smoke-text-" + [guid]::NewGuid().ToString("N").Substring(0, 8)
    $env:CLIPSHARE_HOLD_SEC = "30"
    $setter = Start-Process -FilePath $Bin -ArgumentList "--set-text", $text -NoNewWindow -PassThru
    $script:procs += $setter

    if (Wait-Log $bLog $text 25) {
        Pass "文本：接收端收到并记入历史"
    } else {
        Fail "文本：接收端没收到「$text」"
        Write-Host "----- 发送端日志 -----"
        Get-Content $aLog -ErrorAction SilentlyContinue | Select-Object -Last 10
        Write-Host "----- 接收端日志 -----"
        Get-Content $bLog -ErrorAction SilentlyContinue | Select-Object -Last 10
    }

    # ---------- 3. 文件 ----------
    $bytes = New-Object byte[] 3000000
    (New-Object Random).NextBytes($bytes)
    [IO.File]::WriteAllBytes((Join-Path $SRC "big.bin"), $bytes)
    $small = New-Object byte[] 20000
    (New-Object Random).NextBytes($small)
    [IO.File]::WriteAllBytes((Join-Path $SRC "small.bin"), $small)
    Set-Content -Path (Join-Path $SRC "sub\note.txt") -Value "nested" -NoNewline

    $want = (Get-FileHash (Join-Path $SRC "big.bin") -Algorithm SHA256).Hash

    $env:CLIPSHARE_HOLD_SEC = "60"
    $files = Start-Process -FilePath $Bin -ArgumentList "--set-files", $SRC -NoNewWindow -PassThru
    $script:procs += $files

    Start-Sleep -Seconds 2
    $dumpFiles = Get-Dump $A

    if (Wait-Log $bLog "已复制到剪贴板" 75) {
        $recv = Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -Filter "big.bin" -File -ErrorAction SilentlyContinue |
                Select-Object -First 1
        if ($recv) {
            $got = (Get-FileHash $recv.FullName -Algorithm SHA256).Hash
            if ($got -eq $want) { Pass "文件：big.bin 3 MB sha256 一致" }
            else { Fail "文件：big.bin 校验不符`n  期望 $want`n  实际 $got" }
        } else { Fail "文件：收件箱里找不到 big.bin" }

        $n = @(Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -File -ErrorAction SilentlyContinue |
               Where-Object { $_.Name -ne ".clipshare-used" }).Count
        if ($n -ge 3) { Pass "文件：收到 $n 个文件（含子目录）" } else { Fail "文件：只收到 $n 个，期望 3 个" }

        if (Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -Filter "note.txt" -File -ErrorAction SilentlyContinue) {
            Pass "文件：子目录结构保留"
        } else { Fail "文件：子目录里的 note.txt 丢了" }
    } else {
        Fail "文件：75 秒内没传完"
        Write-Host "----- 发送端写入 2 秒后的剪贴板（应为文件列表）-----"
        Write-Host $dumpFiles
        Write-Host "----- 发送端日志 -----"
        Get-Content $aLog -ErrorAction SilentlyContinue | Select-Object -Last 12
        Write-Host "----- 接收端日志 -----"
        Get-Content $bLog -ErrorAction SilentlyContinue | Select-Object -Last 12
    }

    # ---------- 4. 缓存 ----------
    $env:CLIPSHARE_HOME = $B
    $gc = (& $Bin --gc --dry 2>&1 | Out-String)
    if ($gc.Contains("收件箱")) { Pass "缓存：--gc --dry 正常" }
    else { Fail "缓存：--gc 输出异常"; Write-Host $gc }
} catch {
    Fail "脚本异常：$($_.Exception.Message)"
} finally {
    foreach ($p in $script:procs) {
        if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    Remove-Item Env:CLIPSHARE_HOLD_SEC -ErrorAction SilentlyContinue
    if ($env:KEEP -ne "1") { Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue }
    else { Write-Host "临时目录保留在 $work" }
}

Write-Host ""
# 检查项数量对不上就说明脚本中途跳过了，不能报通过
if ($script:failed -eq 0 -and $script:checks -ge 7) {
    Write-Host "全部通过"
    exit 0
}
Write-Host "失败（跑了 $($script:checks) 项，预期 7 项）"
exit 1
