//! 把 ScreenCaptureKit 交回来的像素字节重排成 rune 能直接上传的 RGBA8。
//!
//! SCK 的 `'BGRA'` 是 packed little-endian ARGB8888：内存顺序是 B、G、R、A。
//! 如果直接把这段字节当 RGBA 交给 GPU，红蓝通道互换，画面会偏色；
//! 如果显示器是 Display P3 而字节没被转成 sRGB，颜色还会整体发灰发浑
//! （后者靠 SCStreamConfiguration 的 colorSpaceName 解决，见 capture 模块）。
//!
//! 这里只做纯字节运算，不依赖任何 macOS 类型，方便用假数组做单元测试。

/// 解包 packed little-endian BGRA 为直通 alpha 的 RGBA8（行从上到下）。
///
/// `bytes_per_row` 来自 `CGImage::bytes_per_row`：CoreGraphics 会把每行补齐到
/// 16 字节边界，所以它通常大于 `width * 4`。不按行步长跳读，第二行就会斜切。
///
/// 返回 `None` 表示数据布局和声明的尺寸对不上（不是 32 位、缓冲区太短等），
/// 调用方据此报错而不是画出一张错位的图。
pub fn bgra_to_rgba(
    width: usize,
    height: usize,
    bytes_per_row: usize,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    let row_bytes = width.checked_mul(4)?;
    if bytes_per_row < row_bytes {
        return None;
    }
    if bytes.len() < bytes_per_row.checked_mul(height)? {
        return None;
    }

    let mut rgba = vec![0u8; row_bytes.checked_mul(height)?];
    for y in 0..height {
        let src_row = &bytes[y * bytes_per_row..y * bytes_per_row + row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width {
            let src = &src_row[x * 4..x * 4 + 4];
            let dst = &mut dst_row[x * 4..x * 4 + 4];
            dst[0] = src[2]; // R ← 原来第 3 个字节
            dst[1] = src[1]; // G 不变
            dst[2] = src[0]; // B ← 原来第 1 个字节
            dst[3] = src[3]; // A 不变
        }
    }
    Some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_red_and_blue_and_keeps_alpha() {
        // 三个像素：纯红、纯绿、半透明白，按 BGRA 排。
        let bgra = [
            0, 0, 255, 255, // B=0 G=0 R=255 A=255 → 红
            0, 255, 0, 128, // B=0 G=255 R=0 A=128 → 半透明绿
            255, 255, 255, 64, // 全白 A=64
        ];
        let rgba = bgra_to_rgba(3, 1, 12, &bgra).expect("layout matches");
        assert_eq!(
            rgba,
            vec![
                255, 0, 0, 255, // 红：R 落在第 0 字节
                0, 255, 0, 128, // 绿：G 落在第 1 字节
                255, 255, 255, 64,
            ]
        );
    }

    #[test]
    fn skips_row_padding() {
        // CoreGraphics 常见的行尾补齐：宽 2 像素只有 8 字节，但每行占 16 字节。
        let mut bgra = vec![0u8; 32];
        // 第一行第一个像素设成蓝（BGRA = 255,0,0,255）。
        bgra[0..4].copy_from_slice(&[255, 0, 0, 255]);
        // 第二行第一个像素设成红（BGRA = 0,0,255,255），偏移必须按 16 算而不是 8。
        bgra[16..20].copy_from_slice(&[0, 0, 255, 255]);
        // 补齐区故意写脏数据，确认它没有混进结果。
        bgra[8..16].fill(0xAB);

        let rgba = bgra_to_rgba(2, 2, 16, &bgra).expect("padded rows are fine");
        assert_eq!(rgba.len(), 2 * 2 * 4);
        assert_eq!(&rgba[0..4], &[0, 0, 255, 255]); // 第一行首像素：蓝
        assert_eq!(&rgba[4..8], &[0, 0, 0, 0]); // 第一行次像素：未写，保持黑
        assert_eq!(&rgba[8..12], &[255, 0, 0, 255]); // 第二行首像素：红
    }

    #[test]
    fn rejects_short_row_stride() {
        // bytes_per_row 小于 width * 4 说明调用方读错了字段，直接失败而不是越界。
        assert_eq!(bgra_to_rgba(4, 1, 8, &[0u8; 32]), None);
    }

    #[test]
    fn rejects_truncated_buffer() {
        // 声明 2 行但只给了 1 行的字节：宁可报错，也不要画半张图。
        assert_eq!(bgra_to_rgba(2, 2, 8, &[0u8; 8]), None);
    }
}
