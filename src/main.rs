#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(dead_code)]
//! PicView —— 轻量图片 / PDF 查看器（Rust + Win32 GDI）
//!
//! 设计目标：双击即开（<100ms）、常驻内存小、单文件 exe。
//! 不依赖 WebView / GPU / 运行时：界面全部 GDI 自绘，右键菜单用系统原生菜单，
//! 图片解码走 WIC，PDF 走运行时加载的 pdfium.dll。

mod pdf;
mod psd;
mod webp;

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::Xps::{DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, PrintDlgW, OFN_EXPLORER, OFN_FILEMUSTEXIST,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW, PD_NOPAGENUMS, PD_NOSELECTION,
    PD_RETURNDC, PRINTDLGW,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::Ime::{ImmAssociateContext, HIMC};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, TrackMouseEvent, TRACKMOUSEEVENT, TME_LEAVE, VK_CONTROL, VK_SHIFT};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, SHCreateStreamOnFileEx, ShellExecuteW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

use pdf::Pdf;

const EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "avif", "ico", "tif", "tiff", "jxl",
    "pdf", "psd",
];

const WM_APP_TIP: u32 = WM_APP + 1;
const TIMER_SLIDE: usize = 1;
const TIMER_TIP: usize = 2;
const SLIDE_MS: u32 = 3000;

// 菜单命令
const CMD_PREV: usize = 1001;
const CMD_NEXT: usize = 1002;
const CMD_FIT: usize = 1003;
const CMD_ACTUAL: usize = 1004;
const CMD_ZIN: usize = 1005;
const CMD_ZOUT: usize = 1006;
const CMD_RL: usize = 1007;
const CMD_RR: usize = 1008;
const CMD_SLIDE: usize = 1009;
const CMD_FULL: usize = 1010;
const CMD_COPYIMG: usize = 1011;
const CMD_COPYNAME: usize = 1012;
const CMD_THEME: usize = 1013;
const CMD_OPEN: usize = 1014;
const CMD_EXIT: usize = 1015;
const CMD_SAVEPAGE: usize = 1016;
const CMD_FILM: usize = 1018;
const CMD_SAVEAS: usize = 1019;
const CMD_PRINT: usize = 1020;

// 胶片条开关放在原子量里，布局计算不依赖 APP 借用
static SHOW_FILM: AtomicBool = AtomicBool::new(true);

#[derive(Clone)]
pub struct Image {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u8>,
}

#[derive(Default)]
struct App {
    files: Vec<PathBuf>,
    idx: usize,
    img: Option<Image>,
    fit: bool,
    zoom: f32,
    rot: u8,
    pan: (f32, f32),
    dark: bool,
    fullscreen: bool,
    slide: bool,
    tip: Option<String>,
    press: Option<(i32, i32, bool)>,
    note: Option<String>,
    saved_style: isize,
    pdf: Option<Pdf>,
    dir: Option<PathBuf>,
    film_off: i32,
    thumbs: Vec<Option<Image>>,
    /// 0 = 还没生成，1 = 已生成，2 = 放弃（PDF / 解码失败）
    thumb_state: Vec<u8>,
    /// 悬停区：0 无，1 打开，2 主题，3 左箭头，4 右箭头，5+ 胶片项（5+i）
    hover: i32,
    /// 鼠标是否在窗口内（用于悬停箭头/按钮的显隐）
    inside: bool,
}

thread_local! {
    static APP: RefCell<App> = RefCell::new(App { fit: true, zoom: 1.0, dark: false, ..Default::default() });
    /// 双缓冲后台 DC 缓存：(mdc, hbitmap, 宽, 高)。窗口不变大就复用，避免每次重绘重建位图
    static BUF: RefCell<(HDC, HBITMAP, i32, i32)> = RefCell::new((HDC(std::ptr::null_mut()), HBITMAP(std::ptr::null_mut()), 0, 0));
}

/// 取一个整窗大小的后台 DC：所有绘制先落内存，最后一次性贴屏，任何中间过程都不可见
unsafe fn back_dc(hdcs: HDC, w: i32, h: i32) -> HDC {
    let (w, h) = (w.max(1), h.max(1));
    BUF.with(|b| {
        let mut b = b.borrow_mut();
        if !b.0 .0.is_null() && b.2 >= w && b.3 >= h {
            return b.0;
        }
        if !b.1 .0.is_null() {
            let _ = DeleteObject(b.1);
        }
        if !b.0 .0.is_null() {
            let _ = DeleteDC(b.0);
        }
        *b = (HDC(std::ptr::null_mut()), HBITMAP(std::ptr::null_mut()), 0, 0);
        let mdc = CreateCompatibleDC(hdcs);
        let bmp = CreateCompatibleBitmap(hdcs, w, h);
        if bmp.0.is_null() {
            return mdc;
        }
        let _ = SelectObject(mdc, bmp);
        *b = (mdc, bmp, w, h);
        mdc
    })
}

/// 窗口布局（全部为物理像素）
struct Lay {
    tb: i32,
    sb: i32,
    side: i32,
    film: i32,
    cw: i32,
    ch: i32,
    /// DPI 缩放（dpi/96）：逻辑像素 → 物理像素的倍数
    s: f32,
}

unsafe fn lay(hwnd: HWND) -> Lay {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let s = dpi(hwnd);
    let cw = rc.right.max(1);
    let ch = rc.bottom.max(1);
    let film = if SHOW_FILM.load(Ordering::Relaxed) { (FILM_H * s) as i32 } else { 0 };
    let film = if ch < (340.0 * s) as i32 { 0 } else { film };
    Lay { tb: (32.0 * s) as i32, sb: (22.0 * s) as i32, side: 0, film, cw, ch, s }
}

impl Lay {
    fn stage(&self) -> RECT {
        RECT { left: self.side, top: self.tb, right: self.cw, bottom: self.ch - self.sb - self.film }
    }
    fn stage_w(&self) -> i32 {
        (self.cw - self.side).max(1)
    }
    fn stage_h(&self) -> i32 {
        (self.ch - self.sb - self.film - self.tb).max(1)
    }
}

// ---------------- 配色 ----------------

#[derive(Clone, Copy)]
struct Theme {
    bg: u32,
    bar: u32,
    line: u32,
    fg: u32,
    sub: u32,
    accent: u32,
    sel: u32,
    /// 悬停底色（按钮、胶片项）
    hover: u32,
}

fn theme(dark: bool) -> Theme {
    if dark {
        Theme {
            bg: 0x1e1e20,
            bar: 0x27272a,
            line: 0x35353a,
            fg: 0xe8e8ea,
            sub: 0x9a9aa2,
            accent: 0x4c9aff,
            sel: 0x2f3b4a,
            hover: 0x343438,
        }
    } else {
        Theme {
            bg: 0xf6f6f8,
            bar: 0xfcfcfd,
            line: 0xe4e4e9,
            fg: 0x1c1c1e,
            sub: 0x6f6f79,
            accent: 0x1a73e8,
            sel: 0xdbeafe,
            hover: 0xececf1,
        }
    }
}

// ---------------- 小工具 ----------------

unsafe fn fill(hdc: HDC, r: &RECT, color: u32) {
    let br = CreateSolidBrush(COLORREF(color));
    FillRect(hdc, r, br);
    let _ = DeleteObject(br);
}

unsafe fn line(hdc: HDC, x1: i32, y: i32, x2: i32, color: u32) {
    let pen = CreatePen(PS_SOLID, 1, COLORREF(color));
    let old = SelectObject(hdc, pen);
    let _ = MoveToEx(hdc, x1, y, None);
    let _ = LineTo(hdc, x2, y);
    SelectObject(hdc, old);
    let _ = DeleteObject(pen);
}

unsafe fn vline(hdc: HDC, x: i32, y1: i32, y2: i32, color: u32) {
    let pen = CreatePen(PS_SOLID, 1, COLORREF(color));
    let old = SelectObject(hdc, pen);
    let _ = MoveToEx(hdc, x, y1, None);
    let _ = LineTo(hdc, x, y2);
    SelectObject(hdc, old);
    let _ = DeleteObject(pen);
}

/// 两色线性混合，t=0 取 a，t=1 取 b
fn mix(a: u32, b: u32, t: f32) -> u32 {
    let f = |sh: u32| -> u32 {
        let x = ((a >> sh) & 0xff) as f32;
        let y = ((b >> sh) & 0xff) as f32;
        ((x + (y - x) * t).round().clamp(0.0, 255.0) as u32) << sh
    };
    f(16) | f(8) | f(0)
}

/// 圆角实心矩形
unsafe fn round_fill(hdc: HDC, r: &RECT, radius: i32, color: u32) {
    let br = CreateSolidBrush(COLORREF(color));
    let ob = SelectObject(hdc, br);
    let op = SelectObject(hdc, GetStockObject(NULL_PEN));
    let rad = (radius * 2).min((r.right - r.left).min(r.bottom - r.top)).max(2);
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, rad, rad);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    let _ = DeleteObject(br);
}

/// 圆角描边（不填充）
unsafe fn round_stroke(hdc: HDC, r: &RECT, radius: i32, color: u32, width: i32) {
    let pen = CreatePen(PS_SOLID, width, COLORREF(color));
    let ob = SelectObject(hdc, GetStockObject(HOLLOW_BRUSH));
    let op = SelectObject(hdc, pen);
    let rad = (radius * 2).min((r.right - r.left).min(r.bottom - r.top)).max(2);
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, rad, rad);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    let _ = DeleteObject(pen);
}

unsafe fn circle_fill(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32) {
    let br = CreateSolidBrush(COLORREF(color));
    let ob = SelectObject(hdc, br);
    let op = SelectObject(hdc, GetStockObject(NULL_PEN));
    let _ = Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    let _ = DeleteObject(br);
}

/// GDI 字体实际高度 = 传入 px × 该系数。text / text_w / est_w 必须同口径，否则测量永远偏窄
const TEXT_K: f32 = 1.35;

// ---- 胶片条度量（逻辑像素，乘 DPI 缩放）。绘制与 ensure_thumbs 必须同源，改一处即可 ----
/// 胶片条总高
const FILM_H: f32 = 52.0;
/// 单格宽（含左右内边距）
const CELL_W: f32 = 58.0;
/// 格子左右内边距
const PAD_X: f32 = 2.0;
/// 格子上下内边距
const PAD_Y: f32 = 3.0;
/// 缩略图四周再留的空
const THUMB_GAP: f32 = 0.0;

/// 估算一行文字的像素宽（按字符类别，中文按全角算；GDI 量宽偶有偏差时兜底）
fn est_w(s: &str, px: i32, bold: bool) -> i32 {
    let mut w = 0.0f32;
    for c in s.chars() {
        let em = px as f32 * TEXT_K;
        w += if (c as u32) < 0x2E80 { em * 0.60 } else { em * 0.98 };
    }
    if bold {
        w *= 1.04;
    }
    w as i32
}

/// 量一段文字的像素宽（与 text() 同字体口径）
unsafe fn text_w(hdc: HDC, s: &str, px: i32, weight: i32) -> i32 {
    let font = CreateFontW(
        -((px.max(1) as f32 * TEXT_K) as i32),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET.0 as u32,
        OUT_TT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        DEFAULT_PITCH.0 as u32,
        w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(hdc, font);
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    DrawTextW(hdc, &mut buf, &mut rc, DT_SINGLELINE | DT_CALCRECT);
    SelectObject(hdc, old);
    let _ = DeleteObject(font);
    (rc.right - rc.left).max(1)
}

/// 太阳：实心圆 + 8 根短射线
unsafe fn draw_sun(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32) {
    circle_fill(hdc, cx, cy, r, color);
    let pen = CreatePen(PS_SOLID, (r / 3).max(1), COLORREF(color));
    let old = SelectObject(hdc, pen);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::PI / 4.0;
        let r1 = (r as f32 + r as f32 * 0.55) as i32;
        let r2 = (r as f32 + r as f32 * 1.05) as i32;
        let _ = MoveToEx(hdc, cx + (a.cos() * r1 as f32) as i32, cy + (a.sin() * r1 as f32) as i32, None);
        let _ = LineTo(hdc, cx + (a.cos() * r2 as f32) as i32, cy + (a.sin() * r2 as f32) as i32);
    }
    SelectObject(hdc, old);
    let _ = DeleteObject(pen);
}

/// 月牙：实心圆减去一块同底色圆
unsafe fn draw_moon(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32, bg: u32) {
    circle_fill(hdc, cx, cy, r, color);
    circle_fill(hdc, cx + (r as f32 * 0.62) as i32, cy - (r as f32 * 0.42) as i32, (r as f32 * 0.92) as i32, bg);
}

unsafe fn text(hdc: HDC, s: &str, r: &RECT, color: u32, px: i32, weight: i32, align: DRAW_TEXT_FORMAT) {
    let font = CreateFontW(
        -((px as f32 * TEXT_K) as i32), 0, 0, 0, weight, 0, 0, 0,
        DEFAULT_CHARSET.0 as u32,
        OUT_TT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32,
        DEFAULT_PITCH.0 as u32,
        w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(hdc, font);
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(color));
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut rc = *r;
    let mut flags = DT_SINGLELINE | DT_VCENTER | align;
    if (align.0 & DT_PATH_ELLIPSIS.0) == 0 {
        flags |= DT_END_ELLIPSIS;
    }
    DrawTextW(hdc, &mut buf, &mut rc, flags);
    SelectObject(hdc, old);
    let _ = DeleteObject(font);
}

unsafe fn tri(hdc: HDC, x: i32, y: i32, w: i32, h: i32, dir: i32, color: u32) {
    let br = CreateSolidBrush(COLORREF(color));
    let pen = CreatePen(PS_NULL, 0, COLORREF(0));
    let ob = SelectObject(hdc, br);
    let op = SelectObject(hdc, pen);
    let mut pts = if dir < 0 {
        vec![
            POINT { x: x + w, y: y },
            POINT { x: x, y: y + h / 2 },
            POINT { x: x + w, y: y + h },
        ]
    } else {
        vec![
            POINT { x, y: y },
            POINT { x: x + w, y: y + h / 2 },
            POINT { x, y: y + h },
        ]
    };
    let _ = Polygon(hdc, &mut pts);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    let _ = DeleteObject(br);
    let _ = DeleteObject(pen);
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (av, bv): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (mut i, mut j) = (0, 0);
    while i < av.len() && j < bv.len() {
        if av[i].is_ascii_digit() && bv[j].is_ascii_digit() {
            let (mut ni, mut nj) = (0u64, 0u64);
            while i < av.len() && av[i].is_ascii_digit() {
                ni = ni.saturating_mul(10) + (av[i] as u64 - 48);
                i += 1;
            }
            while j < bv.len() && bv[j].is_ascii_digit() {
                nj = nj.saturating_mul(10) + (bv[j] as u64 - 48);
                j += 1;
            }
            match ni.cmp(&nj) {
                Ordering::Equal => continue,
                o => return o,
            }
        } else {
            let o = av[i].to_lowercase().cmp(bv[j].to_lowercase());
            if o != Ordering::Equal {
                return o;
            }
            i += 1;
            j += 1;
        }
    }
    (av.len() - i).cmp(&(bv.len() - j))
}

pub(crate) fn log_line(s: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("picview-rs.log")))
                .unwrap_or_else(|| std::env::temp_dir().join("picview-rs.log")),
        )
    {
        let _ = writeln!(f, "{}", s);
    }
}

fn human_size(n: u64) -> String {
    if n >= 1048576 {
        format!("{:.1} MB", n as f64 / 1048576.0)
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / 1024.0)
    } else {
        format!("{} B", n)
    }
}

unsafe fn dpi(hwnd: HWND) -> f32 {
    let d = GetDpiForWindow(hwnd);
    if d == 0 { 1.0 } else { d as f32 / 96.0 }
}

// ---------------- 图片解码（WIC） ----------------

unsafe fn decode(path: &Path) -> std::result::Result<Image, String> {
    // PSD 走自写解析（WIC 不认 8BPS）
    if is_psd(path) {
        return psd::decode_file(path);
    }
    // WebP 走自带解码器（Win10 WIC 默认缺该组件）
    if is_webp(path) {
        return webp::decode_file(path);
    }
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("COM 初始化失败：{e}"))?;
    let h = HSTRING::from(path.as_os_str());
    let dec = factory
        .CreateDecoderFromFilename(&h, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .map_err(|e| format!("无法打开文件：{e}"))?;
    let frame = dec.GetFrame(0).map_err(|e| format!("读取图像帧失败：{e}"))?;
    let conv = factory.CreateFormatConverter().map_err(|e| format!("格式转换器失败：{e}"))?;
    conv.Initialize(
        &frame,
        &GUID_WICPixelFormat32bppBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )
    .map_err(|e| format!("像素格式转换失败：{e}"))?;
    let (mut w, mut hgt) = (0u32, 0u32);
    conv.GetSize(&mut w, &mut hgt).map_err(|e| format!("取尺寸失败：{e}"))?;
    if w == 0 || hgt == 0 || w > 30000 || hgt > 30000 {
        return Err(format!("尺寸异常：{w}×{hgt}"));
    }
    let stride = w * 4;
    let mut buf = vec![0u8; (stride as usize) * (hgt as usize)];
    conv.CopyPixels(std::ptr::null(), stride, &mut buf)
        .map_err(|e| format!("取像素失败：{e}"))?;
    Ok(Image { w: w as i32, h: hgt as i32, px: buf })
}

/// 盒式平均缩小到 box 内（不放大），供 PSD 无内嵌缩略图时兜底
fn scale_box(src: &Image, box_w: i32, box_h: i32) -> Image {
    let (sw, sh) = (src.w as usize, src.h as usize);
    if sw == 0 || sh == 0 {
        return Image { w: 1, h: 1, px: vec![255; 4] };
    }
    let sc = (box_w as f32 / sw as f32).min(box_h as f32 / sh as f32).min(1.0);
    let tw = ((sw as f32 * sc).round() as usize).max(1);
    let th = ((sh as f32 * sc).round() as usize).max(1);
    if tw == sw && th == sh {
        return Image { w: src.w, h: src.h, px: src.px.clone() };
    }
    let mut out = vec![255u8; tw * th * 4];
    for y in 0..th {
        let y0 = y * sh / th;
        let y1 = (((y + 1) * sh + th - 1) / th).clamp(y0 + 1, sh);
        for x in 0..tw {
            let x0 = x * sw / tw;
            let x1 = (((x + 1) * sw + tw - 1) / tw).clamp(x0 + 1, sw);
            let (mut r, mut g, mut b, mut a, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = (yy * sw + xx) * 4;
                    b += src.px[i] as u32;
                    g += src.px[i + 1] as u32;
                    r += src.px[i + 2] as u32;
                    a += src.px[i + 3] as u32;
                    n += 1;
                }
            }
            let n = n.max(1);
            let o = (y * tw + x) * 4;
            out[o] = (b / n) as u8;
            out[o + 1] = (g / n) as u8;
            out[o + 2] = (r / n) as u8;
            out[o + 3] = (a / n) as u8;
        }
    }
    Image { w: tw as i32, h: th as i32, px: out }
}

/// 生成缩略图（WIC 缩放器在解码阶段就缩，比全解码快得多）
unsafe fn make_thumb(path: &Path, box_w: i32, box_h: i32) -> Option<Image> {
    // PSD 先取内嵌 JPEG 缩略图（大文件毫秒级），没有再全解码缩
    if is_psd(path) {
        if let Some(t) = psd::thumb(path, box_w, box_h) {
            return Some(t);
        }
        let img = psd::decode_file(path).ok()?;
        return Some(scale_box(&img, box_w, box_h));
    }
    // WebP：WIC 解不了，走自带解码再缩
    if is_webp(path) {
        let img = webp::decode_file(path).ok()?;
        return Some(scale_box(&img, box_w, box_h));
    }
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let h = HSTRING::from(path.as_os_str());
    let dec = factory
        .CreateDecoderFromFilename(&h, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
        .ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let (mut w, mut hh) = (0u32, 0u32);
    frame.GetSize(&mut w, &mut hh).ok()?;
    if w == 0 || hh == 0 {
        return None;
    }
    let sc = (box_w as f32 / w as f32).min(box_h as f32 / hh as f32).min(1.0);
    let tw = ((w as f32 * sc).round() as u32).max(1);
    let th = ((hh as f32 * sc).round() as u32).max(1);
    let scaler = factory.CreateBitmapScaler().ok()?;
    scaler.Initialize(&frame, tw, th, WICBitmapInterpolationModeFant).ok()?;
    let conv = factory.CreateFormatConverter().ok()?;
    conv.Initialize(
        &scaler,
        &GUID_WICPixelFormat32bppBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )
    .ok()?;
    let stride = tw * 4;
    let mut buf = vec![0u8; (stride as usize) * (th as usize)];
    conv.CopyPixels(std::ptr::null(), stride, &mut buf).ok()?;
    Some(Image { w: tw as i32, h: th as i32, px: buf })
}

/// 把图片写成 PNG（WIC 编码器，系统自带，不引入第三方库）
unsafe fn save_png(img: &Image, path: &Path) -> std::result::Result<(), String> {
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("COM 初始化失败：{e}"))?;
    let h = HSTRING::from(path.as_os_str());
    // STGM_WRITE(1) | STGM_SHARE_DENY_WRITE(0x20) | STGM_CREATE(0x1000)
    let stream = SHCreateStreamOnFileEx(&h, 0x1021, 0x80, BOOL(1), None)
        .map_err(|e| format!("创建文件失败：{e}"))?;
    let enc = factory
        .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
        .map_err(|e| format!("PNG 编码器不可用：{e}"))?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)
        .map_err(|e| format!("初始化编码器失败：{e}"))?;
    let mut frame_opt: Option<IWICBitmapFrameEncode> = None;
    enc.CreateNewFrame(&mut frame_opt, std::ptr::null_mut())
        .map_err(|e| format!("创建帧失败：{e}"))?;
    let frame = frame_opt.ok_or_else(|| "创建帧失败".to_string())?;
    frame.Initialize(None).map_err(|e| format!("初始化帧失败：{e}"))?;
    frame.SetSize(img.w as u32, img.h as u32).map_err(|e| format!("设置尺寸失败：{e}"))?;
    let mut pf = GUID_WICPixelFormat32bppBGRA;
    frame.SetPixelFormat(&mut pf).map_err(|e| format!("设置像素格式失败：{e}"))?;
    // GDI 位图的 alpha 通道是垃圾值，写 PNG 前统一置 255，否则会整张透明
    let mut buf = img.px.clone();
    let mut i = 3;
    while i < buf.len() {
        buf[i] = 255;
        i += 4;
    }
    frame
        .WritePixels(img.h as u32, (img.w * 4) as u32, &buf)
        .map_err(|e| format!("写入像素失败：{e}"))?;
    frame.Commit().map_err(|e| format!("提交帧失败：{e}"))?;
    enc.Commit().map_err(|e| format!("提交文件失败：{e}"))?;
    Ok(())
}

/// 顺时针旋转 90° 的倍数，返回新图
fn rotate(src: &Image, times: u8) -> Image {
    let t = times % 4;
    if t == 0 {
        return Image { w: src.w, h: src.h, px: src.px.clone() };
    }
    let (sw, sh) = (src.w as usize, src.h as usize);
    let (dw, dh) = if t == 2 { (sw, sh) } else { (sh, sw) };
    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..sh {
        for x in 0..sw {
            let (dx, dy) = match t {
                1 => (sh - 1 - y, x),
                2 => (sw - 1 - x, sh - 1 - y),
                _ => (y, sw - 1 - x),
            };
            let si = (y * sw + x) * 4;
            let di = (dy * dw + dx) * 4;
            out[di..di + 4].copy_from_slice(&src.px[si..si + 4]);
        }
    }
    Image { w: dw as i32, h: dh as i32, px: out }
}

// ---------------- 偏好（注册表，单个 DWORD） ----------------

const REG_KEY: PCWSTR = w!("Software\\PicViewRs");

unsafe fn load_dark() -> bool {
    let mut hk = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, REG_KEY, 0, KEY_READ, &mut hk).is_err() {
        return false;
    }
    let mut v = 0u32;
    let mut cb = size_of::<u32>() as u32;
    let mut ty = REG_DWORD;
    let ok = RegQueryValueExW(hk, w!("dark"), None, Some(&mut ty), Some(&mut v as *mut u32 as *mut u8), Some(&mut cb)).is_ok();
    let _ = RegCloseKey(hk);
    ok && v == 1
}

unsafe fn save_dark(dark: bool) {
    let mut hk = HKEY::default();
    if RegCreateKeyW(HKEY_CURRENT_USER, REG_KEY, &mut hk).is_err() {
        return;
    }
    let v: u32 = if dark { 1 } else { 0 };
    let bytes = v.to_le_bytes();
    let _ = RegSetValueExW(hk, w!("dark"), 0, REG_DWORD, Some(&bytes));
    let _ = RegCloseKey(hk);
}

// ---------------- 目录扫描 / 载入 ----------------

fn is_pdf(p: &Path) -> bool {
    p.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case("pdf")).unwrap_or(false)
}

fn is_psd(p: &Path) -> bool {
    p.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case("psd")).unwrap_or(false)
}

/// WebP 走自带纯 Rust 解码器（Win10 的 WIC 默认缺 WebP 解码器）
fn is_webp(p: &Path) -> bool {
    webp::is_webp(p)
}

fn scan(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if EXTS.contains(&ext.as_str()) {
                if let Some(name) = p.file_name() {
                    v.push((name.to_string_lossy().to_string(), p));
                }
            }
        }
    }
    v.sort_by(|a, b| natural_cmp(&a.0, &b.0));
    v.into_iter().map(|(_, p)| p).collect()
}

unsafe fn set_dir(hwnd: HWND, dir: &Path) {
    let _ = hwnd;
    let files = scan(dir);
    let n = files.len();
    APP.with(|a| {
        let mut app = a.borrow_mut();
        app.files = files;
        app.dir = Some(dir.to_path_buf());
        app.film_off = 0;
        app.thumbs = vec![None; n];
        app.thumb_state = vec![0; n];
    });
    // 不在这里重绘：调用方一定紧接着 load_at，等新图就绪再一次性重绘
}

unsafe fn load_at(hwnd: HWND, idx: usize) {
    let path = APP.with(|a| a.borrow().files.get(idx).cloned());
    let Some(path) = path else { return };
    let l = lay(hwnd);

    // 清状态（同时关掉上一份 PDF）
    APP.with(|a| {
        let mut app = a.borrow_mut();
        app.idx = idx;
        app.rot = 0;
        app.pan = (0.0, 0.0);
        app.fit = true;
        app.note = None;
        app.img = None;
        app.pdf = None;
    });

    if is_pdf(&path) {
        let max_px = ((l.stage_w() as f32 * 1.6) as i32).clamp(1600, 3200);
        match Pdf::open(&path, max_px) {
            Ok(mut p) => {
                // 按「适应窗口后实际显示的宽度」超采样 1.35 倍：够清晰又不吃内存
                let sw = l.stage_w() as f32;
                let sh = l.stage_h() as f32;
                let disp_w = (sh * (p.pt_w / p.pt_h)).min(sw).max(320.0);
                let target = (disp_w * 1.35) as i32;
                match p.render(target) {
                    Ok(img) => {
                        APP.with(|a| {
                            let mut app = a.borrow_mut();
                            app.img = Some(img);
                            app.pdf = Some(p);
                        });
                    }
                    Err(e) => APP.with(|a| a.borrow_mut().note = Some(e)),
                }
            }
            Err(e) => APP.with(|a| a.borrow_mut().note = Some(e)),
        }
    } else {
        let d = decode(&path);
        APP.with(|a| {
            let mut app = a.borrow_mut();
            match d {
                Ok(i) => app.img = Some(i),
                Err(e) => app.note = Some(e),
            }
        });
    }

    // 胶片条滚动到当前项
    let cellw = (66.0 * dpi(hwnd)) as i32;
    let visible = (l.cw - l.side).max(1);
    APP.with(|a| {
        let mut app = a.borrow_mut();
        let x = idx as i32 * cellw;
        if x < app.film_off {
            app.film_off = x;
        } else if x + cellw > app.film_off + visible {
            app.film_off = (x + cellw - visible).max(0);
        }
    });

    let title = format!(
        "{} — PicView",
        path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
    );
    let mut wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_mut_ptr()));
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn open_path(hwnd: HWND, p: &Path) {
    if p.is_dir() {
        set_dir(hwnd, p);
        load_at(hwnd, 0);
    } else if p.is_file() {
        let dir = p.parent().unwrap_or(Path::new(".")).to_path_buf();
        set_dir(hwnd, &dir);
        let idx = APP.with(|a| a.borrow().files.iter().position(|x| x == p).unwrap_or(0));
        log_line(&format!("open file {p:?} idx={idx} n={}", APP.with(|a| a.borrow().files.len())));
        load_at(hwnd, idx);
    }
}

// ---------------- 缩放 / 单步操作 ----------------

fn fit_scale_lay(l: &Lay, img: &Image) -> f32 {
    let cw = l.stage_w() as f32;
    let ch = l.stage_h() as f32;
    let fit = (cw / img.w.max(1) as f32).min(ch / img.h.max(1) as f32);
    // 默认不放大：一个图片像素最多铺一个屏幕物理像素（本程序坐标即物理像素），小图保持原尺寸
    fit.min(1.0)
}

unsafe fn fit_scale(hwnd: HWND, img: &Image) -> f32 {
    fit_scale_lay(&lay(hwnd), img)
}

/// PDF：显示尺寸明显小于当前渲染像素时重渲染一次（放大变清晰，视觉尺寸不变）
unsafe fn sync_pdf(hwnd: HWND, force: bool) {
    let need = APP.with(|a| {
        let app = a.borrow();
        let Some(p) = &app.pdf else { return 0 };
        let Some(img) = &app.img else { return 0 };
        let l = lay(hwnd);
        let cur = img.w as f32;
        let want = if app.fit {
            let fs = fit_scale_lay(&l, img);
            (cur * fs * 1.4).min(p.max_px as f32)
        } else {
            (cur * app.zoom * 1.15).min(p.max_px as f32)
        };
        if force || want > cur * 1.2 {
            want as i32
        } else {
            0
        }
    });
    if need <= 0 {
        return;
    }
    APP.with(|a| {
        let mut app = a.borrow_mut();
        let r = match app.pdf.as_mut() {
            Some(p) => p.render(need).ok(),
            None => None,
        };
        if let Some(img) = r {
            app.img = Some(img);
        }
    });
}

unsafe fn zoom_by(hwnd: HWND, factor: f32) {
    APP.with(|a| {
        let mut app = a.borrow_mut();
        if let Some(img) = &app.img {
            let fs = fit_scale_lay(&lay(hwnd), img);
            let base = if app.fit { fs } else { app.zoom };
            let z = (base * factor).clamp(0.05, 20.0);
            app.zoom = z;
            app.fit = false;
        }
    });
    sync_pdf(hwnd, false);
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn rotate_by(hwnd: HWND, delta: i32) {
    let mut pdf = false;
    APP.with(|a| {
        let mut app = a.borrow_mut();
        pdf = app.pdf.is_some();
        if let Some(img) = &app.img {
            let r = (app.rot as i32 + delta).rem_euclid(4) as u8;
            let t = (r as i32 - app.rot as i32).rem_euclid(4) as u8;
            let mut cur = Image { w: img.w, h: img.h, px: img.px.clone() };
            cur = rotate(&cur, t);
            app.img = Some(cur);
            app.rot = r;
            app.pan = (0.0, 0.0);
            app.fit = true;
        }
    });
    // PDF 旋转后重新渲染一次，避免反复插值发糊
    if pdf {
        let target = APP.with(|a| {
            let app = a.borrow();
            app.pdf.as_ref().map(|p| {
                let l = lay(hwnd);
                (l.stage_w() as f32 * 1.4).min(p.max_px as f32) as i32
            })
        });
        if let Some(t) = target {
            let rotated = APP.with(|a| {
                let mut app = a.borrow_mut();
                let r = match app.pdf.as_mut() {
                    Some(p) => p.render(t).ok(),
                    None => None,
                };
                let rot = app.rot as i32;
                r.map(|img| rotate(&img, (rot % 4) as u8))
            });
            if let Some(img) = rotated {
                APP.with(|a| a.borrow_mut().img = Some(img));
            }
        }
    }
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn goto(hwnd: HWND, delta: i32) {
    // 先尝试 PDF 内翻页
    let pdf_moved = APP.with(|a| {
        let mut app = a.borrow_mut();
        let Some(p) = app.pdf.as_mut() else { return 0 };
        let np = p.page + delta;
        if np >= 0 && np < p.pages {
            p.set_page(np);
            np + 1
        } else {
            0
        }
    });
    if pdf_moved > 0 {
        sync_pdf(hwnd, true);
        let _ = InvalidateRect(hwnd, None, false);
        return;
    }

    let (len, cur) = APP.with(|a| {
        let app = a.borrow();
        (app.files.len(), app.idx)
    });
    if len == 0 {
        return;
    }
    let mut n = cur as i32 + delta;
    if n < 0 {
        n = 0;
    }
    if n as usize >= len {
        n = len as i32 - 1;
    }
    if n as usize != cur {
        load_at(hwnd, n as usize);
    } else {
        tip(hwnd, if delta < 0 { "已经是第一张" } else { "已经是最后一张" });
    }
}

unsafe fn tip(hwnd: HWND, s: &str) {
    APP.with(|a| a.borrow_mut().tip = Some(s.to_string()));
    let _ = SetTimer(hwnd, TIMER_TIP, 1800, None);
    let _ = InvalidateRect(hwnd, None, false);
}

// ---------------- 复制到剪贴板（标准 CF_DIB + CF_BITMAP，右键粘贴可用） ----------------

unsafe fn copy_image(hwnd: HWND) {
    let src = APP.with(|a| {
        let app = a.borrow();
        app.img.as_ref().map(|i| Image { w: i.w, h: i.h, px: i.px.clone() })
    });
    let Some(img) = src else {
        tip(hwnd, "没有可复制的图片");
        return;
    };
    let (w, h) = (img.w, img.h);
    let stride = w * 4;
    let mut dib = vec![0u8; 40 + (stride * h) as usize];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&w.to_le_bytes());
    dib[8..12].copy_from_slice(&h.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(stride * h).to_le_bytes());
    for y in 0..h {
        let srow = (y * stride) as usize;
        let drow = 40 + ((h - 1 - y) * stride) as usize;
        dib[drow..drow + stride as usize].copy_from_slice(&img.px[srow..srow + stride as usize]);
    }

    let mut opened = false;
    for _ in 0..40 {
        if OpenClipboard(hwnd).is_ok() {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !opened {
        tip(hwnd, "复制失败：剪贴板被其他程序占用");
        return;
    }
    let _ = EmptyClipboard();
    // CF_DIB = 8
    if let Ok(hm) = GlobalAlloc(GMEM_MOVEABLE, dib.len()) {
        let p = GlobalLock(hm);
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(dib.as_ptr(), p as *mut u8, dib.len());
            let _ = GlobalUnlock(hm);
            if SetClipboardData(8, HANDLE(hm.0)).is_err() {
                let _ = GlobalFree(hm);
            }
        }
    }
    // CF_BITMAP = 2
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB.0;
    let mut bits: *mut c_void = std::ptr::null_mut();
    if let Ok(hbm) = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(img.px.as_ptr(), bits as *mut u8, img.px.len());
            if SetClipboardData(2, HANDLE(hbm.0)).is_err() {
                let _ = DeleteObject(hbm);
            }
        }
    }
    CloseClipboard();
    tip(hwnd, &format!("已复制图片 {}×{}", w, h));
}

unsafe fn copy_name(hwnd: HWND) {
    let name = APP.with(|a| {
        let app = a.borrow();
        app.files
            .get(app.idx)
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
    });
    let Some(name) = name else { return };
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * 2;
    if OpenClipboard(hwnd).is_err() {
        return;
    }
    let _ = EmptyClipboard();
    if let Ok(hm) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
        let p = GlobalLock(hm);
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p as *mut u8, bytes);
            let _ = GlobalUnlock(hm);
            if SetClipboardData(13, HANDLE(hm.0)).is_err() {
                let _ = GlobalFree(hm);
            }
        }
    }
    CloseClipboard();
    tip(hwnd, &format!("已复制文件名：{}", name));
}

// ---------------- PDF 另存当前页 ----------------

/// 打印当前页：系统打印对话框 → 等比缩放到可打印区、居中输出一页
unsafe fn print_image(hwnd: HWND) {
    let job = APP.with(|a| {
        let app = a.borrow();
        app.img.as_ref().map(|i| (i.w, i.h, i.px.as_ptr() as *const c_void))
    });
    let Some((iw, ih, px)) = job else {
        tip(hwnd, "没有可打印的图片");
        return;
    };
    if iw <= 0 || ih <= 0 {
        return;
    }

    let mut pd = PRINTDLGW {
        lStructSize: size_of::<PRINTDLGW>() as u32,
        hwndOwner: hwnd,
        Flags: PD_RETURNDC | PD_NOSELECTION | PD_NOPAGENUMS,
        ..Default::default()
    };
    if !PrintDlgW(&mut pd).as_bool() {
        log_line("print: canceled");
        return;
    }
    let hdc = pd.hDC;
    if hdc.is_invalid() {
        log_line("print: no dc");
        return;
    }

    let name: Vec<u16> = "PicView 打印\0".encode_utf16().collect();
    let di = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: PCWSTR(name.as_ptr()),
        ..Default::default()
    };

    let mut ok = false;
    let mut started = false;
    if StartDocW(hdc, &di) > 0 {
        started = true;
        let pw = GetDeviceCaps(hdc, HORZRES);
        let ph = GetDeviceCaps(hdc, VERTRES);
        let offx = GetDeviceCaps(hdc, PHYSICALOFFSETX);
        let offy = GetDeviceCaps(hdc, PHYSICALOFFSETY);
        // 留 1/4 英寸余量，避开打印机不可打印边缘
        let mx = (GetDeviceCaps(hdc, LOGPIXELSX) / 4).max(20);
        let my = (GetDeviceCaps(hdc, LOGPIXELSY) / 4).max(20);
        let avail_w = (pw - offx - mx * 2).max(64);
        let avail_h = (ph - offy - my * 2).max(64);
        let sc = (avail_w as f32 / iw as f32).min(avail_h as f32 / ih as f32);
        let dw = ((iw as f32 * sc) as i32).max(1);
        let dh = ((ih as f32 * sc) as i32).max(1);
        let dx = offx + mx + (avail_w - dw) / 2;
        let dy = offy + my + (avail_h - dh) / 2;
        log_line(&format!(
            "print: page={}x{} avail={}x{} img={}x{} -> {}x{} at {},{}",
            pw, ph, avail_w, avail_h, iw, ih, dw, dh, dx, dy
        ));

        if StartPage(hdc) > 0 {
            let mut bi = BITMAPINFO::default();
            bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = iw;
            bi.bmiHeader.biHeight = -ih;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB.0;
            SetStretchBltMode(hdc, HALFTONE);
            let _ = SetBrushOrgEx(hdc, 0, 0, None);
            StretchDIBits(hdc, dx, dy, dw, dh, 0, 0, iw, ih, Some(px), &bi, DIB_RGB_COLORS, SRCCOPY);
            ok = EndPage(hdc) > 0;
        }
        let _ = EndDoc(hdc);
    }
    let _ = DeleteDC(hdc);
    if !pd.hDevMode.is_invalid() {
        let _ = GlobalFree(pd.hDevMode);
    }
    if !pd.hDevNames.is_invalid() {
        let _ = GlobalFree(pd.hDevNames);
    }
    log_line(&format!("print: done ok={ok} started={started}"));
    tip(hwnd, if ok { "已发送到打印机" } else if !started { "已取消打印" } else { "打印失败" });
}

unsafe fn save_page(hwnd: HWND, ask: bool) {
    let (has_pdf, page, src) = APP.with(|a| {
        let app = a.borrow();
        let page = app.pdf.as_ref().map(|p| p.page + 1).unwrap_or(1);
        (app.pdf.is_some(), page, app.files.get(app.idx).cloned())
    });
    if !has_pdf {
        log_line("save_page: not pdf");
        tip(hwnd, "当前文件不是 PDF");
        return;
    }
    let Some(src) = src else { return };
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "page".into());

    // 默认目标：和 PDF 同目录，{原名}_p{页}.png，重名自动加序号
    let dir = src.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let mut target = dir.join(format!("{stem}_p{page}.png"));
    let mut k = 1;
    while target.exists() {
        target = dir.join(format!("{stem}_p{page}_{k}.png"));
        k += 1;
    }
    if !ask {
        let img = APP.with(|a| {
            let app = a.borrow();
            app.img.as_ref().cloned()
        });
        let Some(img) = img else { return };
        log_line(&format!("save_page quick target={} img={}x{}", target.display(), img.w, img.h));
        match save_png(&img, &target) {
            Ok(()) => {
                log_line("save_page ok");
                tip(hwnd, &format!("已保存 {}", target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()))
            }
            Err(e) => {
                log_line(&format!("save_page err={e}"));
                tip(hwnd, &format!("保存失败：{e}"))
            }
        }
        return;
    }

    // 另存为：手动指定位置
    let mut buf: Vec<u16> = target.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    buf.resize(2048, 0);
    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrFilter: w!("PNG 图片\0*.png\0所有文件\0*.*\0\0"),
        lpstrDefExt: w!("png"),
        Flags: OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_OVERWRITEPROMPT,
        ..Default::default()
    };
    if !GetSaveFileNameW(&mut ofn).as_bool() {
        log_line("save_page canceled");
        return;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    let img = APP.with(|a| {
        let app = a.borrow();
        app.img.as_ref().cloned()
    });
    let Some(img) = img else { return };
    log_line(&format!("save_page as target={} img={}x{}", path.display(), img.w, img.h));
    match save_png(&img, &path) {
        Ok(()) => {
            log_line("save_page ok");
            tip(hwnd, &format!("已保存 {}", path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()))
        }
        Err(e) => {
            log_line(&format!("save_page err={e}"));
            tip(hwnd, &format!("保存失败：{e}"))
        }
    }
}

// ---------------- 绘制 ----------------

unsafe fn blit_image(hdc: HDC, img: &Image, x: i32, y: i32, sw: i32, sh: i32) {
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = img.w;
    bi.bmiHeader.biHeight = -img.h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB.0;
    SetStretchBltMode(hdc, HALFTONE);
    let _ = SetBrushOrgEx(hdc, 0, 0, None);
    StretchDIBits(
        hdc, x, y, sw, sh, 0, 0, img.w, img.h,
        Some(img.px.as_ptr() as *const c_void), &bi, DIB_RGB_COLORS, SRCCOPY,
    );
}

/// 胶片条里补几张缩略图（每次 paint 最多两张，避免开大文件夹时卡住）
unsafe fn ensure_thumbs(hwnd: HWND, l: &Lay) {
    if l.film <= 0 {
        return;
    }
    let s = dpi(hwnd);
    // 格子尺寸必须与绘制处一致（见 FILM_H / CELL_W / PAD_X / PAD_Y 常量）
    let cellw = (CELL_W * s) as i32;
    let padx = (PAD_X * s) as i32;
    let pady = (PAD_Y * s) as i32;
    let boxw = (cellw - padx * 2 - (THUMB_GAP * s) as i32 * 2).max(8);
    let boxh = (l.film - pady * 2 - (THUMB_GAP * s) as i32 * 2).max(8);
    let (film_off, len, moving) = APP.with(|a| {
        let app = a.borrow();
        (app.film_off, app.files.len(), app.slide)
    });
    if len == 0 || boxw < 8 || boxh < 8 || moving {
        return;
    }
    let first = (film_off / cellw).max(0) as usize;
    let count = ((l.cw - l.side) / cellw + 2) as usize;
    let mut made = 0;
    let mut paths: Vec<(usize, PathBuf)> = Vec::new();
    APP.with(|a| {
        let app = a.borrow();
        for i in first..(first + count).min(len) {
            if app.thumb_state[i] == 0 {
                paths.push((i, app.files[i].clone()));
                if paths.len() >= 2 {
                    break;
                }
            }
        }
    });
    for (i, p) in paths {
        let st = if is_pdf(&p) {
            None
        } else {
            make_thumb(&p, boxw, boxh)
        };
        APP.with(|a| {
            let mut app = a.borrow_mut();
            if i < app.thumbs.len() {
                match st {
                    Some(img) => {
                        app.thumbs[i] = Some(img);
                        app.thumb_state[i] = 1;
                    }
                    None => app.thumb_state[i] = 2,
                }
            }
        });
        made += 1;
    }
    if made > 0 {
        // 只弄脏胶片条一条，避免整窗重绘
        let fr = RECT { left: 0, top: l.ch - l.sb - l.film, right: l.cw, bottom: l.ch - l.sb };
        let _ = InvalidateRect(hwnd, Some(&fr), false);
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdcs = BeginPaint(hwnd, &mut ps);
    let l = lay(hwnd);
    let s = dpi(hwnd);
    // 双缓冲：全部画在后台 DC 上，最后整帧贴屏，用户看不到逐层绘制的过程
    let hdc = back_dc(hdcs, l.cw, l.ch);
    let (dark, tip_text, note, hover) = APP.with(|a| {
        let app = a.borrow();
        (app.dark, app.tip.clone(), app.note.clone(), app.hover)
    });
    let th = theme(dark);

    fill(hdc, &RECT { left: 0, top: 0, right: l.cw, bottom: l.ch }, th.bg);

    let stage = l.stage();

    // ---- 图片区 ----
    let (has_img, fit, zoom, pan, files_len, pdf_page, pdf_pages) = APP.with(|a| {
        let app = a.borrow();
        (
            app.img.is_some(),
            app.fit,
            app.zoom,
            app.pan,
            app.files.len(),
            app.pdf.as_ref().map(|p| p.page + 1).unwrap_or(0),
            app.pdf.as_ref().map(|p| p.pages).unwrap_or(0),
        )
    });

    let _ = IntersectClipRect(hdc, stage.left, stage.top, stage.right, stage.bottom);
    if has_img {
        let (iw, ih, sw, sh) = APP.with(|a| {
            let app = a.borrow();
            let i = app.img.as_ref().unwrap();
            let sc = if app.fit { fit_scale_lay(&l, i) } else { app.zoom };
            (i.w, i.h, (i.w as f32 * sc) as i32, (i.h as f32 * sc) as i32)
        });
        let cx = (stage.left + stage.right) / 2 + pan.0 as i32;
        let cy = (stage.top + stage.bottom) / 2 + pan.1 as i32;
        let x = cx - sw / 2;
        let y = cy - sh / 2;
        // 不加投影：图片直接贴在背景上（柔边投影在小图上会变成一圈明显灰边）
        APP.with(|a| {
            let app = a.borrow();
            if let Some(img) = &app.img {
                blit_image(hdc, img, x, y, sw, sh);
            }
        });
        // 极淡描边：白底图不再糊进浅色背景
        round_stroke(
            hdc,
            &RECT { left: x - 1, top: y - 1, right: x + sw + 1, bottom: y + sh + 1 },
            2,
            if dark { 0x3c3c41 } else { 0xdcdce2 },
            1,
        );

        if files_len > 1 || pdf_pages > 1 {
            let ay = (stage.top + stage.bottom) / 2;
            let rad = (17.0 * s) as i32;
            let gap = (10.0 * s) as i32;
            let aw = (6.0 * s) as i32;
            let ah = (13.0 * s) as i32;
            for (cx0, hov, dir) in [(stage.left + gap + rad, hover == 3, -1), (stage.right - gap - rad, hover == 4, 1)] {
                let bgc = if hov { th.hover } else { mix(th.bg, th.bar, 0.7) };
                circle_fill(hdc, cx0, ay, rad, bgc);
                round_stroke(hdc, &RECT { left: cx0 - rad, top: ay - rad, right: cx0 + rad, bottom: ay + rad }, rad, if hov { th.line } else { mix(th.bg, th.line, 0.6) }, 1);
                tri(hdc, cx0 - aw / 2, ay - ah / 2, aw, ah, dir, if hov { th.fg } else { th.sub });
            }
        }
    } else {
        let (t1, t2) = match note.clone() {
            Some(n) => (n, String::new()),
            None if files_len == 0 => ("拖入图片或文件夹".to_string(), "也可以按 Ctrl+O 打开".to_string()),
            None => ("正在载入…".to_string(), String::new()),
        };
        let cy0 = (stage.top + stage.bottom) / 2;
        let iw = (52.0 * s) as i32;
        let icon = RECT {
            left: l.cw / 2 - iw / 2,
            top: cy0 - (62.0 * s) as i32,
            right: l.cw / 2 + iw / 2,
            bottom: cy0 - (62.0 * s) as i32 + iw,
        };
        round_stroke(hdc, &icon, (10.0 * s) as i32, mix(th.bg, th.sub, 0.38), (2.0 * s) as i32);
        // 山形 + 太阳，示意「图片」
        let bx = icon.left + iw / 5;
        let by = icon.bottom - iw / 4;
        tri(hdc, bx, by - (12.0 * s) as i32, (16.0 * s) as i32, (12.0 * s) as i32, 1, mix(th.bg, th.sub, 0.55));
        tri(hdc, bx + (10.0 * s) as i32, by - (7.0 * s) as i32, (14.0 * s) as i32, (7.0 * s) as i32, 1, mix(th.bg, th.sub, 0.55));
        circle_fill(hdc, icon.right - iw / 4, icon.top + iw / 3, (3.0 * s) as i32, mix(th.bg, th.sub, 0.6));
        let mut r = stage;
        r.top = cy0 + (4.0 * s) as i32;
        r.bottom = cy0 + (28.0 * s) as i32;
        text(hdc, &t1, &r, th.fg, (13.0 * s) as i32, 400, DT_CENTER);
        if !t2.is_empty() {
            r.top = cy0 + (28.0 * s) as i32;
            r.bottom = cy0 + (48.0 * s) as i32;
            text(hdc, &t2, &r, th.sub, (11.0 * s) as i32, 400, DT_CENTER);
        }
    }
    let _ = SelectClipRgn(hdc, None);

    // ---- 胶片条 ----
    if l.film > 0 {
        let fr = RECT { left: l.side, top: l.ch - l.sb - l.film, right: l.cw, bottom: l.ch - l.sb };
        fill(hdc, &fr, th.bar);
        line(hdc, l.side, fr.top, l.cw, th.line);
        let cellw = (CELL_W * s) as i32;
        let (off, cur) = APP.with(|a| {
            let app = a.borrow();
            (app.film_off, app.idx)
        });
        let padx = (PAD_X * s) as i32;
        let pady = (PAD_Y * s) as i32;
        let gap2 = (THUMB_GAP * s) as i32 * 2;
        let boxh = (l.film - pady * 2).max(8);
        let _ = IntersectClipRect(hdc, l.side, fr.top, l.cw, fr.bottom);
        let n = files_len as i32;
        let start = (off / cellw).max(0);
        let mut i = start;
        while i < n {
            let x = l.side + i * cellw - off;
            if x > l.cw {
                break;
            }
            if x + cellw > l.side {
                let cell = RECT { left: x + padx, top: fr.top + pady, right: x + cellw - padx, bottom: fr.top + pady + boxh };
                let hv = hover == 5 + i;
                let rad = (3.0 * s) as i32;
                if i as usize == cur {
                    round_fill(hdc, &cell, rad, th.sel);
                    round_stroke(hdc, &cell, rad, th.accent, ((2.0 * s) as i32).max(1));
                    round_stroke(
                        hdc,
                        &RECT { left: cell.left + 2, top: cell.top + 2, right: cell.right - 2, bottom: cell.bottom - 2 },
                        (2.0 * s) as i32,
                        mix(th.sel, 0xffffff, 0.16),
                        1,
                    );
                } else {
                    round_fill(hdc, &cell, rad, if hv { th.hover } else if dark { 0x303034 } else { 0xffffff });
                }
                let (thumb, state, pdfb) = APP.with(|a| {
                    let app = a.borrow();
                    let j = i as usize;
                    (
                        app.thumbs.get(j).and_then(|t| t.as_ref()).map(|t| (t.w, t.h, t.px.as_ptr() as usize, t.px.len())),
                        app.thumb_state.get(j).copied().unwrap_or(0),
                        app.files.get(j).map(|p| is_pdf(p)).unwrap_or(false),
                    )
                });
                if let Some((tw, th2, ptr, len)) = thumb {
                    let inner_w = cell.right - cell.left;
                    let inner_h = cell.bottom - cell.top;
                    let sc = ((inner_w - gap2) as f32 / tw as f32).min((inner_h - gap2) as f32 / th2 as f32);
                    let dh = ((th2 as f32 * sc) as i32).max(1);
                    let dw = ((tw as f32 * sc) as i32).max(1);
                    let dx = cell.left + (inner_w - dw) / 2;
                    let dy = cell.top + (inner_h - dh) / 2;
                    let mut bi = BITMAPINFO::default();
                    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
                    bi.bmiHeader.biWidth = tw;
                    bi.bmiHeader.biHeight = -th2;
                    bi.bmiHeader.biPlanes = 1;
                    bi.bmiHeader.biBitCount = 32;
                    bi.bmiHeader.biCompression = BI_RGB.0;
                    let buf = APP.with(|a| {
                        let app = a.borrow();
                        app.thumbs.get(i as usize).and_then(|t| t.as_ref()).map(|t| t.px.clone())
                    });
                    let _ = len;
                    let _ = ptr;
                    if let Some(pxbuf) = buf {
                        SetStretchBltMode(hdc, HALFTONE);
                        StretchDIBits(
                            hdc, dx, dy, dw, dh, 0, 0, tw, th2,
                            Some(pxbuf.as_ptr() as *const c_void), &bi, DIB_RGB_COLORS, SRCCOPY,
                        );
                    }
                } else if pdfb || state == 2 {
                    text(hdc, if pdfb { "PDF" } else { "—" }, &cell, th.sub, (10.0 * s) as i32, 600, DT_CENTER);
                }
            }
            i += 1;
        }
        let _ = SelectClipRgn(hdc, None);
    }

    // ---- 工具栏 ----
    let bar = RECT { left: 0, top: 0, right: l.cw, bottom: l.tb };
    fill(hdc, &bar, th.bar);
    line(hdc, 0, l.tb - 1, l.cw, th.line);

    // 「打开」胶囊按钮
    let open = RECT {
        left: (10.0 * s) as i32,
        top: (5.0 * s) as i32,
        right: (64.0 * s) as i32,
        bottom: l.tb - (5.0 * s) as i32,
    };
    let open_bg = if hover == 1 { th.hover } else { mix(th.bar, th.fg, 0.07) };
    round_fill(hdc, &open, (6.0 * s) as i32, open_bg);
    round_stroke(hdc, &open, (6.0 * s) as i32, mix(th.bar, th.line, 0.85), 1);
    text(hdc, "打开", &open, th.fg, (12.0 * s) as i32, 400, DT_CENTER);

    // 路径：目录灰色右截断 + 文件名加粗
    let (dir_txt, file_txt) = APP.with(|a| {
        let app = a.borrow();
        match app.files.get(app.idx) {
            Some(p) => (
                p.parent().map(|x| x.to_string_lossy().replace('/', "\\")).unwrap_or_default(),
                p.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        }
    });
    let right_edge = l.cw - (44.0 * s) as i32;
    if file_txt.is_empty() {
        let r = RECT { left: (74.0 * s) as i32, top: 0, right: right_edge, bottom: l.tb };
        text(hdc, "拖入图片或文件夹", &r, th.sub, (11.5 * s) as i32, 400, DT_LEFT);
    } else {
        // 文件名先画（粗体、左对齐），目录右对齐跟在后段：空间不够就左侧省略，绝不再压字
        let fpx = (11.5 * s) as i32;
        let left0 = (74.0 * s) as i32;
        let fw = text_w(hdc, &file_txt, fpx, 600)
            .max(est_w(&file_txt, fpx, true))
            + (10.0 * s) as i32;
        let nr = RECT { left: left0, top: 0, right: (left0 + fw).min(right_edge), bottom: l.tb };
        text(hdc, &file_txt, &nr, th.fg, fpx, 600, DT_LEFT);
        let dr = RECT { left: left0 + fw, top: 0, right: right_edge, bottom: l.tb };
        if dr.right > dr.left + (8.0 * s) as i32 {
            text(hdc, &dir_txt, &dr, th.sub, (10.5 * s) as i32, 400, DT_LEFT | DT_PATH_ELLIPSIS);
        }
    }

    // 亮/暗切换：26px 圆形自绘图标
    let tr = (26.0 * s) as i32;
    let tcx = l.cw - tr / 2 - (9.0 * s) as i32;
    let tcy = l.tb / 2;
    let tbg = if hover == 2 { th.hover } else { th.bar };
    if hover == 2 {
        circle_fill(hdc, tcx, tcy, tr / 2, tbg);
    }
    let icon_c = if hover == 2 { th.fg } else { mix(th.fg, th.sub, 0.25) };
    if dark {
        draw_sun(hdc, tcx, tcy, (4.4 * s) as i32, icon_c);
    } else {
        draw_moon(hdc, tcx, tcy, (7.2 * s) as i32, icon_c, tbg);
    }

    // ---- 状态栏 ----
    let st = RECT { left: 0, top: l.ch - l.sb, right: l.cw, bottom: l.ch };
    fill(hdc, &st, th.bar);
    line(hdc, 0, st.top, l.cw, th.line);
    let (nm, dim, size, right_txt) = APP.with(|a| {
        let app = a.borrow();
        let nm = app
            .files
            .get(app.idx)
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "—".into());
        let dim_pdf = app.pdf.as_ref().map(|p| format!("{:.0} × {:.0} pt", p.pt_w, p.pt_h));
        let (dim, size) = match (&app.img, app.files.get(app.idx)) {
            (Some(i), _) => (
                dim_pdf.unwrap_or_else(|| format!("{} × {}", i.w, i.h)),
                app.files
                    .get(app.idx)
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map(|m| human_size(m.len()))
                    .unwrap_or_else(|| "—".into()),
            ),
            (None, Some(p)) => (
                "—".to_string(),
                std::fs::metadata(p).map(|m| human_size(m.len())).unwrap_or_else(|_| "—".into()),
            ),
            _ => ("—".to_string(), "—".to_string()),
        };
        let right_txt = if let Some(pp) = &app.pdf {
            format!("第 {} / {} 页", pp.page + 1, pp.pages)
        } else if app.files.is_empty() {
            "—".to_string()
        } else {
            format!("{} / {}", app.idx + 1, app.files.len())
        };
        (nm, dim, size, right_txt)
    });
    let fsz = (9.5 * s) as i32;
    let pad = (12.0 * s) as i32;
    let r1 = RECT { left: pad, top: st.top, right: (l.cw as f32 * 0.4) as i32, bottom: l.ch };
    text(hdc, &nm, &r1, th.fg, fsz, 600, DT_LEFT);
    let meta = if dim == "—" || dim.is_empty() { size.clone() } else { format!("{dim} · {size}") };
    let est_nm = text_w(hdc, &nm, fsz, 600).max(est_w(&nm, fsz, true));
    let r2 = RECT { left: pad + est_nm + (16.0 * s) as i32, top: st.top, right: (l.cw as f32 * 0.84) as i32, bottom: l.ch };
    if r2.right > r2.left {
        text(hdc, &meta, &r2, th.sub, fsz, 400, DT_LEFT);
    }
    let r4 = RECT { left: l.cw - (150.0 * s) as i32, top: st.top, right: l.cw - pad, bottom: l.ch };
    text(hdc, &right_txt, &r4, th.sub, fsz, 400, DT_RIGHT);

    // ---- 临时提示 ----
    if let Some(t) = tip_text {
        let h = (28.0 * s) as i32;
        let tw = (((t.chars().count() as i32) * 12 + 32) as f32 * s) as i32;
        let tw = tw.min(l.cw - (48.0 * s) as i32);
        let bx = (l.cw - tw) / 2;
        let by = l.ch - l.sb - l.film - h - (18.0 * s) as i32;
        let r = RECT { left: bx, top: by, right: bx + tw, bottom: by + h };
        round_fill(hdc, &r, (8.0 * s) as i32, if dark { 0x3a3a3f } else { 0x2c2c31 });
        text(hdc, &t, &r, 0xffffff, (11.5 * s) as i32, 400, DT_CENTER);
    }

    // 整帧贴屏（一次 BitBlt，窗口再大也只有一帧）
    let _ = BitBlt(hdcs, 0, 0, l.cw, l.ch, hdc, 0, 0, SRCCOPY);
    let _ = EndPaint(hwnd, &ps);

    ensure_thumbs(hwnd, &l);
}

// ---------------- 右键菜单 ----------------

unsafe fn context_menu(hwnd: HWND, x: i32, y: i32) {
    let (slide, dark, has_pdf) = APP.with(|a| {
        let app = a.borrow();
        (app.slide, app.dark, app.pdf.is_some())
    });
    let Ok(hm) = CreatePopupMenu() else { return };
    let _ = AppendMenuW(hm, MF_STRING, CMD_PREV, w!("上一张\t←"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_NEXT, w!("下一张\t→"));
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hm, MF_STRING, CMD_FIT, w!("适应窗口\t0"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_ACTUAL, w!("原始大小\t1"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_ZIN, w!("放大\t+"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_ZOUT, w!("缩小\t−"));
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hm, MF_STRING, CMD_RL, w!("向左旋转\tR"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_RR, w!("向右旋转\tShift+R"));
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let slide_flag = if slide { MF_CHECKED } else { MF_UNCHECKED };
    let _ = AppendMenuW(hm, MF_STRING | slide_flag, CMD_SLIDE, w!("幻灯片播放\t空格"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_FULL, w!("全屏\tF"));
    let theme_txt = if dark { w!("亮色皮肤\tD") } else { w!("暗色皮肤\tD") };
    let _ = AppendMenuW(hm, MF_STRING, CMD_THEME, theme_txt);
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hm, MF_STRING, CMD_COPYIMG, w!("复制图片\tCtrl+C"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_COPYNAME, w!("复制文件名"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_PRINT, w!("打印…\tCtrl+P"));
    if has_pdf {
        let _ = AppendMenuW(hm, MF_STRING, CMD_SAVEPAGE, w!("保存当前页为图片\tCtrl+S"));
        let _ = AppendMenuW(hm, MF_STRING, CMD_SAVEAS, w!("当前页另存为…"));
    }
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let film_flag = if SHOW_FILM.load(Ordering::Relaxed) { MF_CHECKED } else { MF_UNCHECKED };
    let _ = AppendMenuW(hm, MF_STRING | film_flag, CMD_FILM, w!("胶片条\tT"));
    let _ = AppendMenuW(hm, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hm, MF_STRING, CMD_OPEN, w!("打开文件…\tCtrl+O"));
    let _ = AppendMenuW(hm, MF_STRING, CMD_EXIT, w!("退出"));

    let mut pt = POINT { x, y };
    let _ = ClientToScreen(hwnd, &mut pt);
    let cmd = TrackPopupMenu(hm, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = DestroyMenu(hm);
    if cmd.0 != 0 {
        handle_cmd(hwnd, cmd.0 as usize);
    }
}

unsafe fn handle_cmd(hwnd: HWND, cmd: usize) {
    match cmd {
        CMD_PREV => goto(hwnd, -1),
        CMD_NEXT => goto(hwnd, 1),
        CMD_FIT => {
            APP.with(|a| {
                let mut app = a.borrow_mut();
                app.fit = true;
                app.pan = (0.0, 0.0);
            });
            sync_pdf(hwnd, true);
            let _ = InvalidateRect(hwnd, None, false);
        }
        CMD_ACTUAL => {
            APP.with(|a| {
                let mut app = a.borrow_mut();
                app.fit = false;
                app.zoom = 1.0;
                app.pan = (0.0, 0.0);
            });
            sync_pdf(hwnd, false);
            let _ = InvalidateRect(hwnd, None, false);
        }
        CMD_ZIN => zoom_by(hwnd, 1.25),
        CMD_ZOUT => zoom_by(hwnd, 0.8),
        CMD_RL => rotate_by(hwnd, -1),
        CMD_RR => rotate_by(hwnd, 1),
        CMD_SLIDE => toggle_slide(hwnd),
        CMD_FULL => toggle_fullscreen(hwnd),
        CMD_THEME => toggle_theme(hwnd),
        CMD_COPYIMG => copy_image(hwnd),
        CMD_COPYNAME => copy_name(hwnd),
        CMD_PRINT => print_image(hwnd),
        CMD_SAVEPAGE => save_page(hwnd, false),
        CMD_SAVEAS => save_page(hwnd, true),
        CMD_FILM => {
            SHOW_FILM.fetch_xor(true, Ordering::Relaxed);
            let _ = InvalidateRect(hwnd, None, false);
        }
        CMD_OPEN => pick_folder(hwnd),
        CMD_EXIT => {
            let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        _ => {}
    }
}

unsafe fn toggle_slide(hwnd: HWND) {
    let on = APP.with(|a| {
        let mut app = a.borrow_mut();
        app.slide = !app.slide;
        app.slide
    });
    if on {
        let _ = SetTimer(hwnd, TIMER_SLIDE, SLIDE_MS, None);
        tip(hwnd, "幻灯片开始");
    } else {
        let _ = KillTimer(hwnd, TIMER_SLIDE);
        tip(hwnd, "幻灯片停止");
    }
}

unsafe fn toggle_theme(hwnd: HWND) {
    let dark = APP.with(|a| {
        let mut app = a.borrow_mut();
        app.dark = !app.dark;
        app.dark
    });
    save_dark(dark);
    let v: i32 = if dark { 1 } else { 0 };
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &v as *const i32 as *const c_void, 4);
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn toggle_fullscreen(hwnd: HWND) {
    let (full, saved) = APP.with(|a| {
        let mut app = a.borrow_mut();
        app.fullscreen = !app.fullscreen;
        (app.fullscreen, app.saved_style)
    });
    if full {
        // 全屏时隐藏胶片条，画面最大化
        SHOW_FILM.store(false, Ordering::Relaxed);
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        APP.with(|a| a.borrow_mut().saved_style = style);
        let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, style & !((WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU).0 as isize));
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let r = mi.rcMonitor;
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOZORDER,
        );
    } else {
        SHOW_FILM.store(true, Ordering::Relaxed);
        let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, saved);
        let _ = SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
    }
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn pick_folder(hwnd: HWND) {
    let mut buf = [0u16; 1024];
    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrFilter: w!("图片和 PDF\0*.jpg;*.jpeg;*.png;*.gif;*.bmp;*.webp;*.tif;*.tiff;*.ico;*.pdf\0所有文件\0*.*\0\0"),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut ofn).as_bool() {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let s = String::from_utf16_lossy(&buf[..n]);
        open_path(hwnd, Path::new(&s));
    }
}

// ---------------- 命中测试 ----------------

/// 只用于鼠标悬停高亮：0 无，1 打开，2 主题，3 左箭头，4 右箭头，5+i 胶片项
unsafe fn hover_zone(hwnd: HWND, x: i32, y: i32) -> i32 {
    let l = lay(hwnd);
    let s = dpi(hwnd);
    if y < l.tb {
        if x >= (4.0 * s) as i32 && x <= (70.0 * s) as i32 {
            return 1;
        }
        let tr = (26.0 * s) as i32;
        let tcx = l.cw - tr / 2 - (9.0 * s) as i32;
        let dx = x - tcx;
        let dy = y - l.tb / 2;
        if dx * dx + dy * dy <= (tr / 2 + 3) * (tr / 2 + 3) {
            return 2;
        }
        return 0;
    }
    if y >= l.ch - l.sb {
        return 0;
    }
    if l.film > 0 && y >= l.ch - l.sb - l.film {
        let cellw = (66.0 * s) as i32;
        let off = APP.with(|a| a.borrow().film_off);
        let i = (x - l.side + off) / cellw;
        return if i < 0 { 0 } else { 5 + i };
    }
    let ay = (l.tb + l.ch - l.sb - l.film) / 2;
    let rad = (17.0 * s) as i32;
    if (x - (l.side + (10.0 * s) as i32 + rad)).abs() <= rad && (y - ay).abs() <= rad {
        return 3;
    }
    if (x - (l.cw - (10.0 * s) as i32 - rad)).abs() <= rad && (y - ay).abs() <= rad {
        return 4;
    }
    0
}

/// 返回 (区域, 下标)：区域 0 工具栏打开，1 主题，2 上一张，3 下一张，4 保留，5 胶片项，6 图片区
unsafe fn hit(hwnd: HWND, x: i32, y: i32) -> (u8, i32) {
    let l = lay(hwnd);
    let s = dpi(hwnd);
    if y < l.tb {
        if x < (70.0 * s) as i32 {
            return (0, 0);
        }
        let tr = (26.0 * s) as i32;
        let tcx = l.cw - tr / 2 - (9.0 * s) as i32;
        let dx = x - tcx;
        let dy = y - l.tb / 2;
        if dx * dx + dy * dy <= (tr / 2 + 3) * (tr / 2 + 3) {
            return (1, 0);
        }
        return (9, 0);
    }
    if y >= l.ch - l.sb {
        return (9, 0);
    }
    if l.film > 0 && y >= l.ch - l.sb - l.film && x >= l.side {
        let cellw = (86.0 * s) as i32;
        let off = APP.with(|a| a.borrow().film_off);
        let i = (x - l.side + off) / cellw;
        return (5, i);
    }
    if l.side > 0 && x < l.side {
        return (9, 0);
    }
    if x < l.side + (60.0 * s) as i32 {
        return (2, 0);
    }
    if x > l.cw - (60.0 * s) as i32 {
        return (3, 0);
    }
    (6, 0)
}

// ---------------- 窗口过程 ----------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let _ = DragAcceptFiles(hwnd, true);
            // 断开输入法与这个窗口：图片查看器不需要输入，单键快捷键不能被中文输入法吞掉
            let _ = ImmAssociateContext(hwnd, HIMC(std::ptr::null_mut()));
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_SIZE => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lp.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize = POINT { x: 700, y: 460 };
            LRESULT(0)
        }
        WM_TIMER => {
            if wp.0 == TIMER_SLIDE {
                let (len, idx) = APP.with(|a| {
                    let app = a.borrow();
                    (app.files.len(), app.idx)
                });
                if len > 1 {
                    let n = (idx + 1) % len;
                    load_at(hwnd, n);
                }
            } else if wp.0 == TIMER_TIP {
                let _ = KillTimer(hwnd, TIMER_TIP);
                APP.with(|a| a.borrow_mut().tip = None);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let l = lay(hwnd);
            let s = dpi(hwnd);
            if l.film > 0 && pt.y >= l.ch - l.sb - l.film && pt.x >= l.side {
                let cellw = (86.0 * s) as i32;
                let (len, cw) = APP.with(|a| (a.borrow().files.len(), lay(hwnd).cw));
                let max = (len as i32 * cellw - (cw - l.side)).max(0);
                APP.with(|a| {
                    let mut app = a.borrow_mut();
                    app.film_off = (app.film_off - delta / 120 * cellw * 2).clamp(0, max);
                });
                let _ = InvalidateRect(hwnd, None, false);
            } else if delta > 0 {
                zoom_by(hwnd, 1.12);
            } else {
                zoom_by(hwnd, 0.9);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            let r = hit(hwnd, x, y);
            APP.with(|a| a.borrow_mut().press = Some((x, y, false)));
            if r.0 == 6 {
                // 只有图片区才拖动画布
            } else {
                APP.with(|a| a.borrow_mut().press = None);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            let started = APP.with(|a| {
                let mut app = a.borrow_mut();
                if let Some((px, py, moved)) = app.press {
                    let dx = x - px;
                    let dy = y - py;
                    if !moved && (dx.abs() > 3 || dy.abs() > 3) {
                        app.press = Some((x, y, true));
                        return false;
                    }
                    if moved {
                        app.pan.0 += dx as f32;
                        app.pan.1 += dy as f32;
                        app.press = Some((x, y, true));
                        return true;
                    }
                }
                false
            });
            if started {
                let _ = InvalidateRect(hwnd, None, false);
                let _ = SetCursor(LoadCursorW(None, IDC_SIZEALL).unwrap_or_default());
            }
            // 悬停高亮 + 进入窗口时订阅 WM_MOUSELEAVE
            let hz = hover_zone(hwnd, x, y);
            let first = APP.with(|a| {
                let mut app = a.borrow_mut();
                let f = !app.inside;
                app.inside = true;
                f
            });
            if first {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            let changed = APP.with(|a| {
                let mut app = a.borrow_mut();
                if app.hover != hz {
                    app.hover = hz;
                    true
                } else {
                    false
                }
            });
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        0x02A3 => {
            APP.with(|a| {
                let mut app = a.borrow_mut();
                app.hover = 0;
                app.inside = false;
            });
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            let moved = APP.with(|a| {
                let mut app = a.borrow_mut();
                let m = app.press.map(|p| p.2).unwrap_or(false);
                app.press = None;
                m
            });
            if !moved {
                let s = dpi(hwnd);
                let l = lay(hwnd);
                let (zone, i) = hit(hwnd, x, y);
                match zone {
                    0 => pick_folder(hwnd),
                    1 => toggle_theme(hwnd),
                    2 => goto(hwnd, -1),
                    3 => goto(hwnd, 1),
                    5 => {
                        let len = APP.with(|a| a.borrow().files.len()) as i32;
                        if i >= 0 && i < len {
                            load_at(hwnd, i as usize);
                        }
                    }
                    _ => {}
                }
                let _ = s;
                let _ = l;
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let zone = hit(hwnd, (lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32).0;
            if zone == 6 {
                APP.with(|a| {
                    let mut app = a.borrow_mut();
                    let was_fit = app.fit;
                    app.fit = !was_fit;
                    if app.fit {
                        app.pan = (0.0, 0.0);
                    } else {
                        // 100% = 一个图片像素对一个屏幕像素，不插值放大
                        app.zoom = 1.0;
                        app.pan = (0.0, 0.0);
                    }
                });
                sync_pdf(hwnd, false);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            context_menu(hwnd, x, y);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let mut handled = true;
            match wp.0 as u16 {
                0x25 | 0x21 => goto(hwnd, -1), // ← PageUp
                0x27 | 0x22 => goto(hwnd, 1),  // → PageDown
                0x30 => handle_cmd(hwnd, CMD_FIT),
                0x31 => handle_cmd(hwnd, CMD_ACTUAL),
                0xBB | 0x6B => zoom_by(hwnd, 1.25),
                0xBD | 0x6D => zoom_by(hwnd, 0.8),
                0x52 => {
                    if shift { rotate_by(hwnd, 1) } else { rotate_by(hwnd, -1) }
                }
                0x43 if ctrl => copy_image(hwnd),
                0x53 if ctrl => save_page(hwnd, false),
                0x50 if ctrl => print_image(hwnd),
                0x4F if ctrl => pick_folder(hwnd),
                0x44 => toggle_theme(hwnd),
                0x20 => toggle_slide(hwnd),
                0x46 => toggle_fullscreen(hwnd),
                0x54 => handle_cmd(hwnd, CMD_FILM),
                0x1B => {
                    let full = APP.with(|a| a.borrow().fullscreen);
                    if full { toggle_fullscreen(hwnd) }
                }
                _ => handled = false,
            }
            if handled { LRESULT(0) } else { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_DROPFILES => {
            let hdrop = HDROP(lp.0 as *mut c_void);
            let n = DragQueryFileW(hdrop, 0xffff_ffff, None);
            if n > 0 {
                let mut buf = vec![0u16; 4096];
                let len = DragQueryFileW(hdrop, 0, Some(&mut buf));
                if len > 0 {
                    let s = String::from_utf16_lossy(&buf[..len as usize]);
                    open_path(hwnd, Path::new(&s));
                }
            }
            DragFinish(hdrop);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------- 文件关联 ----------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn set_str(hk: HKEY, name: PCWSTR, val: &str) {
    let w = wide(val);
    let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
    let _ = RegSetValueExW(hk, name, 0, REG_SZ, Some(bytes));
}

/// 只在 HKCU\Software\Classes 下登记，让「打开方式」里出现 PicView。
/// 不碰 UserChoice（Win10/11 有 Hash 校验，直接写会被系统还原）。
unsafe fn ensure_assoc() {
    let Ok(exe) = std::env::current_exe() else { return };
    let p = exe.to_string_lossy().to_string();
    for (key, name, val) in [
        ("Software\\Classes\\Applications\\PicView.exe", "FriendlyAppName", "PicView".to_string()),
        ("Software\\Classes\\Applications\\PicView.exe\\DefaultIcon", "", format!("\"{p}\",0")),
        ("Software\\Classes\\Applications\\PicView.exe\\shell\\open\\command", "", format!("\"{p}\" \"%1\"")),
    ] {
        let mut hk = HKEY::default();
        let path = wide(key);
        if RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), &mut hk).is_ok() {
            let n = wide(name);
            set_str(hk, PCWSTR(n.as_ptr()), &val);
            let _ = RegCloseKey(hk);
        }
    }
    // SupportedTypes：让「打开方式」列表里出现 PicView（每个扩展名单独登记）
    for ext in EXTS {
        let key = format!("Software\\Classes\\Applications\\PicView.exe\\SupportedTypes\\.{ext}");
        let mut hk = HKEY::default();
        let path = wide(&key);
        if RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), &mut hk).is_ok() {
            set_str(hk, w!(""), "");
            let _ = RegCloseKey(hk);
        }
    }
    log_line("assoc registered");
}

// ---------------- 入口 ----------------

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let argv: Vec<String> = std::env::args_os().skip(1).map(|s| s.to_string_lossy().to_string()).collect();
        if argv.iter().any(|s| s == "--install-only") {
            ensure_assoc();
            return;
        }
        if argv.iter().any(|s| s == "--setdefault") {
            let _ = ShellExecuteW(HWND(std::ptr::null_mut()), w!("open"), w!("ms-settings:defaultapps?registeredAppUser=PicView"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            return;
        }
        if argv.iter().any(|s| s == "--uninstall") {
            return;
        }

        APP.with(|a| a.borrow_mut().dark = load_dark());

        let inst = GetModuleHandleW(None).unwrap();
        let class = w!("PicViewRsClass");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: HINSTANCE(inst.0),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return;
        }

        let mut rc = RECT { left: 0, top: 0, right: 1180, bottom: 800 };
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut rc as *mut RECT as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;

        let hwnd = match CreateWindowExW(
            WS_EX_ACCEPTFILES,
            class,
            w!("PicView"),
            // 先不显示：等图片解码完再一次性亮出最大化窗口，避免出现「空白小窗 → 最大化 → 图片」的抽动
            WS_OVERLAPPEDWINDOW,
            rc.left,
            rc.top,
            w,
            h,
            None,
            None,
            HINSTANCE(inst.0),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };

        let dark = APP.with(|a| a.borrow().dark);
        let v: i32 = if dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &v as *const i32 as *const c_void, 4);

        log_line(&format!("start pid={} pdfium={}", std::process::id(), pdf::available()));

        // 启动参数：文件或目录
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        log_line(&format!("args={:?}", args.iter().map(|s| s.to_string_lossy().to_string()).collect::<Vec<_>>()));
        if let Some(a) = args.iter().find(|s| !s.to_string_lossy().starts_with('-')) {
            let p = PathBuf::from(a);
            if p.exists() {
                open_path(hwnd, &p);
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        CoUninitialize();
    }
}
