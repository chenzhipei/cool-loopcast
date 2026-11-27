//! 图标的画法：一个带底色的圆，上面是白色的一个点和一道向右的声波。
//!
//! 托盘图标按状态换底色，运行时现画；程序和安装包用的 `.ico` 文件是用同一个画法
//! 预先生成的（`tools/make_icon.py`）。画法与平台无关，所以放在这里，可以测试。

/// 每个像素横竖各取这么多个采样点来算覆盖率，边缘就不会有锯齿。
const SUPERSAMPLE: u32 = 4;
/// 以下尺寸都以图标边长为 1，原点在左上角。底色圆的半径：
const DISC_RADIUS: f32 = 0.47;
/// 点和声波共用的圆心（偏左，声波朝右张开）。
const ORIGIN: (f32, f32) = (0.33, 0.50);
const DOT_RADIUS: f32 = 0.10;
/// 声波的内外半径。
const WAVE: (f32, f32) = (0.21, 0.33);
/// 声波向上下各张开这么多弧度（约 49 度）。
const WAVE_HALF_ANGLE: f32 = 0.85;

/// 某一点是否在底色圆里、是否在白色图案里。
fn sample(x: f32, y: f32) -> (bool, bool) {
    if (x - 0.5).hypot(y - 0.5) > DISC_RADIUS {
        return (false, false);
    }
    let (dx, dy) = (x - ORIGIN.0, y - ORIGIN.1);
    let distance = dx.hypot(dy);
    let in_dot = distance <= DOT_RADIUS;
    let in_wave = dx > 0.0
        && dy.atan2(dx).abs() <= WAVE_HALF_ANGLE
        && distance >= WAVE.0
        && distance <= WAVE.1;
    (true, in_dot || in_wave)
}

/// 画一个 `size` × `size` 的图标，返回 RGBA 像素（每像素 4 字节，从左上角逐行排列）。
pub fn render(size: u32, colour: [u8; 3]) -> Vec<u8> {
    let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut disc = 0.0f32;
            let mut glyph = 0.0f32;
            for sub_y in 0..SUPERSAMPLE {
                for sub_x in 0..SUPERSAMPLE {
                    let px = (x as f32 + (sub_x as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let py = (y as f32 + (sub_y as f32 + 0.5) / SUPERSAMPLE as f32) / size as f32;
                    let (in_disc, in_glyph) = sample(px, py);
                    disc += f32::from(u8::from(in_disc));
                    glyph += f32::from(u8::from(in_glyph));
                }
            }
            // 这个像素里，被圆盖住的部分有多少是白色图案。
            let white = if disc > 0.0 { glyph / disc } else { 0.0 };
            for channel in colour {
                let mixed = f32::from(channel) + (255.0 - f32::from(channel)) * white;
                rgba.push(mixed.round() as u8);
            }
            rgba.push((disc / samples * 255.0).round() as u8);
        }
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREEN: [u8; 3] = [46, 160, 67];

    fn pixel(rgba: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * size + x) * 4) as usize;
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    }

    #[test]
    fn has_the_right_size_and_transparent_corners() {
        for size in [16, 32, 48] {
            let rgba = render(size, GREEN);
            assert_eq!(rgba.len(), (size * size * 4) as usize);
            assert_eq!(pixel(&rgba, size, 0, 0)[3], 0);
            assert_eq!(pixel(&rgba, size, size - 1, size - 1)[3], 0);
        }
    }

    #[test]
    fn shows_a_white_dot_and_one_wave_on_the_status_colour() {
        let size = 64;
        let rgba = render(size, GREEN);
        let at = |x: f32, y: f32| {
            pixel(
                &rgba,
                size,
                (x * size as f32) as u32,
                (y * size as f32) as u32,
            )
        };
        const WHITE: [u8; 4] = [255, 255, 255, 255];
        const BACKGROUND: [u8; 4] = [46, 160, 67, 255];
        // 点。
        assert_eq!(at(0.33, 0.50), WHITE);
        // 点和声波之间隔着底色，声波本身是白的。
        assert_eq!(at(0.48, 0.50), BACKGROUND);
        assert_eq!(at(0.60, 0.50), WHITE);
        // 声波往上下张开，但不会绕到点的左边。
        assert_eq!(at(0.54, 0.33), WHITE);
        assert_eq!(at(0.15, 0.50), BACKGROUND);
        // 声波外面、圆的右侧是底色。
        assert_eq!(at(0.85, 0.50), BACKGROUND);
    }

    #[test]
    fn edges_are_smoothed() {
        let rgba = render(32, GREEN);
        let partial = rgba
            .chunks_exact(4)
            .filter(|pixel| pixel[3] > 0 && pixel[3] < 255)
            .count();
        assert!(
            partial > 20,
            "圆的边缘应当有半透明的过渡像素，实际 {partial} 个"
        );
    }
}
