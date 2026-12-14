//! PDF 渲染：运行时动态加载 pdfium.dll（GNU 工具链不链接 .lib，直接用 LoadLibrary 取函数）。
//!
//! 渲染结果就是普通的 32bpp BGRA 位图，和 JPG/PNG 走同一条 GDI 绘制路径。

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::s;
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::Image;

type FnInit = unsafe extern "C" fn();
type FnLoadDoc = unsafe extern "C" fn(*const u8, *const u8) -> *mut c_void;
type FnCount = unsafe extern "C" fn(*mut c_void) -> i32;
type FnLoadPage = unsafe extern "C" fn(*mut c_void, i32) -> *mut c_void;
type FnSize = unsafe extern "C" fn(*mut c_void) -> f32;
type FnBmpCreate = unsafe extern "C" fn(i32, i32, i32) -> *mut c_void;
type FnBmpFill = unsafe extern "C" fn(*mut c_void, i32, i32, i32, i32, u32);
type FnBmpBuf = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnBmpStride = unsafe extern "C" fn(*mut c_void) -> i32;
type FnRender = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, i32, i32, i32, i32, i32);
type FnDestroy = unsafe extern "C" fn(*mut c_void);
type FnClosePage = unsafe extern "C" fn(*mut c_void);
type FnCloseDoc = unsafe extern "C" fn(*mut c_void);
type FnErr = unsafe extern "C" fn() -> u32;

struct Lib {
    _h: HMODULE,
    init: FnInit,
    load_doc: FnLoadDoc,
    count: FnCount,
    load_page: FnLoadPage,
    page_w: FnSize,
    page_h: FnSize,
    bmp_create: FnBmpCreate,
    bmp_fill: FnBmpFill,
    bmp_buf: FnBmpBuf,
    bmp_stride: FnBmpStride,
    render: FnRender,
    bmp_destroy: FnDestroy,
    close_page: FnClosePage,
    close_doc: FnCloseDoc,
    last_error: FnErr,
}

// 只在 UI 线程用，指针不跨线程
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            v.push(d.join("pdfium.dll"));
            // 安装版布局：app\PicView.exe + app\_internal\pdfium.dll
            v.push(d.join("_internal").join("pdfium.dll"));
            if let Some(p) = d.parent() {
                v.push(p.join("pdfium.dll"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("pdfium.dll"));
    }
    v
}

unsafe fn try_load(path: &Path) -> Option<Lib> {
    if !path.is_file() {
        return None;
    }
    let mut w: Vec<u16> = path.as_os_str().encode_wide().collect();
    w.push(0);
    let h = LoadLibraryW(windows::core::PCWSTR(w.as_ptr())).ok()?;

    macro_rules! sym {
        ($name:literal, $t:ty) => {{
            let f = GetProcAddress(h, s!($name))?;
            std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(f)
        }};
    }

    let lib = Lib {
        _h: h,
        init: sym!("FPDF_InitLibrary", FnInit),
        load_doc: sym!("FPDF_LoadDocument", FnLoadDoc),
        count: sym!("FPDF_GetPageCount", FnCount),
        load_page: sym!("FPDF_LoadPage", FnLoadPage),
        page_w: sym!("FPDF_GetPageWidthF", FnSize),
        page_h: sym!("FPDF_GetPageHeightF", FnSize),
        bmp_create: sym!("FPDFBitmap_Create", FnBmpCreate),
        bmp_fill: sym!("FPDFBitmap_FillRect", FnBmpFill),
        bmp_buf: sym!("FPDFBitmap_GetBuffer", FnBmpBuf),
        bmp_stride: sym!("FPDFBitmap_GetStride", FnBmpStride),
        render: sym!("FPDF_RenderPageBitmap", FnRender),
        bmp_destroy: sym!("FPDFBitmap_Destroy", FnDestroy),
        close_page: sym!("FPDF_ClosePage", FnClosePage),
        close_doc: sym!("FPDF_CloseDocument", FnCloseDoc),
        last_error: sym!("FPDF_GetLastError", FnErr),
    };
    (lib.init)();
    Some(lib)
}

fn lib() -> Option<&'static Lib> {
    static L: OnceLock<Option<Lib>> = OnceLock::new();
    L.get_or_init(|| unsafe {
        for p in candidates() {
            if let Some(l) = try_load(&p) {
                crate::log_line(&format!("pdfium loaded {}", p.display()));
                return Some(l);
            }
        }
        crate::log_line("pdfium.dll not found");
        None
    })
    .as_ref()
}

pub fn available() -> bool {
    lib().is_some()
}

pub struct Pdf {
    doc: *mut c_void,
    pub pages: i32,
    pub page: i32,
    pub pt_w: f32,
    pub pt_h: f32,
    /// 当前位图的渲染比例（像素 / pt）
    pub rx: f32,
    /// 当前页可用的最高渲染比例，避免超大页撑爆内存
    pub max_px: i32,
}

impl Drop for Pdf {
    fn drop(&mut self) {
        if let Some(l) = lib() {
            if !self.doc.is_null() {
                unsafe { (l.close_doc)(self.doc) };
                self.doc = std::ptr::null_mut();
            }
        }
    }
}

impl Pdf {
    pub fn open(path: &Path, max_px: i32) -> Result<Pdf, String> {
        let l = lib().ok_or_else(|| "缺少 pdfium.dll，PDF 无法打开".to_string())?;
        let mut u = path.to_string_lossy().replace('/', "\\").into_bytes();
        u.push(0);
        let doc = unsafe { (l.load_doc)(u.as_ptr(), std::ptr::null()) };
        if doc.is_null() {
            let e = unsafe { (l.last_error)() };
            return Err(format!("PDF 打开失败（错误码 {e}，可能加密或损坏）"));
        }
        let pages = unsafe { (l.count)(doc) };
        if pages <= 0 {
            unsafe { (l.close_doc)(doc) };
            return Err("这个 PDF 没有可显示的页面".to_string());
        }
        let mut p = Pdf { doc, pages, page: 0, pt_w: 595.0, pt_h: 842.0, rx: 0.0, max_px };
        p.read_size();
        Ok(p)
    }

    fn page_size(&self, index: i32) -> (f32, f32) {
        let Some(l) = lib() else { return (595.0, 842.0) };
        unsafe {
            let page = (l.load_page)(self.doc, index);
            if page.is_null() {
                return (595.0, 842.0);
            }
            let mut w = (l.page_w)(page);
            let mut h = (l.page_h)(page);
            (l.close_page)(page);
            if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 {
                w = 595.0;
                h = 842.0;
            }
            (w, h)
        }
    }

    fn read_size(&mut self) {
        let (w, h) = self.page_size(self.page);
        self.pt_w = w;
        self.pt_h = h;
    }

    pub fn set_page(&mut self, p: i32) {
        if p == self.page || p < 0 || p >= self.pages {
            return;
        }
        self.page = p;
        self.read_size();
    }

    /// 以 target_w 像素宽渲染当前页（超过 max_px 会被压回）。
    pub fn render(&mut self, target_w: i32) -> Result<Image, String> {
        let Some(l) = lib() else { return Err("pdfium 未加载".into()) };
        let cap = self.max_px.max(400);
        let want = target_w.clamp(200, cap);
        let scale = (want as f32 / self.pt_w).clamp(0.05, 12.0);
        let w = ((self.pt_w * scale).round() as i32).clamp(16, cap);
        let h = ((self.pt_h * scale).round() as i32).clamp(16, cap * 2);
        unsafe {
            let page = (l.load_page)(self.doc, self.page);
            if page.is_null() {
                return Err(format!("第 {} 页读取失败", self.page + 1));
            }
            let bmp = (l.bmp_create)(w, h, 0);
            if bmp.is_null() {
                (l.close_page)(page);
                return Err("PDF 渲染内存不足".to_string());
            }
            (l.bmp_fill)(bmp, 0, 0, w, h, 0xFFFF_FFFF);
            // FPDF_ANNOT(1) | FPDF_LCD_TEXT(2)
            (l.render)(bmp, page, 0, 0, w, h, 0, 1 | 2);
            let stride = (l.bmp_stride)(bmp);
            let src = (l.bmp_buf)(bmp) as *const u8;
            if src.is_null() || stride < w * 4 {
                (l.bmp_destroy)(bmp);
                (l.close_page)(page);
                return Err("PDF 渲染结果不可读".to_string());
            }
            let mut px = vec![0u8; (w * h * 4) as usize];
            if stride == w * 4 {
                std::ptr::copy_nonoverlapping(src, px.as_mut_ptr(), px.len());
            } else {
                for y in 0..h as usize {
                    let s = src.add(y * stride as usize);
                    let d = px.as_mut_ptr().add(y * w as usize * 4);
                    std::ptr::copy_nonoverlapping(s, d, w as usize * 4);
                }
            }
            (l.bmp_destroy)(bmp);
            (l.close_page)(page);
            self.rx = w as f32 / self.pt_w;
            Ok(Image { w, h, px })
        }
    }
}
