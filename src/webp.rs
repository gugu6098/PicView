//! WebP 解码（纯 Rust，image-webp crate）。
//!
//! Windows 10 的 WIC 默认没有 WebP 解码器（mswebp.dll 未注册到 WIC 类别），
//! WIC 路径会报 0x88982F8B COMPONENTNOTFOUND。这里自带解码器，
//! 不依赖系统组件 / 商店扩展 / 外部 DLL。
//!
//! 输出与 WIC 一致的 BGRA；透明区域合成到白底（GDI 绘制不认 alpha）。
//! 动图取第一帧。

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use image_webp::WebPDecoder;

use crate::Image;

pub fn is_webp(p: &Path) -> bool {
    p.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case("webp")).unwrap_or(false)
}

pub fn decode_file(path: &Path) -> Result<Image, String> {
    let f = File::open(path).map_err(|e| format!("无法打开文件：{e}"))?;
    let mut dec = WebPDecoder::new(BufReader::new(f)).map_err(|e| format!("WebP 解码失败：{e}"))?;
    let (w, h) = dec.dimensions();
    if w == 0 || h == 0 || w > 30000 || h > 30000 {
        return Err(format!("尺寸异常：{w}×{h}"));
    }
    let alpha = dec.has_alpha();
    let n = dec.output_buffer_size().ok_or_else(|| "尺寸过大".to_string())?;
    let mut buf = vec![0u8; n];
    dec.read_image(&mut buf).map_err(|e| format!("WebP 解码失败：{e}"))?;

    let plane = (w as usize) * (h as usize);
    let mut out = vec![255u8; plane * 4];
    if alpha {
        for i in 0..plane {
            let (r, g, b, a) = (buf[i * 4], buf[i * 4 + 1], buf[i * 4 + 2], buf[i * 4 + 3]);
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
    } else {
        for i in 0..plane {
            out[i * 4] = buf[i * 3 + 2];
            out[i * 4 + 1] = buf[i * 3 + 1];
            out[i * 4 + 2] = buf[i * 3];
            out[i * 4 + 3] = 255;
        }
    }
    Ok(Image { w: w as i32, h: h as i32, px: out })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_real_webp() {
        let p = Path::new("E:/AI工具箱/2026-07-30-18-01-55/_feizhi_covers/article-illustration.webp");
        let img = decode_file(p).expect("WebP 解码失败");
        println!("decoded {}x{} {} bytes", img.w, img.h, img.px.len());
        assert!(img.w > 0 && img.h > 0);
        assert_eq!(img.px.len(), (img.w * img.h * 4) as usize);
        // 必须不全是同一颜色（防解码出全黑/全白）
        let first = &img.px[0..3];
        assert!(img.px.chunks(4).any(|c| c[0] != first[0] || c[1] != first[1] || c[2] != first[2]));
    }
}
