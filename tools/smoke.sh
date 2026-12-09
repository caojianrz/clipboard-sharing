#!/usr/bin/env bash
# 双实例冒烟测试：同一台机器上跑一收一发，验证「发现 → 配对 → 文本 → 文件」整条链路。
#
#   tools/smoke.sh                      # 用 target/debug/clipshare
#   tools/smoke.sh path/to/clipshare    # 用别的二进制（比如 --release 产物）
#   KEEP=1 tools/smoke.sh               # 保留临时目录和日志，失败时排查用
#
# 只依赖 bash 和 coreutils；不需要第二台机器。
# Linux 上必须有可用的 X11/Wayland 会话（CI 里用 xvfb-run 包一层）。
set -u

BIN=${1:-target/debug/clipshare}
if [ ! -x "$BIN" ]; then
    echo "找不到可执行文件：$BIN" >&2
    echo "先编译：cargo build --no-default-features" >&2
    exit 1
fi
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")

WORK=$(mktemp -d "${TMPDIR:-/tmp}/clipshare-smoke.XXXXXX")
A="$WORK/a"   # 发送端
B="$WORK/b"   # 接收端
SRC="$WORK/src"
mkdir -p "$A" "$B" "$SRC"

PIDS=""
cleanup() {
    for p in $PIDS; do kill "$p" 2>/dev/null; done
    wait 2>/dev/null
    if [ "${KEEP:-0}" = "1" ]; then
        echo "临时目录保留在 $WORK"
    else
        rm -rf "$WORK"
    fi
}
trap cleanup EXIT INT TERM

FAILED=0
pass() { printf '  ok    %s\n' "$1"; }
fail() { printf '  FAIL  %s\n' "$1"; FAILED=1; }

# 轮询等待，避免写死 sleep 导致 CI 上偶发失败
wait_for() {
    local desc=$1 limit=$2; shift 2
    local i=0
    while [ "$i" -lt "$limit" ]; do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
        i=$((i + 1))
    done
    echo "  超时（${limit}s）：$desc" >&2
    return 1
}

sha_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

echo "二进制  $BIN"
echo "工作区  $WORK"
echo

# ---------- 1. 配对码：真实流程（不自动配对）----------
# 现在没有局域网自动发现，连接必须有人主动给地址；首次连接还要报出对端屏幕上的 6 位码。
# 这一拍专门验证它：故意先敲错一次，再用正确的码接上。
PAIR_A="$WORK/pair-a"
PAIR_B="$WORK/pair-b"
PAIR_PORT_A=48633
PAIR_PORT_B=48634
mkdir -p "$PAIR_A" "$PAIR_B"
# 每个进程一个 FIFO：两个进程读同一个 FIFO 会抢数据，配对码只会被其中一个读到
mkfifo "$WORK/pair-a.in" "$WORK/pair-b.in"
# 用读写方式占住 FIFO，否则子进程 `< fifo` 会阻塞在 open 上，根本跑不起来
exec 3<>"$WORK/pair-b.in"
exec 4<>"$WORK/pair-a.in"

CLIPSHARE_HOME="$PAIR_B" CLIPSHARE_NAME=接收端 CLIPSHARE_NO_SEND=1 \
CLIPSHARE_PORT=$PAIR_PORT_B "$BIN" --headless <"$WORK/pair-b.in" >"$WORK/pair-b.log" 2>&1 &
PIDS="$PIDS $!"
sleep 2

CLIPSHARE_HOME="$PAIR_A" CLIPSHARE_NAME=发送端 CLIPSHARE_PORT=$PAIR_PORT_A \
CLIPSHARE_PEERS="127.0.0.1:$PAIR_PORT_B" "$BIN" --headless \
    <"$WORK/pair-a.in" >"$WORK/pair-a.log" 2>&1 &
PAIR_A_PID=$!
PIDS="$PIDS $PAIR_A_PID"

CODE=""
i=0
while [ "$i" -lt 20 ]; do
    CODE=$(grep -o "配对码  [0-9]\{6\}" "$WORK/pair-b.log" 2>/dev/null | head -1 | grep -o "[0-9]\{6\}")
    [ -n "$CODE" ] && break
    sleep 1
    i=$((i + 1))
done

if [ -z "$CODE" ]; then
    fail "配对码：5 秒内发起方没收到配对请求"
    echo "----- 接收端日志 -----"; cat "$WORK/pair-b.log"
else
    printf "000000\n" >&4
    sleep 1
    printf "%s\n" "$CODE" >&4
    sleep 1
    printf "y\n" >&3

    if wait_for "配对码校验后连接建立" 15 grep -q "^\[连接\] 接收端" "$WORK/pair-a.log"; then
        pass "配对码：先错一次再输对，连接建立"
    else
        fail "配对码：输入正确的码之后仍然没连上"
        tail -12 "$WORK/pair-a.log"
    fi
    if grep -q "不一致" "$WORK/pair-a.log"; then
        pass "配对码：错码被拒，允许重试"
    else
        fail "配对码：错码没有被识别"
    fi
    if [ -f "$PAIR_A/trusted.json" ]; then
        pass "配对码：信任关系已落盘"
    else
        fail "配对码：连上了却没写 trusted.json"
    fi
fi
exec 3>&-
exec 4>&-

# ---------- 1b. 启动时自动重连（开关）----------
# 用同一份 home 重启：devices.json 记着地址和公钥，trusted.json 记着信任，
# 开关打开就该自己连回去——不用再敲地址，也不用再输一次配对码。
kill "$PAIR_A_PID" 2>/dev/null
wait "$PAIR_A_PID" 2>/dev/null
# 等接收端把那条死连接清掉：同一个设备 id 的第二条连接会被判成重复而直接关掉
sleep 2

CLIPSHARE_HOME="$PAIR_A" CLIPSHARE_NAME=发送端 CLIPSHARE_PORT=$PAIR_PORT_A \
CLIPSHARE_AUTO_RECONNECT=1 "$BIN" --headless </dev/null >"$WORK/pair-a2.log" 2>&1 &
PAIR_A2_PID=$!
PIDS="$PIDS $PAIR_A2_PID"

if wait_for "开关打开时自动连回已配对设备" 20 grep -q "^\[连接\] 接收端" "$WORK/pair-a2.log"; then
    if grep -q "配对码" "$WORK/pair-a2.log"; then
        fail "自动重连：已配对的设备又要求输配对码"
    else
        pass "自动重连：开关打开时启动即连回，不再要配对码"
    fi
else
    fail "自动重连：开关打开了却没有自己连回去"
    echo "----- 配对阶段记下的设备 -----"
    cat "$PAIR_A/devices.json" 2>/dev/null
    echo "----- 重启后的日志 -----"
    tail -15 "$WORK/pair-a2.log"
fi

kill "$PAIR_A2_PID" 2>/dev/null
wait "$PAIR_A2_PID" 2>/dev/null
sleep 1

# 默认关：什么都没有的情况下不许主动往外拨——「连过」不等于「可以随便连」
CLIPSHARE_HOME="$PAIR_A" CLIPSHARE_NAME=发送端 CLIPSHARE_PORT=$PAIR_PORT_A \
    "$BIN" --headless </dev/null >"$WORK/pair-a3.log" 2>&1 &
PIDS="$PIDS $!"
sleep 6
if grep -q "\[连接\]" "$WORK/pair-a3.log"; then
    fail "自动重连：开关关着却主动拨号了"
    cat "$WORK/pair-a3.log"
else
    pass "自动重连：开关默认关闭，不自己拨号"
fi

# ---------- 2. 两个实例按地址互连 ----------
CLIPSHARE_HOME="$B" CLIPSHARE_NAME=接收端 CLIPSHARE_NO_SEND=1 \
CLIPSHARE_PORT=48631 CLIPSHARE_AUTO_PAIR=1 CLIPSHARE_AUTO_ACCEPT_MB=500 \
    "$BIN" --headless >"$WORK/b.log" 2>&1 &
PIDS="$PIDS $!"

sleep 2

CLIPSHARE_HOME="$A" CLIPSHARE_NAME=发送端 CLIPSHARE_PORT=48632 \
CLIPSHARE_PEERS="127.0.0.1:48631" \
CLIPSHARE_AUTO_PAIR=1 CLIPSHARE_AUTO_ACCEPT_MB=500 CLIPSHARE_DEBUG=1 \
    "$BIN" --headless >"$WORK/a.log" 2>&1 &
PIDS="$PIDS $!"

if wait_for "按地址连上对端" 20 grep -q "\[设备\] 当前在线 1" "$WORK/a.log"; then
    pass "连接：填 127.0.0.1:48631 后连上 1 台"
else
    fail "连接：20 秒内没连上，日志 $WORK/a.log"
    echo "----- a.log -----"; cat "$WORK/a.log"
    echo "----- b.log -----"; cat "$WORK/b.log"
    exit 1
fi

# ---------- 2. 文本 ----------
# 注意：同一台机器上两端共用系统剪贴板，去读剪贴板等于读 setter 自己写的内容，
# 什么都证明不了。必须看接收端日志里的「收到」记录。
TEXT="smoke-text-$$-$(date +%s)"
CLIPSHARE_HOLD_SEC=25 "$BIN" --set-text "$TEXT" >"$WORK/set.log" 2>&1 &
PIDS="$PIDS $!"

got_text() { grep -qF "$TEXT" "$WORK/b.log"; }
if wait_for "接收端记下这条文本" 25 got_text; then
    pass "文本：接收端收到并记入历史"
else
    # 变量后面紧跟中文必须加花括号：UTF-8 locale 下 bash 会把「」当成变量名的一部分，
    # 报 TEXT…: unbound variable，把真正的失败原因盖掉
    fail "文本：接收端没收到「${TEXT}」"
    echo "----- 发送端日志 -----"
    tail -12 "$WORK/a.log"
    echo "----- 接收端日志 -----"
    tail -12 "$WORK/b.log"
fi

# ---------- 3. 文件 ----------
head -c 20000 /dev/urandom >"$SRC/小文件.bin"
head -c 3000000 /dev/urandom >"$SRC/big.bin"
mkdir -p "$SRC/子目录" && echo nested >"$SRC/子目录/n.txt"
WANT=$(sha_of "$SRC/big.bin")

CLIPSHARE_HOLD_SEC=40 "$BIN" --set-files "$SRC" >"$WORK/files.log" 2>&1 &
PIDS="$PIDS $!"

# 关键诊断：写完 2 秒后，从发送端的视角回读一次剪贴板。
# 如果这里就没有文件，说明是「写进去的东西别人读不到」（X11 目标类型/owner 进程的问题），
# 而不是引擎没发。
sleep 2
CLIPSHARE_HOME="$A" "$BIN" --dump >"$WORK/files-dump.txt" 2>&1

# 等收件端打出完成信号再校验：目录和文件是边传边建的，
# 只看文件是否存在会拿到半截内容，哈希必然对不上。
done_marker() { grep -q "个文件已复制到剪贴板" "$WORK/b.log"; }
if wait_for "文件传输完成" 60 done_marker; then
    GOT=$(sha_of "$(find "$B/inbox" -name big.bin -type f | head -1)")
    if [ "$WANT" = "$GOT" ]; then
        pass "文件：big.bin 3 MB sha256 一致"
    else
        fail "文件：big.bin 校验不符"
        echo "  期望 $WANT"
        echo "  实际 $GOT"
    fi
    N=$(find "$B/inbox" -type f ! -name '.clipshare-used' | wc -l | tr -d ' ')
    if [ "$N" -ge 3 ]; then
        pass "文件：收到 $N 个文件（含子目录）"
    else
        fail "文件：只收到 $N 个，期望 3 个"
        find "$B/inbox" -type f
    fi
    if find "$B/inbox" -name "n.txt" -type f | grep -q .; then
        pass "文件：子目录结构保留"
    else
        fail "文件：子目录里的 n.txt 丢了"
    fi
else
    fail "文件：60 秒内没传完"
    echo "----- 发送端写入 2 秒后的剪贴板（应为 Files 列表）-----"
    cat "$WORK/files-dump.txt"
    echo "----- 发送端日志 -----"
    tail -15 "$WORK/a.log"
    echo "----- 接收端日志 -----"
    tail -15 "$WORK/b.log"
fi

# ---------- 4. 缓存行 ----------
CLIPSHARE_HOME="$B" "$BIN" --gc --dry >"$WORK/gc.log" 2>&1
if grep -q "收件箱" "$WORK/gc.log"; then
    pass "缓存：--gc --dry 正常（$(grep '清理前' "$WORK/gc.log" | tr -s ' ')）"
else
    fail "缓存：--gc 输出异常"
    cat "$WORK/gc.log"
fi

# ---------- 3b. 反向连接：被拨方也得记下「拨得回去」的地址 ----------
# 现场：A 和 B 想要同一个固定端口（同一台机器上开两个实例就是这样），后来者
# 只能退到随机端口。它拨通 B 之后，B 面板上的「连接」必须能拨回来——靠 Hello
# 里带的监听端口。以前被拨方只记到空地址，于是只能单向连。
RA="$WORK/rev-a"; RB="$WORK/rev-b"; mkdir -p "$RA" "$RB"
CLIPSHARE_HOME="$RB" CLIPSHARE_NAME=接收端 CLIPSHARE_NO_SEND=1 CLIPSHARE_PORT=48641 \
CLIPSHARE_AUTO_PAIR=1 "$BIN" --headless </dev/null >"$WORK/rev-b1.log" 2>&1 &
REV_B_PID=$!; PIDS="$PIDS $REV_B_PID"
sleep 2
CLIPSHARE_HOME="$RA" CLIPSHARE_NAME=发送端 CLIPSHARE_NO_SEND=1 CLIPSHARE_PORT=48641 \
CLIPSHARE_AUTO_PAIR=1 CLIPSHARE_PEERS="127.0.0.1:48641" \
    "$BIN" --headless </dev/null >"$WORK/rev-a.log" 2>&1 &
PIDS="$PIDS $!"

if wait_for "A 端口被占后退到随机端口也能连上" 20 grep -q "^\[连接\] 接收端" "$WORK/rev-a.log"; then
    pass "反向连接：占不到固定端口的一方仍能拨通"
else
    fail "反向连接：退到随机端口后连不上"
    tail -12 "$WORK/rev-a.log"
fi

REV_ADDR=$(grep -o '"addr": "[^"]*"' "$RB/devices.json" 2>/dev/null | head -1 \
    | sed 's/.*: "//; s/"$//')
case "$REV_ADDR" in
    *:[0-9]*) pass "反向连接：被拨方记下可拨地址 $REV_ADDR" ;;
    *)        fail "反向连接：被拨方没记下可拨地址（${REV_ADDR}）" ;;
esac

# 用 B 记下的地址反过来拨 A：这就是用户点「连接」走的那条路
kill "$REV_B_PID" 2>/dev/null
wait "$REV_B_PID" 2>/dev/null
sleep 1
if [ -n "$REV_ADDR" ]; then
    CLIPSHARE_HOME="$RB" CLIPSHARE_NAME=接收端 CLIPSHARE_NO_SEND=1 CLIPSHARE_PORT=48641 \
    CLIPSHARE_PEERS="$REV_ADDR" "$BIN" --headless </dev/null >"$WORK/rev-b2.log" 2>&1 &
    PIDS="$PIDS $!"
    if wait_for "被拨方按记下的地址拨回去" 20 grep -q "^\[连接\] 发送端" "$WORK/rev-b2.log"; then
        pass "反向连接：B 拨回 A 成功"
    else
        fail "反向连接：B 拨回 A 仍失败"
        tail -12 "$WORK/rev-b2.log"
    fi
fi

echo

if [ "$FAILED" = "0" ]; then
    echo "全部通过"
else
    echo "有失败项，加 KEEP=1 重跑可保留日志"
fi
exit "$FAILED"
