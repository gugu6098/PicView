# 连续抓取窗口启动过程中的画面，统计"空白帧"（客户区只有背景色）数量
import ctypes, subprocess, sys, time
from ctypes import wintypes

u = ctypes.windll.user32
g = ctypes.windll.gdi32
u.SetProcessDPIAware()

EXE = sys.argv[1]
IMG = sys.argv[2]
DARK_BG = (30, 32, 32)  # 0x1e1e20 -> B,G,R

class BITMAPINFOHEADER(ctypes.Structure):
    _fields_ = [("biSize", wintypes.DWORD), ("biWidth", wintypes.LONG), ("biHeight", wintypes.LONG),
                ("biPlanes", wintypes.WORD), ("biBitCount", wintypes.WORD), ("biCompression", wintypes.DWORD),
                ("biSizeImage", wintypes.DWORD), ("biXPelsPerMeter", wintypes.LONG),
                ("biYPelsPerMeter", wintypes.LONG), ("biClrUsed", wintypes.DWORD), ("biClrImportant", wintypes.DWORD)]

class BITMAPINFO(ctypes.Structure):
    _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wintypes.DWORD * 3)]

def find_hwnd(name):
    h = u.FindWindowW(None, name)
    return h or 0

def grab(hwnd):
    r = wintypes.RECT()
    u.GetClientRect(hwnd, ctypes.byref(r))
    w, h = r.right, r.bottom
    if w <= 0 or h <= 0:
        return None
    sdc = u.GetDC(hwnd)
    mdc = g.CreateCompatibleDC(sdc)
    bmp = g.CreateCompatibleBitmap(sdc, w, h)
    g.SelectObject(mdc, bmp)
    u.PrintWindow(hwnd, mdc, 3)  # PW_CLIENTONLY|PW_RENDERFULLCONTENT
    bi = BITMAPINFO()
    bi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
    bi.bmiHeader.biWidth = w
    bi.bmiHeader.biHeight = -h
    bi.bmiHeader.biPlanes = 1
    bi.bmiHeader.biBitCount = 32
    buf = ctypes.create_string_buffer(w * h * 4)
    g.GetDIBits(mdc, bmp, 0, h, buf, ctypes.byref(bi), 0)
    g.DeleteObject(bmp)
    g.DeleteDC(mdc)
    u.ReleaseDC(hwnd, sdc)
    return (w, h, buf.raw)

def img_pixels(data, w, h):
    # 中部区域（避开顶栏/状态栏/胶片条），数非背景像素比例
    top, bot = int(h * 0.15), int(h * 0.8)
    step = 3
    tot = hit = 0
    for y in range(top, bot, step):
        row = y * w * 4
        for x in range(int(w * 0.15), int(w * 0.85), step):
            i = row + x * 4
            b, g_, r = data[i], data[i + 1], data[i + 2]
            tot += 1
            if abs(b - DARK_BG[0]) + abs(g_ - DARK_BG[1]) + abs(r - DARK_BG[2]) > 24:
                hit += 1
    return hit / max(tot, 1)

proc = subprocess.Popen([EXE, IMG])
frames = []
t0 = time.time()
hwnd = 0
while time.time() - t0 < 3.0:
    if not hwnd:
        hwnd = find_hwnd("img1.jpg \u2014 PicView") or find_hwnd("PicView")
    if hwnd:
        res = grab(hwnd)
        if res:
            w, h, data = res
            frames.append((round((time.time() - t0) * 1000), img_pixels(data, w, h)))
    time.sleep(0.012)
proc.wait(timeout=10) if False else None
try:
    subprocess.run(["taskkill", "/F", "/IM", "PicView.exe"], capture_output=True)
except Exception:
    pass

blank = [f for f in frames if f[1] < 0.35]
print("frames:", len(frames), " blank-ish:", len(blank))
for ms, ratio in frames[:40]:
    print(f"{ms:5d}ms  img={ratio:.2f}{'   <-- 空白' if ratio < 0.35 else ''}")
