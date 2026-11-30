#!/usr/bin/env python3
"""生成 Tauri 需要的图标，不依赖 Pillow。

- icons/icon.png : 应用图标（彩色，圆角方块 + 剪贴板）
- icons/tray.png : 托盘图标（纯黑 + alpha，macOS 走 template 模式自动适配深浅色）

用法: python3 tools/gen_icons.py
"""
import os
import struct
import zlib

OUT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "icons")


def png_bytes(w, h, rgba):
    raw = b"".join(b"\x00" + bytes(rgba[y * w * 4 : (y + 1) * w * 4]) for y in range(h))

    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 9))
    png += chunk(b"IEND", b"")
    return png


def write_png(path, w, h, rgba):
    with open(path, "wb") as f:
        f.write(png_bytes(w, h, rgba))


def write_ico(path, sizes):
    """Windows 图标。每个尺寸直接塞 PNG（Vista 起支持），省掉 BMP 那套调色板。

    tauri-build 在 Windows 上会把 icons/icon.ico 编进 exe 资源，
    缺这个文件 `cargo build` 直接失败。
    """
    blobs = [(s, png_bytes(s, s, make_icon(s))) for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(blobs))
    offset = 6 + 16 * len(blobs)
    entries = b""
    data = b""
    for size, blob in blobs:
        dim = 0 if size >= 256 else size  # 256 在 ICO 里记作 0
        entries += struct.pack(
            "<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), offset
        )
        offset += len(blob)
        data += blob
    with open(path, "wb") as f:
        f.write(header + entries + data)



def round_rect(x, y, cx, cy, hw, hh, r):
    """点到圆角矩形的内部判定（像素中心采样）。"""
    dx = abs(x - cx) - (hw - r)
    dy = abs(y - cy) - (hh - r)
    if dx <= 0 and dy <= 0:
        return True
    dx = max(dx, 0.0)
    dy = max(dy, 0.0)
    return dx * dx + dy * dy <= r * r


def make_icon(size, mono=False):
    """剪贴板图形：外框 + 顶部夹子 + 内页横线。"""
    s = float(size)
    ss = 3  # 每像素 3x3 超采样做抗锯齿
    px = bytearray(size * size * 4)

    # 几何（相对尺寸）
    body_w, body_h = 0.295 * s, 0.35 * s
    body_cx, body_cy = 0.5 * s, 0.555 * s
    body_r = 0.07 * s
    clip_w, clip_h = 0.105 * s, 0.05 * s
    clip_cy = 0.222 * s

    lines = []
    for i, frac in enumerate((0.43, 0.56, 0.69)):
        w = 0.155 * s if i < 2 else 0.09 * s
        lines.append((0.5 * s, frac * s, w, 0.022 * s))

    for y in range(size):
        for x in range(size):
            bg_hit = 0
            ink_hit = 0
            line_hit = 0
            for sy in range(ss):
                for sx in range(ss):
                    fx = x + (sx + 0.5) / ss
                    fy = y + (sy + 0.5) / ss
                    if not mono:
                        inside_bg = round_rect(
                            fx, fy, s / 2, s / 2, s / 2 - 0.004 * s, s / 2 - 0.004 * s, 0.225 * s
                        )
                        bg_hit += 1 if inside_bg else 0
                    # 内页横线优先判定（它在底板内部），再判底板，最后判夹子
                    in_line = False
                    if round_rect(fx, fy, body_cx, body_cy, body_w, body_h, body_r):
                        ink_hit += 1
                        for (lx, ly, lw, lh) in lines:
                            if round_rect(fx, fy, lx, ly, lw, lh, lh):
                                in_line = True
                                break
                    elif round_rect(fx, fy, body_cx, clip_cy, clip_w, clip_h, 0.03 * s):
                        ink_hit += 1
                    if in_line:
                        line_hit += 1

            n = float(ss * ss)
            alpha_bg = bg_hit / n
            alpha_ink = ink_hit / n
            alpha_line = min(line_hit / n, alpha_ink)

            o = (y * size + x) * 4
            if mono:
                # 托盘：整体剪影，挖空部分透明
                a = max(alpha_ink - alpha_line * 0.999, 0.0)
                px[o : o + 4] = bytes((0, 0, 0, int(round(a * 255))))
            else:
                # 底色（蓝）— 顶部略亮，做个极简渐变
                t = y / max(s - 1, 1)
                r = int(37 + (56 - 37) * t)
                g = int(99 + (130 - 99) * t)
                b = int(235 + (246 - 235) * t)
                # 剪贴板（白）
                wr, wg, wb = 255, 255, 255
                # 内页线条（浅蓝灰）
                lr, lg, lb = 148, 163, 184

                # 合成：底色 -> 白色底板 -> 线条
                a_out = alpha_bg + alpha_ink * (1 - alpha_bg)
                if alpha_line > 0:
                    cr = lr * alpha_line + wr * (1 - alpha_line)
                    cg = lg * alpha_line + wg * (1 - alpha_line)
                    cb = lb * alpha_line + wb * (1 - alpha_line)
                else:
                    cr, cg, cb = wr, wg, wb

                denom = a_out if a_out > 1e-6 else 1.0
                out_r = (cr * alpha_ink + r * alpha_bg * (1 - alpha_ink)) / denom
                out_g = (cg * alpha_ink + g * alpha_bg * (1 - alpha_ink)) / denom
                out_b = (cb * alpha_ink + b * alpha_bg * (1 - alpha_ink)) / denom
                px[o : o + 4] = bytes(
                    (
                        max(0, min(255, int(round(out_r)))),
                        max(0, min(255, int(round(out_g)))),
                        max(0, min(255, int(round(out_b)))),
                        max(0, min(255, int(round(a_out * 255)))),
                    )
                )
    return px


def main():
    os.makedirs(os.path.join(OUT, "png"), exist_ok=True)
    targets = {
        "icon.png": (512, False),
        "32x32.png": (32, False),
        "128x128.png": (128, False),
        "128x128@2x.png": (256, False),
        "tray.png": (64, True),
    }
    for name, (size, mono) in targets.items():
        write_png(os.path.join(OUT, name), size, size, make_icon(size, mono))
        # Windows 托盘要彩色小图，Linux 亦然；单独再出一份
        print("wrote", os.path.join(OUT, name))

    write_ico(os.path.join(OUT, "icon.ico"), [16, 24, 32, 48, 64, 128, 256])
    print("wrote", os.path.join(OUT, "icon.ico"))


if __name__ == "__main__":
    main()
