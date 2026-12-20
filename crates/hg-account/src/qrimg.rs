//! 二维码本地编码：把扫码载荷渲染为 RGBA 像素，不依赖网络图片接口。

use crate::qr::{fail, QrError};
use qrcode::types::Color;
use qrcode::{EcLevel, QrCode};

/// 渲染完成的二维码位图（RGBA8，白底深色模块，已包含 4 模块静区）。
pub struct QrImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 使用 M 级纠错把 `text` 编码为 `pixels × pixels` 的二维码位图。
pub fn render_qr_rgba(text: &str, pixels: u32) -> Result<QrImage, QrError> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M)
        .map_err(|_| fail("二维码生成失败，请刷新重试。"))?;
    let modules = code.width();
    let colors = code.to_colors();
    if modules == 0 || colors.len() != modules * modules {
        return Err(fail("二维码生成失败，请刷新重试。"));
    }
    let quiet = 4usize;
    let total = modules + quiet * 2;
    let px = pixels.clamp(120, 1024) as usize;
    let mut rgba = vec![255u8; px * px * 4];
    for y in 0..px {
        let my = y * total / px;
        if my < quiet || my >= quiet + modules {
            continue;
        }
        let row = (my - quiet) * modules;
        for x in 0..px {
            let mx = x * total / px;
            if mx < quiet || mx >= quiet + modules {
                continue;
            }
            if matches!(colors[row + (mx - quiet)], Color::Dark) {
                let o = (y * px + x) * 4;
                rgba[o] = 16;
                rgba[o + 1] = 18;
                rgba[o + 2] = 24;
                rgba[o + 3] = 255;
            }
        }
    }
    Ok(QrImage { width: px as u32, height: px as u32, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_square_with_dark_modules_and_white_quiet_zone() {
        let img = render_qr_rgba("https://hongguoduanju.com/passport/qr?token=abc", 220).unwrap();
        assert_eq!(img.width, 220);
        assert_eq!(img.height, 220);
        assert_eq!(img.rgba.len(), 220 * 220 * 4);
        // 左上角静区为白色
        assert_eq!(&img.rgba[0..4], &[255, 255, 255, 255]);
        // 中心区域应存在深色模块
        let dark = img.rgba.chunks_exact(4).filter(|p| p[0] == 16 && p[1] == 18 && p[2] == 24 && p[3] == 255).count();
        assert!(dark > 500, "expected dark modules, got {dark}");
    }
}
