//! 显示器几何：把 CoreGraphics 的原始读数换算成「像素 / 点 / 倍率」。
//!
//! 这里刻意不碰任何系统 API：所有数值都由调用方（capture 模块）读出来再传进来，
//! 于是倍率换算和「点落在哪块屏」这两个最容易算错的地方可以用单元测试锁死。

/// 一块显示器在全局坐标系里的矩形（单位是逻辑点，原点在左上，y 向下）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl DisplayBounds {
    /// 判断一个全局坐标点是否落在这块屏幕内。
    ///
    /// CGEvent 的 location 与 CGDisplayBounds 用的是同一套左上原点坐标，
    /// 所以可以直接比较；右下边界取开区间，避免多屏相切时一个点被判给两块屏。
    pub fn contains(&self, point: (f64, f64)) -> bool {
        let (px, py) = point;
        px >= self.x
            && px < self.x + self.width
            && py >= self.y
            && py < self.y + self.height
    }
}

/// 一台显示器的两组尺寸：物理 backing 像素，和用户在系统里看到的逻辑点。
///
/// 为什么必须同时保留两者：`CGDisplayPixelsWide` 这类老 API 返回的其实是逻辑点宽度，
/// 在 Retina 上把它当像素用，截出来的图只有 1x，放到高分屏上就是糊的。
/// 真正的像素尺寸只能从 `CGDisplayMode` 的 pixelWidth/pixelHeight 拿。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayGeometry {
    /// `CGDisplayModeGetPixelWidth`：物理 backing 像素宽。
    pub pixel_width: usize,
    /// `CGDisplayModeGetPixelHeight`：物理 backing 像素高。
    pub pixel_height: usize,
    /// `CGDisplayBounds` 的宽（逻辑点）。
    pub point_width: f64,
    /// `CGDisplayBounds` 的高（逻辑点）。
    pub point_height: f64,
}

impl DisplayGeometry {
    /// 逻辑点 → 物理像素的倍率（Retina 通常是 2.0）。
    ///
    /// 用像素除以点直接算，而不是四舍五入成整数：macOS 的「更多空间」缩放模式下
    /// pixelWidth 与 bounds 的比值可能是 1.67 这样的非整数，写死 2.0 会让
    /// SCStreamConfiguration 的宽高算错，截图要么被缩、要么被裁。
    pub fn scale(&self) -> f64 {
        if self.point_width <= 0.0 {
            return 1.0;
        }
        self.pixel_width as f64 / self.point_width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retina_display_reports_two() {
        // 13 寸 Retina：2880×1800 像素，但对用户是 1440×900 点。
        let g = DisplayGeometry {
            pixel_width: 2880,
            pixel_height: 1800,
            point_width: 1440.0,
            point_height: 900.0,
        };
        assert_eq!(g.scale(), 2.0);
    }

    #[test]
    fn scaled_mode_keeps_the_fraction() {
        // 「更多空间」缩放：不是整数倍，硬编码 2.0 就会算错截图尺寸。
        let g = DisplayGeometry {
            pixel_width: 3840,
            pixel_height: 2160,
            point_width: 2304.0,
            point_height: 1296.0,
        };
        assert!((g.scale() - 1.666_666_666_666_666_7).abs() < f64::EPSILON);
    }

    #[test]
    fn zero_point_size_falls_back_to_one() {
        // 显示器刚断开时 bounds 可能是 0，除法会得到 inf，兜底成 1x。
        let g = DisplayGeometry {
            pixel_width: 1920,
            pixel_height: 1080,
            point_width: 0.0,
            point_height: 0.0,
        };
        assert_eq!(g.scale(), 1.0);
    }

    #[test]
    fn point_lands_on_the_display_it_is_inside() {
        let builtin = DisplayBounds { x: 0.0, y: 0.0, width: 1440.0, height: 900.0 };
        let external = DisplayBounds { x: 1440.0, y: 0.0, width: 2560.0, height: 1440.0 };
        assert!(builtin.contains((100.0, 100.0)));
        // 外接屏在主屏右侧，同一个 y 不同 x 必须落到不同屏上。
        assert!(!builtin.contains((1500.0, 100.0)));
        assert!(external.contains((1500.0, 100.0)));
        // 恰好压在主屏右上角的那一像素属于外接屏，避免相切边界被两块屏同时认领。
        assert!(!builtin.contains((1440.0, 100.0)));
        assert!(external.contains((1440.0, 100.0)));
    }
}
