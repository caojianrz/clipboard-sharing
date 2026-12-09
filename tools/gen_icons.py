#!/usr/bin/env python3
"""从一张母版图生成全部图标，纯 Python（不依赖 Pillow / numpy）。

母版：icons/source/app-icon.png（由「蓝色剪贴板同步图标.webp」转出，1254²）

产物
----
- icons/icon.png、32x32.png、128x128.png、128x128@2x.png、icon.icns、icon.ico
        应用图标。母版里主体顶到了画布 94%，而 macOS 官方网格是 1024 画布、
        824 主体（四周各留 100）——顶满会在 Dock 里比邻居大一圈。所以这里把
        主体裁出来重排到 80.5%，顺便把母版的白底换成透明（母版是 RGB，没有 alpha）。
- icons/tray.png       macOS 菜单栏模板图：纯黑 + alpha，系统按深浅色自动反色。
                       菜单栏只有 22pt，插画缩下去就是一团，所以按母版的构成重画：
                       剪贴板轮廓 + 夹子 + 两个反向箭头（母版里那对同步箭头）
- icons/tray-color.png Windows / Linux 托盘：同一套形状上色（蓝底 + 白色板面、箭头镂空）。
                       黑色剪影在 Ubuntu 默认的深色顶栏上直接隐形，而 Linux 没有
                       macOS 的 template 反色机制；整张插画缩到 16~24px 又看不清，
                       所以是「蓝色牌子 + 白色线稿」而不是直接缩母版
- ui/icon.png          主界面左上角那个 34px 的 logo（前端 static 资源，得单独放一份）

用法: python3 tools/gen_icons.py
"""
import os
import shutil
import struct
import subprocess
import zlib
from array import array

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "icons")
UI = os.path.join(ROOT, "ui")
SOURCE = os.path.join(OUT, "source", "app-icon.png")

# macOS 官方图标网格：1024 画布里主体占 824，四周各 100
MASTER = 1024
PAD = 100.0 / MASTER
BODY = MASTER - 2 * 100

# 母版主体的圆角形状。实测母版轮廓在 y 归一化后与 n≈4.6 的超椭圆吻合
# （n=4.6 时 y=0.949 处半宽预测 0.716，实测 0.714），所以蒙版按同一形状走。
N_SQUIRCLE = 4.6
MASK_INSET = 1.6  # 往内收一点，确保母版边缘混进白底的那圈像素被切掉


# ---------------------------------------------------------------- 几何


def sd_superellipse(x, y, cx, cy, hw, hh, n):
    """超椭圆 |x/hw|^n + |y/hh|^n = 1 的有符号距离（靠近边界时足够准）。"""
    ax = abs(x - cx) / hw
    ay = abs(y - cy) / hh
    s = ax**n + ay**n
    if s <= 0.0:
        return -min(hw, hh)
    f = s ** (1.0 / n)
    gx = 0.0 if ax == 0.0 else f ** (1 - n) * ax ** (n - 1) / hw
    gy = 0.0 if ay == 0.0 else f ** (1 - n) * ay ** (n - 1) / hh
    g = (gx * gx + gy * gy) ** 0.5
    if g < 1e-9:
        return -min(hw, hh)
    return (f - 1.0) / g


def sd_round_rect(x, y, cx, cy, hw, hh, r):
    qx = abs(x - cx) - (hw - r)
    qy = abs(y - cy) - (hh - r)
    ox = max(qx, 0.0)
    oy = max(qy, 0.0)
    return (ox * ox + oy * oy) ** 0.5 + min(max(qx, qy), 0.0) - r


def sd_capsule(x, y, x0, y0, x1, y1, r):
    px, py = x - x0, y - y0
    bx, by = x1 - x0, y1 - y0
    bb = bx * bx + by * by
    t = 0.0 if bb <= 1e-12 else max(0.0, min(1.0, (px * bx + py * by) / bb))
    dx, dy = px - bx * t, py - by * t
    return (dx * dx + dy * dy) ** 0.5 - r


def sd_triangle(x, y, pts):
    """凸三角形内部为负（三条边半平面的最大值）。pts 按顺时针给（y 轴向下）。"""
    m = -1e9
    n = len(pts)
    for i in range(n):
        x0, y0 = pts[i]
        x1, y1 = pts[(i + 1) % n]
        ex, ey = x1 - x0, y1 - y0
        L = (ex * ex + ey * ey) ** 0.5 or 1.0
        nx, ny = -ey / L, ex / L
        m = max(m, nx * (x - x0) + ny * (y - y0))
    return m


def sd_arrow(x, y, x0, x1, yc, thick, head_len, head_w, dir=1):
    """横向箭头：杆是胶囊，头是三角。dir=1 指右，-1 指左。"""
    tip, base = (x1, x1 - head_len) if dir > 0 else (x0, x0 + head_len)
    shaft = sd_capsule(x, y, x0 if dir > 0 else base, yc,
                       base if dir > 0 else x1, yc, thick * 0.5)
    pts = [(tip, yc), (base, yc - head_w * 0.5), (base, yc + head_w * 0.5)]
    if dir < 0:
        pts = [(tip, yc), (base, yc + head_w * 0.5), (base, yc - head_w * 0.5)]
    return min(shaft, sd_triangle(x, y, pts))


# ---------------------------------------------------------------- 画布


class Canvas:
    """浮点 RGBA 画布（直通 alpha）。用 array('f')，1024² 只占十几 MB。"""

    def __init__(self, w, h):
        self.w = w
        self.h = h
        self.px = array("f", bytes(w * h * 4 * 4))

    def _bounds(self, bbox):
        w, h = self.w, self.h
        x0, y0, x1, y1 = bbox if bbox else (0, 0, w, h)
        return (max(0, int(x0)), max(0, int(y0)),
                min(w, int(x1) + 1), min(h, int(y1) + 1))

    def coverage(self, sd, bbox=None):
        """把 SDF 转成覆盖率（0.5-d 的线性近似，1px 宽的过渡带）。"""
        w = self.w
        m = array("f", bytes(w * self.h * 4))
        x0, y0, x1, y1 = self._bounds(bbox)
        for y in range(y0, y1):
            fy = y + 0.5
            row = y * w
            for x in range(x0, x1):
                cov = 0.5 - sd(x + 0.5, fy)
                if cov > 0.0:
                    m[row + x] = 1.0 if cov > 1.0 else cov
        return m

    def fill(self, sd, color, alpha=1.0, bbox=None, clip=None):
        w = self.w
        x0, y0, x1, y1 = self._bounds(bbox)
        fn = callable(color)
        px = self.px
        for y in range(y0, y1):
            fy = y + 0.5
            row = y * w
            for x in range(x0, x1):
                cov = 0.5 - sd(x + 0.5, fy)
                if cov <= 0.0:
                    continue
                if cov > 1.0:
                    cov = 1.0
                if clip is not None:
                    c2 = clip(x + 0.5, fy)
                    if c2 <= 0.0:
                        continue
                    cov *= c2
                a = cov * alpha
                if a <= 0.0009:
                    continue
                r, g, b = color(x + 0.5, fy) if fn else color
                o = (row + x) * 4
                da = px[o + 3]
                oa = a + da * (1.0 - a)
                if oa <= 1e-6:
                    continue
                px[o] = (r * a + px[o] * da * (1.0 - a)) / oa
                px[o + 1] = (g * a + px[o + 1] * da * (1.0 - a)) / oa
                px[o + 2] = (b * a + px[o + 2] * da * (1.0 - a)) / oa
                px[o + 3] = oa

    def fill_mask(self, m, color, alpha=1.0):
        px = self.px
        for i in range(self.w * self.h):
            a = m[i] * alpha
            if a <= 0.0009:
                continue
            o = i * 4
            da = px[o + 3]
            oa = a + da * (1.0 - a)
            if oa <= 1e-6:
                continue
            px[o] = (color[0] * a + px[o] * da * (1.0 - a)) / oa
            px[o + 1] = (color[1] * a + px[o + 1] * da * (1.0 - a)) / oa
            px[o + 2] = (color[2] * a + px[o + 2] * da * (1.0 - a)) / oa
            px[o + 3] = oa

    def rgba_bytes(self):
        out = bytearray(self.w * self.h * 4)
        for i in range(self.w * self.h):
            o = i * 4
            a = self.px[o + 3]
            out[o] = int(round(max(0.0, min(1.0, self.px[o])) * 255))
            out[o + 1] = int(round(max(0.0, min(1.0, self.px[o + 1])) * 255))
            out[o + 2] = int(round(max(0.0, min(1.0, self.px[o + 2])) * 255))
            out[o + 3] = int(round(max(0.0, min(1.0, a)) * 255))
        return out


def box_blur(mask, w, h, radius):
    """可分离的三次盒式模糊，近似高斯且 O(n)。"""
    if radius < 1:
        return mask
    tmp = array("f", bytes(w * h * 4))
    out = array("f", bytes(w * h * 4))
    r = int(radius)
    norm = 1.0 / (2 * r + 1)
    for y in range(h):
        row = y * w
        acc = 0.0
        for x in range(-r, r + 1):
            acc += mask[row + (0 if x < 0 else (w - 1 if x >= w else x))]
        for x in range(w):
            tmp[row + x] = acc * norm
            xb = x + r + 1
            xb = w - 1 if xb >= w else xb
            xa = x - r
            xa = 0 if xa < 0 else xa
            acc += mask[row + xb] - mask[row + xa]
    for x in range(w):
        acc = 0.0
        for y in range(-r, r + 1):
            acc += tmp[(0 if y < 0 else (h - 1 if y >= h else y)) * w + x]
        for y in range(h):
            out[y * w + x] = acc * norm
            yb = y + r + 1
            yb = h - 1 if yb >= h else yb
            ya = y - r
            ya = 0 if ya < 0 else ya
            acc += tmp[yb * w + x] - tmp[ya * w + x]
    return out


# ---------------------------------------------------------------- 读图 / 缩放


def read_png(path):
    """解 8bit RGB/RGBA 的 PNG，返回 (w, h, ch, bytearray)。

    自己写是因为不想给一个图标脚本拖 Pillow 进来。母版是 sips 转出来的，
    用了 Sub 滤波，所以 5 种滤波器都得实现。
    """
    d = open(path, "rb").read()
    pos, idat, w, h, ct = 8, b"", 0, 0, 6
    while pos < len(d):
        ln = struct.unpack(">I", d[pos:pos + 4])[0]
        tag = d[pos + 4:pos + 8]
        data = d[pos + 8:pos + 8 + ln]
        if tag == b"IHDR":
            w, h, _bd, ct = struct.unpack(">IIBB", data[:10])
        elif tag == b"IDAT":
            idat += data
        pos += 12 + ln
    ch = {0: 1, 2: 3, 4: 2, 6: 4}[ct]
    raw = zlib.decompress(idat)
    stride = w * ch
    px = bytearray(w * h * ch)
    prev = bytearray(stride)
    for y in range(h):
        f = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        if f == 1:
            for i in range(ch, stride):
                line[i] = (line[i] + line[i - ch]) & 255
        elif f == 2:
            for i in range(stride):
                line[i] = (line[i] + prev[i]) & 255
        elif f == 3:
            for i in range(stride):
                a = line[i - ch] if i >= ch else 0
                line[i] = (line[i] + ((a + prev[i]) >> 1)) & 255
        elif f == 4:
            for i in range(stride):
                a = line[i - ch] if i >= ch else 0
                b = prev[i]
                c = prev[i - ch] if i >= ch else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if (pa <= pb and pa <= pc)
                                      else (b if pb <= pc else c))) & 255
        px[y * stride:(y + 1) * stride] = line
        prev = line
    return w, h, ch, px


def _at(pre, ch, c, x, n):
    """把整数前缀和当成连续函数取值（线性插值 = 分段线性信号的面积积分）。"""
    i = int(x)
    if i >= n:
        return pre[n * ch + c]
    f = x - i
    v0, v1 = pre[i * ch + c], pre[(i + 1) * ch + c]
    return v0 + (v1 - v0) * f


def area_resize(src, w, h, ch, ow, oh):
    """面积平均缩放（带小数边权）。

    缩小时用面积平均而不是最近邻/双线性：母版是插画，细线很多，
    双线性在 1024→16 时会把线糊掉一段，面积平均更稳。
    """
    # 横向
    tmp = array("f", bytes(ow * h * ch * 4))
    sx = w / ow
    pre = array("f", bytes((w + 1) * ch * 4))
    for y in range(h):
        row = y * w * ch
        for c in range(ch):
            pre[c] = 0.0
        for i in range(w):
            o = row + i * ch
            p = i * ch
            for c in range(ch):
                pre[p + ch + c] = pre[p + c] + src[o + c]
        for ox in range(ow):
            x0, x1 = ox * sx, (ox + 1) * sx
            span = x1 - x0
            base = (y * ow + ox) * ch
            for c in range(ch):
                tmp[base + c] = (_at(pre, ch, c, x1, w) -
                                 _at(pre, ch, c, x0, w)) / span
    # 纵向（中间结果已是 float，递归调用不了，再写一遍）
    out = array("f", bytes(ow * oh * ch * 4))
    sy = h / oh
    pre = array("f", bytes((h + 1) * ow * ch * 4))
    for c in range(ow * ch):
        pre[c] = 0.0
    for y in range(h):
        o = y * ow * ch
        p = y * ow * ch
        q = (y + 1) * ow * ch
        for i in range(ow * ch):
            pre[q + i] = pre[p + i] + tmp[o + i]
    for oy in range(oh):
        y0, y1 = oy * sy, (oy + 1) * sy
        span = y1 - y0
        base = oy * ow * ch
        for c in range(ow * ch):
            out[base + c] = (_at(pre, ow * ch, c, y1, h) -
                             _at(pre, ow * ch, c, y0, h)) / span
    return out


def crop(px, w, ch, x0, y0, x1, y1):
    """裁矩形，返回 (w', h', px')。"""
    cw, chh = x1 - x0, y1 - y0
    out = bytearray(cw * chh * ch)
    for y in range(chh):
        s = ((y0 + y) * w + x0) * ch
        d = y * cw * ch
        out[d:d + cw * ch] = px[s:s + cw * ch]
    return cw, chh, out


def find_body(w, h, ch, px):
    """母版是「圆角方块 + 白底」，这里找出方块的外接框。

    判定用「有颜色或偏暗」而不是「不是纯白」：母版边缘有两三列是 (247,250,254)
    这种被白底磨过的过渡色，按「不是纯白」会把它们算进来，缩到 16px 就是一圈白边。
    """
    def solid(x, y):
        o = (y * w + x) * ch
        r, g, b = px[o], px[o + 1], px[o + 2]
        hi, lo = max(r, g, b), min(r, g, b)
        return (hi - lo) > 14 or hi < 235

    xs0, ys0, xs1, ys1 = w, h, 0, 0
    for y in range(h):
        for x in range(w):
            if solid(x, y):
                if x < xs0:
                    xs0 = x
                if x > xs1:
                    xs1 = x
                if y < ys0:
                    ys0 = y
                if y > ys1:
                    ys1 = y
    return xs0, ys0, xs1 + 1, ys1 + 1


# ---------------------------------------------------------------- 母版


def build_master():
    """母版 → 1024 画布：主体重排到 824、白底去掉、补一层淡投影。"""
    w, h, ch, px = read_png(SOURCE)
    x0, y0, x1, y1 = find_body(w, h, ch, px)
    cw, chh, body_px = crop(px, w, ch, x0, y0, x1, y1)
    rgb = area_resize(body_px, cw, chh, ch, BODY, BODY)

    cv = Canvas(MASTER, MASTER)
    half = BODY / 2.0
    mask = lambda x, y: sd_superellipse(x, y, MASTER / 2.0, MASTER / 2.0,
                                        half - MASK_INSET, half - MASK_INSET,
                                        N_SQUIRCLE)

    # 淡投影，让图标从背景里浮起来（母版自带的明暗只够内部立体感）
    m = cv.coverage(lambda x, y: mask(x, y - MASTER * 0.010))
    m = box_blur(m, MASTER, MASTER, int(MASTER * 0.014))
    cv.fill_mask(m, (0.02, 0.06, 0.18), 0.30)

    # 贴主体：颜色取母版，alpha 取蒙版
    ox, oy = (MASTER - BODY) // 2, (MASTER - BODY) // 2
    span = int(half * 1.02)
    px_out = cv.px
    for y in range(max(0, oy - 2), min(MASTER, oy + BODY + 2)):
        fy = y + 0.5
        for x in range(ox - 2, ox + BODY + 2):
            fx = x + 0.5
            dx, dy = fx - MASTER / 2.0, fy - MASTER / 2.0
            if abs(dx) > span or abs(dy) > span:
                continue
            a = 0.5 - mask(fx, fy)
            if a <= 0.0:
                continue
            a = 1.0 if a > 1.0 else a
            sx, sy = x - ox, y - oy
            if sx < 0 or sy < 0 or sx >= BODY or sy >= BODY:
                continue
            o = (sy * BODY + sx) * ch
            d = (y * MASTER + x) * 4
            px_out[d] = rgb[o] / 255.0
            px_out[d + 1] = rgb[o + 1] / 255.0
            px_out[d + 2] = rgb[o + 2] / 255.0
            px_out[d + 3] = a
    return cv


def resize_canvas(cv, size):
    """面积平均缩放到 size。先转预乘 alpha，否则透明边缘会渗出一圈白边。"""
    if size == cv.w and size == cv.h:
        return cv
    w, h = cv.w, cv.h
    premul = array("f", bytes(w * h * 4 * 4))
    for i in range(w * h):
        o = i * 4
        a = cv.px[o + 3]
        premul[o] = cv.px[o] * a
        premul[o + 1] = cv.px[o + 1] * a
        premul[o + 2] = cv.px[o + 2] * a
        premul[o + 3] = a
    out = area_resize(premul, w, h, 4, size, size)
    small = Canvas(size, size)
    for i in range(size * size):
        o = i * 4
        a = out[o + 3]
        if a > 1e-6:
            small.px[o] = out[o] / a
            small.px[o + 1] = out[o + 1] / a
            small.px[o + 2] = out[o + 2] / a
        small.px[o + 3] = a
    return small


def crop_canvas(cv, x0, y0, w, h):
    out = Canvas(w, h)
    for y in range(h):
        s = ((y + y0) * cv.w + x0) * 4
        d = y * w * 4
        out.px[d:d + w * 4] = cv.px[s:s + w * 4]
    return out


TRAY_UNIT = 64.0


def tray_geometry(S, solid=False):
    """托盘图的三块形状（剪贴板 / 夹子 / 一对反向箭头），按 64 网格定比例。

    母版那张插画缩到 22px 是一团，这里只留构成：**剪贴板 + 双向箭头**。
    比例是逐个尺寸看过 22 / 44 / 64 之后定的——箭头离边框至少 4px（64 网格），
    头 16 宽（照默认 13 画，22px 下头会缩没、只剩两根横条）。

    `solid=True` 给彩色版用：板面填实、箭头做成镂空。小尺寸下「白块 + 两个
    蓝箭头」比「白线 + 白箭头」清楚得多，16px 都还认得出。
    """
    u = S / TRAY_UNIT
    cx, cy = 32.0 * u, 35.0 * u
    hw, hh, r, stroke = 21.0 * u, 23.0 * u, 5.0 * u, 4.0 * u
    tab_hw, tab_hh, tab_cy = 6.5 * u, 3.0 * u, 10.6 * u
    y_top, y_bot = 26.5 * u, 43.5 * u
    if solid:
        alen, thick, hlen, hwid = 28.0 * u, 7.0 * u, 11.0 * u, 14.0 * u
    else:
        alen, thick, hlen, hwid = 24.0 * u, 5.2 * u, 12.0 * u, 16.0 * u

    def body(x, y):
        if solid:
            # 实心：外轮廓往里收半个描边，给彩色牌子留一圈蓝边
            return sd_round_rect(x, y, cx, cy - u, hw - stroke * 0.4,
                                 hh - stroke * 0.4, max(r - u, 0.6 * u))
        outer = sd_round_rect(x, y, cx, cy, hw, hh, r)
        inner = sd_round_rect(x, y, cx, cy, hw - stroke, hh - stroke,
                              max(r - stroke * 0.6, 0.6 * u))
        return max(outer, -inner)

    def tab(x, y):
        return sd_round_rect(x, y, cx, tab_cy, tab_hw, tab_hh, tab_hh)

    def arrows(x, y):
        return min(
            sd_arrow(x, y, cx - alen * 0.5, cx + alen * 0.5, y_top,
                     thick, hlen, hwid, 1),
            sd_arrow(x, y, cx - alen * 0.5, cx + alen * 0.5, y_bot,
                     thick, hlen, hwid, -1),
        )

    return body, tab, arrows


def draw_tray_mono(S=64):
    """macOS 菜单栏模板图：纯黑 + alpha，系统按深浅色自动反色。

    菜单栏图标是线稿，实心色块在浅色栏上又黑又重，所以画轮廓：外框 + 夹子 +
    两个反向箭头（母版里那对同步箭头，方向也照母版：上右下左）。
    """
    cv = Canvas(S, S)
    ink = (0.0, 0.0, 0.0)
    for sd in tray_geometry(S):
        cv.fill(sd, ink)
    return cv


def draw_tray_color(S=64):
    """Windows / Linux 托盘：蓝色牌子 + 白色剪贴板 + 镂空箭头。

    Ubuntu 顶栏默认深色（#1d1d1d 一带），黑色剪影直接隐形，而 Linux 又没有
    macOS 的 template 反色机制；把整张插画缩到 16~24px 又糊得只剩色块。
    蓝底白板两条需求都满足：深浅任务栏上都立得住，缩小也不散架。
    """
    cv = Canvas(S, S)
    cv.fill(lambda x, y: sd_superellipse(x, y, S * 0.5, S * 0.5,
                                        S * 0.477, S * 0.477, N_SQUIRCLE),
            lambda x, y: (0.05 + 0.10 * (y / S),
                          0.38 + 0.14 * (y / S),
                          0.92))
    body, tab, arrows = tray_geometry(S, solid=True)
    white = (1.0, 1.0, 1.0)
    cv.fill(body, white)
    cv.fill(tab, white)
    cv.fill(arrows, (0.06, 0.40, 0.90))
    return cv


# ---------------------------------------------------------------- 输出


def png_bytes(w, h, rgba):
    raw = b"".join(b"\x00" + bytes(rgba[y * w * 4:(y + 1) * w * 4]) for y in range(h))

    def chunk(tag, data):
        return (struct.pack(">I", len(data)) + tag + data +
                struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF))

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9))
            + chunk(b"IEND", b""))


def write_png(path, canvas):
    with open(path, "wb") as f:
        f.write(png_bytes(canvas.w, canvas.h, canvas.rgba_bytes()))
    print("wrote", os.path.relpath(path, ROOT))


def write_ico(path, master, sizes):
    """Windows 图标。每档直接塞 PNG（Vista 起支持），省掉 BMP 那套调色板。

    tauri-build 在 Windows 上会把 icons/icon.ico 编进 exe 资源，
    缺这个文件 `cargo build` 直接失败。
    """
    blobs = [(s, png_bytes(s, s, resize_canvas(master, s).rgba_bytes()))
             for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(blobs))
    offset = 6 + 16 * len(blobs)
    entries, data = b"", b""
    for size, blob in blobs:
        dim = 0 if size >= 256 else size  # 256 在 ICO 里记作 0
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
        data += blob
    with open(path, "wb") as f:
        f.write(header + entries + data)
    print("wrote", os.path.relpath(path, ROOT))


def write_icns(master):
    """用 iconutil 重建 .icns。只有 macOS 有；没有就跳过，仓库里那份照旧可用。"""
    iconutil = shutil.which("iconutil")
    if not iconutil:
        print("skip icon.icns（没有 iconutil）")
        return
    setdir = os.path.join(OUT, "AppIcon.iconset")
    shutil.rmtree(setdir, ignore_errors=True)
    os.makedirs(setdir)
    for base in (16, 32, 128, 256, 512):
        write_png(os.path.join(setdir, "icon_%dx%d.png" % (base, base)),
                  resize_canvas(master, base))
        write_png(os.path.join(setdir, "icon_%dx%d@2x.png" % (base, base)),
                  resize_canvas(master, base * 2))
    subprocess.run([iconutil, "-c", "icns", setdir, "-o",
                    os.path.join(OUT, "icon.icns")], check=True)
    shutil.rmtree(setdir, ignore_errors=True)
    print("wrote icons/icon.icns")


def main():
    if not os.path.exists(SOURCE):
        raise SystemExit("缺母版：%s（1254² 的 RGB PNG）" % SOURCE)
    os.makedirs(os.path.join(OUT, "png"), exist_ok=True)
    master = build_master()
    write_png(os.path.join(OUT, "icon.png"), resize_canvas(master, 512))
    write_png(os.path.join(OUT, "32x32.png"), resize_canvas(master, 32))
    write_png(os.path.join(OUT, "128x128.png"), resize_canvas(master, 128))
    write_png(os.path.join(OUT, "128x128@2x.png"), resize_canvas(master, 256))
    write_png(os.path.join(OUT, "tray.png"), draw_tray_mono(64))
    write_png(os.path.join(OUT, "tray-color.png"), draw_tray_color(64))
    # 界面里 .logo 是 34px，留到 128 给 3x 屏也不糊
    write_png(os.path.join(UI, "icon.png"), resize_canvas(master, 128))
    write_ico(os.path.join(OUT, "icon.ico"), master, [16, 24, 32, 48, 64, 128, 256])
    write_icns(master)


if __name__ == "__main__":
    main()
