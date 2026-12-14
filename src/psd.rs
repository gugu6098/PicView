//! PSD（Photoshop 8BPS v1）合成图解码。
//!
//! 只读「合并后」的合成图（Image Data 段），不解析图层、不解析蒙版，
//! 输出与 WIC 一致的 BGRA；透明区域合成到白底（GDI 绘制不认 alpha）。
//!
//! 支持：8 位通道、RGB / 灰度 / CMYK，压缩方式 raw(0) 与 RLE(1)。
//! 不支持：PSB 大文档（v2）、16/32 位深度、索引色、Lab、双色调。

use std::path::Path;

use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::SHCreateMemStream;

use crate::Image;

fn be16(b: &[u8], o: usize) -> Result<usize, String> {
    if o + 2 > b.len() {
        return Err("文件不完整".into());
    }
    Ok(u16::from_be_bytes([b[o], b[o + 1]]) as usize)
}

fn be32(b: &[u8], o: usize) -> Result<usize, String> {
    if o + 4 > b.len() {
        return Err("文件不完整".into());
    }
    Ok(u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize)
}

/// 取内嵌缩略图（图像资源 0x0409 / 0x040C，JPEG）。大文件缩略图靠它秒出。
pub fn thumb_jpeg(data: &[u8]) -> Option<&[u8]> {
    let cm_len = be32(data, 26).ok()?;
    let ir = 26 + 4 + cm_len;
    let ir_len = be32(data, ir).ok()?;
    let end = (ir + 4 + ir_len).min(data.len());
    let mut p = ir + 4;
    while p + 10 <= end {
        if &data[p..p + 4] != b"8BIM" {
            break;
        }
        let id = be16(data, p + 4).ok()?;
        let nlen = *data.get(p + 6)? as usize;
        let mut q = p + 7 + nlen;
        if (1 + nlen) % 2 != 0 {
            q += 1; // pascal 字符串补齐到偶数
        }
        let size = be32(data, q).ok()?;
        let start = q + 4;
        if start + size > end || size < 28 {
            break;
        }
        if id == 0x0409 || id == 0x040C {
            return Some(&data[start + 28..start + size]);
        }
        p = start + size + (size & 1);
    }
    None
}

/// PackBits 解压一行（PSD 的 RLE 就是 PackBits）
fn unpack_row(src: &[u8], dst: &mut [u8]) -> Result<(), String> {
    let want = dst.len();
    let mut i = 0usize;
    let mut o = 0usize;
    while o < want {
        let n = *src.get(i).ok_or("RLE 数据提前结束")? as i8;
        i += 1;
        if n >= 0 {
            let cnt = n as usize + 1;
            if i + cnt > src.len() {
                return Err("RLE 字面量越界".into());
            }
            let take = cnt.min(want - o);
            dst[o..o + take].copy_from_slice(&src[i..i + take]);
            i += cnt;
            o += take;
        } else if n != -128 {
            let cnt = (1 - n as i32) as usize;
            let v = *src.get(i).ok_or("RLE 重复字节缺失")?;
            i += 1;
            let take = cnt.min(want - o);
            dst[o..o + take].fill(v);
            o += take;
        }
    }
    Ok(())
}

pub fn decode_file(path: &Path) -> Result<Image, String> {
    let data = std::fs::read(path).map_err(|e| format!("读取失败：{e}"))?;
    decode(&data)
}

pub fn decode(data: &[u8]) -> Result<Image, String> {
    if data.len() < 26 || &data[0..4] != b"8BPS" {
        return Err("不是有效的 PSD 文件".into());
    }
    let ver = be16(data, 4)?;
    if ver != 1 {
        return Err(format!("暂不支持 PSB 大文档格式（版本 {ver}）"));
    }
    let ch = be16(data, 12)?;
    let h = be32(data, 14)?;
    let w = be32(data, 18)?;
    let depth = be16(data, 22)?;
    let mode = be16(data, 24)?;

    if w == 0 || h == 0 {
        return Err("尺寸异常".into());
    }
    if w > 30000 || h > 30000 || w.saturating_mul(h) > 120_000_000 {
        return Err(format!("尺寸过大：{w}×{h}"));
    }
    if depth != 8 {
        return Err(format!("暂不支持 {depth} 位色深的 PSD"));
    }
    if !matches!(mode, 1 | 3 | 4) {
        return Err(format!("暂不支持该颜色模式（{mode}）"));
    }
    if ch == 0 || ch > 24 {
        return Err("通道数异常".into());
    }

    // 跳过：颜色模式数据 / 图像资源 / 图层与蒙版
    let mut p = 26usize;
    for _ in 0..3 {
        let len = be32(data, p)?;
        p += 4 + len;
        if p > data.len() {
            return Err("文件数据被截断".into());
        }
    }

    let comp = be16(data, p)?;
    p += 2;

    let plane = w * h;
    let keep = ch.min(4);
    let mut chans: Vec<Vec<u8>> = (0..keep).map(|_| vec![0u8; plane]).collect();

    match comp {
        0 => {
            for c in 0..ch {
                for y in 0..h {
                    if p + w > data.len() {
                        return Err("图像数据被截断".into());
                    }
                    if c < keep {
                        chans[c][y * w..y * w + w].copy_from_slice(&data[p..p + w]);
                    }
                    p += w;
                }
            }
        }
        1 => {
            let rows = ch * h;
            let tbl = p;
            if tbl + rows * 2 > data.len() {
                return Err("RLE 行长度表损坏".into());
            }
            let mut off = tbl + rows * 2;
            let mut row = vec![0u8; w];
            for c in 0..ch {
                for y in 0..h {
                    let len = be16(data, tbl + (c * h + y) * 2)?;
                    if off + len > data.len() {
                        return Err("图像数据被截断".into());
                    }
                    if c < keep {
                        unpack_row(&data[off..off + len], &mut row)?;
                        chans[c][y * w..y * w + w].copy_from_slice(&row);
                    }
                    off += len;
                }
            }
        }
        _ => return Err(format!("不支持的压缩方式（{comp}）")),
    }

    // 组装 BGRA，透明合成到白底
    let mut out = vec![255u8; plane * 4];
    for i in 0..plane {
        let (r, g, b, a): (u8, u8, u8, u8) = match mode {
            1 => (
                chans[0][i],
                chans[0][i],
                chans[0][i],
                if ch >= 2 { chans[1][i] } else { 255 },
            ),
            4 => {
                // CMYK → RGB，常规 8 位近似
                let c = chans[0][i] as u32;
                let m = chans[1][i] as u32;
                let y2 = chans[2][i] as u32;
                let k = chans[3][i] as u32;
                (
                    (((255 - c) * (255 - k)) / 255) as u8,
                    (((255 - m) * (255 - k)) / 255) as u8,
                    (((255 - y2) * (255 - k)) / 255) as u8,
                    255,
                )
            }
            _ => (
                chans[0][i],
                chans[1][i],
                chans[2][i],
                if ch >= 4 { chans[3][i] } else { 255 },
            ),
        };
        let o = i * 4;
        if a == 255 {
            out[o] = b;
            out[o + 1] = g;
            out[o + 2] = r;
            out[o + 3] = 255;
        } else {
            let av = a as u32;
            let mix = |c: u8| (((c as u32 * av) + 255 * (255 - av)) / 255).min(255) as u8;
            out[o] = mix(b);
            out[o + 1] = mix(g);
            out[o + 2] = mix(r);
            out[o + 3] = 255;
        }
    }

    Ok(Image { w: w as i32, h: h as i32, px: out })
}

/// 缩略图：优先用文件内嵌 JPEG（毫秒级），没有则返回 None 由调用方兜底
pub fn thumb(path: &Path, box_w: i32, box_h: i32) -> Option<Image> {
    let data = std::fs::read(path).ok()?;
    let jpg = thumb_jpeg(&data)?;
    unsafe { decode_jpeg_scaled(jpg, box_w, box_h) }
}

unsafe fn decode_jpeg_scaled(bytes: &[u8], box_w: i32, box_h: i32) -> Option<Image> {
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let stream = SHCreateMemStream(Some(bytes))?;
    let dec = factory
        .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
        .ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let (mut w, mut h) = (0u32, 0u32);
    frame.GetSize(&mut w, &mut h).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let sc = (box_w as f32 / w as f32).min(box_h as f32 / h as f32).min(1.0);
    let tw = ((w as f32 * sc).round() as u32).max(1);
    let th = ((h as f32 * sc).round() as u32).max(1);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 基准值由 ref_psd.py（独立 Python 实现）在同一批样例上算出
    #[test]
    fn decode_matches_reference() {
        for f in ["04_psd_raw.psd", "05_psd_rle.psd"] {
            let p = format!("E:/AI工具箱/2026-11-14-09-38-57/Demo/{f}");
            let img = decode_file(Path::new(&p)).expect("PSD 解码失败");
            assert_eq!((img.w, img.h), (320, 200), "{f} 尺寸");

            let mut rgb = Vec::with_capacity(img.px.len() / 4 * 3);
            let mut sum: u64 = 0;
            for c in img.px.chunks(4) {
                rgb.push(c[2]);
                rgb.push(c[1]);
                rgb.push(c[0]);
                sum += c[0] as u64 + c[1] as u64 + c[2] as u64;
            }
            assert_eq!(sum % 100000, 56032, "{f} 像素总和与参考不符");

            let at = |x: usize, y: usize| {
                let i = (y * 320 + x) * 3;
                (rgb[i], rgb[i + 1], rgb[i + 2])
            };
            assert_eq!(at(0, 0), (0, 0, 0), "{f} 左上角");
            assert_eq!(at(160, 100), (102, 85, 4), "{f} 中心");
            assert_eq!(at(319, 199), (203, 169, 6), "{f} 右下角");
        }
    }

    /// 大文件耗时（3000×2000 RLE，约 18 MB）
    #[test]
    fn decode_big_timing() {
        let p = "E:/AI工具箱/2026-11-14-09-38-57/Demo/10_big.psd";
        if !Path::new(p).exists() {
            return;
        }
        let t = std::time::Instant::now();
        let img = decode_file(Path::new(p)).expect("大文件解码失败");
        println!("3000x2000 RLE 解码 {:?} → {}x{}", t.elapsed(), img.w, img.h);
        assert_eq!((img.w, img.h), (3000, 2000));
    }
}
