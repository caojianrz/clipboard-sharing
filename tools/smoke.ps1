# 双实例冒烟测试（Windows）：同一台机器上一收一发，验证发现 → 配对 → 文本 → 文件。
#
#   powershell -ExecutionPolicy Bypass -File tools\smoke.ps1
#   powershell -File tools\smoke.ps1 -Bin C:\path\to\clipshare.exe
#
# 需要交互桌面会话，服务/无头会话里剪贴板不可用（CI 的服务化 runner 就是这种情况）。

param(
    [string]$Bin = "target\debug\clipshare.exe"
)

$ErrorActionPreference = "Continue"

if (-not (Test-Path $Bin)) {
    Write-Host "找不到可执行文件：$Bin"
    Write-Host "先编译：cargo build --no-default-features"
    exit 1
}
$Bin = (Resolve-Path $Bin).Path

$work = Join-Path $env:TEMP ("clipshare-smoke-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
$A = Join-Path $work "a"
$B = Join-Path $work "b"
$SRC = Join-Path $work "src"
New-Item -ItemType Directory -Force -Path $A, $B, $SRC, (Join-Path $SRC "sub") | Out-Null

$procs = @()
$script:failed = 0

function Pass($msg) { Write-Host "  ok    $msg" }
function Fail($msg) { Write-Host "  FAIL  $msg"; $script:failed = 1 }

# 等日志里出现某段文字，避免写死 sleep
function Wait-Log([string]$path, [string]$pattern, [int]$seconds) {
    for ($i = 0; $i -lt $seconds; $i++) {
        if ((Test-Path $path) -and (Select-String -Path $path -Pattern $pattern -Quiet)) { return $true }
        Start-Sleep -Seconds 1
    }
    return $false
}

function Start-Peer([string]$name, [string]$home, [string]$log, [switch]$NoSend) {
    $env:CLIPSHARE_HOME = $home
    $env:CLIPSHARE_NAME = $name
    $env:CLIPSHARE_AUTO_PAIR = "1"
    $env:CLIPSHARE_AUTO_ACCEPT_MB = "500"
    if ($NoSend) { $env:CLIPSHARE_NO_SEND = "1" } else { Remove-Item Env:CLIPSHARE_NO_SEND -ErrorAction SilentlyContinue }
    $p = Start-Process -FilePath $Bin -ArgumentList "--headless" -RedirectStandardOutput $log `
        -RedirectStandardError "$log.err" -NoNewWindow -PassThru
    $script:procs += $p
    return $p
}

try {
    Write-Host "二进制  $Bin"
    Write-Host "工作区  $work"
    Write-Host ""

    Start-Peer "接收端" $B (Join-Path $work "b.log") -NoSend | Out-Null
    Start-Sleep -Seconds 1
    Start-Peer "发送端" $A (Join-Path $work "a.log") | Out-Null

    $aLog = Join-Path $work "a.log"
    $bLog = Join-Path $work "b.log"

    # ---------- 1. 发现与配对 ----------
    if (Wait-Log $aLog "当前在线 1" 20) {
        Pass "发现：发送端看到 1 台设备"
    } else {
        Fail "发现：20 秒内没看到对端"
        Get-Content $aLog -ErrorAction SilentlyContinue | Select-Object -Last 20
        exit 1
    }

    # ---------- 2. 文本 ----------
    $text = "smoke-text-$([guid]::NewGuid().ToString('N').Substring(0,8))"
    $env:CLIPSHARE_HOLD_SEC = "25"
    $setter = Start-Process -FilePath $Bin -ArgumentList "--set-text", $text -NoNewWindow -PassThru
    $script:procs += $setter

    $deadline = (Get-Date).AddSeconds(20)
    $gotText = $false
    while ((Get-Date) -lt $deadline) {
        $dump = (& $Bin --dump 2>&1 | Out-String)
        if ($dump.Contains($text)) { $gotText = $true; break }
        Start-Sleep -Seconds 1
    }
    if ($gotText) {
        Pass "文本：接收端剪贴板内容一致"
    } else {
        Fail "文本：接收端没拿到「$text」"
        & $Bin --dump
    }

    # ---------- 3. 文件 ----------
    $bytes = New-Object byte[] 3000000
    (New-Object Random).NextBytes($bytes)
    [IO.File]::WriteAllBytes((Join-Path $SRC "big.bin"), $bytes)
    Set-Content -Path (Join-Path $SRC "sub\note.txt") -Value "nested" -NoNewline

    $want = (Get-FileHash (Join-Path $SRC "big.bin") -Algorithm SHA256).Hash

    $env:CLIPSHARE_HOLD_SEC = "40"
    $files = Start-Process -FilePath $Bin -ArgumentList "--set-files", $SRC -NoNewWindow -PassThru
    $script:procs += $files

    if (Wait-Log $bLog "已复制到剪贴板" 60) {
        $recv = Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -Filter "big.bin" -File | Select-Object -First 1
        if ($recv) {
            $got = (Get-FileHash $recv.FullName -Algorithm SHA256).Hash
            if ($got -eq $want) { Pass "文件：big.bin 3 MB sha256 一致" }
            else { Fail "文件：big.bin 校验不符`n  期望 $want`n  实际 $got" }
        } else {
            Fail "文件：收件箱里找不到 big.bin"
        }
        $n = (Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -File |
              Where-Object { $_.Name -ne ".clipshare-used" }).Count
        if ($n -ge 2) { Pass "文件：收到 $n 个文件（含子目录）" } else { Fail "文件：只收到 $n 个" }
        if (Get-ChildItem -Path (Join-Path $B "inbox") -Recurse -Filter "note.txt" -File) {
            Pass "文件：子目录结构保留"
        } else {
            Fail "文件：子目录里的 note.txt 丢了"
        }
    } else {
        Fail "文件：60 秒内没传完"
        Get-Content $bLog -ErrorAction SilentlyContinue | Select-Object -Last 20
    }

    # ---------- 4. 缓存 ----------
    $gc = (& $Bin --gc --dry 2>&1 | Out-String)
    if ($gc.Contains("收件箱")) { Pass "缓存：--gc --dry 正常" } else { Fail "缓存：--gc 输出异常"; Write-Host $gc }
} finally {
    foreach ($p in $script:procs) {
        if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    Remove-Item Env:CLIPSHARE_HOLD_SEC -ErrorAction SilentlyContinue
    if ($env:KEEP -ne "1") { Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue }
    else { Write-Host "临时目录保留在 $work" }
}

Write-Host ""
if ($script:failed -eq 0) { Write-Host "全部通过"; exit 0 } else { Write-Host "有失败项"; exit 1 }
