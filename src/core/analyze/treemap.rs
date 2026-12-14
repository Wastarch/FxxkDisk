//! Squarified Treemap 布局（M1 任务 1.9）。
//!
//! 输入一组体积值，输出 **0..1 归一化坐标**的矩形。归一化的好处是视图层不必
//! 知道自己有多少像素 —— 直接 `relative(x)` 交给布局系统换算，窗口缩放自动跟随，
//! 也不需要 `canvas` 的 prepaint 回调去回读 bounds。
//!
//! # 为什么是 squarified
//!
//! 朴素做法（slice-and-dice，一刀切）在数据极不均匀时会产生长条，
//! 细到 2px 的矩形既点不中也看不清。Bruls 等人的 squarified 算法通过
//! 「按行填充 + 每步评估最差长宽比」把矩形压向正方形，是本类工具的事实标准。
//!
//! 实现要点：
//! - 逐行（strip）摆放，每行的厚度 = 行内面积和 / 行所在边；
//! - 一个值是否并入当前行，取决于并入后**最差长宽比**是否变差；
//! - 全程 f32、面积归一化，最后一行做一次钳位，避免累积误差留下 1px 缝隙。

/// 归一化矩形（左上角 + 宽高，单位 = 容器尺寸的比例）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const ZERO: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    };

    pub const FULL: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };

    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn area(self) -> f32 {
        self.w.max(0.0) * self.h.max(0.0)
    }

    /// 长宽比（≥1）。退化矩形返回 0，避免除零。
    pub fn aspect_ratio(self) -> f32 {
        let (long, short) = if self.w >= self.h {
            (self.w, self.h)
        } else {
            (self.h, self.w)
        };
        if short <= f32::EPSILON || long <= f32::EPSILON {
            0.0
        } else {
            long / short
        }
    }

    /// 左/上/右/下是否都在 0..1 内（含极小容差）。
    pub fn is_inside_unit(self) -> bool {
        const EPS: f32 = 1e-4;
        self.x >= -EPS
            && self.y >= -EPS
            && self.x + self.w <= 1.0 + EPS
            && self.y + self.h <= 1.0 + EPS
    }
}

/// 一条「行/列」。squarified 的排布单位是条，条内再按面积切分。
///
/// 视图层用嵌套 flex 还原这个结构：每条是一个 flex 容器，子项按面积 `flex_grow`。
/// 之所以不在视图层做绝对定位，是因为 GPUI/Taffy 的百分比高度要求容器有
/// **样式层确定的**高度，而这里的高度来自 flex 拉伸 —— 实测会被解析成 0。
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    /// 整条的外框（归一化）
    pub rect: Rect,
    /// 是否为竖条（内项自上而下排）。
    ///
    /// **必须显式记录，不能从 `w < h` 反推**：近似正方形的条（实测 System32 里
    /// 有一条 0.230 × 0.232）按几何判断会翻转方向，视图层据此搭出来的嵌套 flex
    /// 整棵树就切错了 —— 竖条被当成横条叠放，右侧区域全挤成一条竖线。
    pub vertical: bool,
    /// 条内各项：(入参下标, 各自的矩形)
    pub items: Vec<(usize, Rect)>,
}

impl Strip {
    /// 是否为竖条（内项自上而下排）。
    pub fn is_vertical(&self) -> bool {
        self.vertical
    }

    /// 条内面积总和。
    pub fn area(&self) -> f32 {
        self.rect.area()
    }
}

/// 计算归一化布局。返回顺序与入参一致（体积为 0 的项得到 [`Rect::ZERO`]）。
///
/// 调用方应先按体积降序传入；本函数不再排序 —— 排序属于「取哪份数据」的决策，
/// 由 `SpaceTree::finish` 负责，免得两处排序口径不一致。
pub fn squarify(values: &[u64]) -> Vec<Rect> {
    let mut out = vec![Rect::ZERO; values.len()];
    for strip in squarify_strips(values) {
        for (idx, rect) in strip.items {
            out[idx] = rect;
        }
    }
    out
}

/// 同 [`squarify`]，但保留「条」的分组结构，供视图层用嵌套 flex 还原。
pub fn squarify_strips(values: &[u64]) -> Vec<Strip> {
    let mut strips: Vec<Strip> = Vec::new();
    let total: u64 = values.iter().sum();
    if total == 0 {
        return strips;
    }

    // 只对正面积项排版，零体积项不占位（渲染层自然跳过）
    let items: Vec<(usize, f32)> = values
        .iter()
        .enumerate()
        .filter(|(_, v)| **v > 0)
        .map(|(i, v)| (i, *v as f32 / total as f32))
        .collect();
    if items.is_empty() {
        return strips;
    }

    let mut free = Rect::FULL;
    let mut i = 0usize;

    while i < items.len() {
        let side = free.w.min(free.h);
        if side <= f32::EPSILON {
            // 空间已耗尽（浮点误差导致），剩余项无处可放
            break;
        }

        // 贪心定行：并入下一项若让最差长宽比变好，就继续并
        let mut sum = items[i].1;
        let mut max = items[i].1;
        let mut min = items[i].1;
        let mut end = i + 1;
        while end < items.len() {
            let next = items[end].1;
            let joined_sum = sum + next;
            let joined_max = max.max(next);
            let joined_min = min.min(next);
            if worst_ratio(joined_sum, joined_max, joined_min, side)
                <= worst_ratio(sum, max, min, side)
            {
                sum = joined_sum;
                max = joined_max;
                min = joined_min;
                end += 1;
            } else {
                break;
            }
        }

        let vertical = free.w >= free.h;
        let mut strip = Strip {
            rect: Rect::ZERO,
            vertical,
            items: Vec::with_capacity(end - i),
        };

        if vertical {
            // 竖条：贴左边，宽度 = 面积 / 高度
            let strip_w = (sum / free.h).min(free.w);
            if strip_w <= f32::EPSILON {
                break;
            }
            strip.rect = Rect::new(free.x, free.y, strip_w, free.h);
            let mut y = free.y;
            for (idx, area) in &items[i..end] {
                let h = area / strip_w;
                strip.items.push((*idx, Rect::new(free.x, y, strip_w, h)));
                y += h;
            }
            // 行内累积误差：竖条占满 free 的高度，最后一项补到 free 底边
            if let Some((_, r)) = strip.items.last_mut() {
                r.h = (free.y + free.h - r.y).max(0.0);
            }
            free.x += strip_w;
            free.w = (free.w - strip_w).max(0.0);
        } else {
            // 横条：贴顶部，高度 = 面积 / 宽度
            let strip_h = (sum / free.w).min(free.h);
            if strip_h <= f32::EPSILON {
                break;
            }
            strip.rect = Rect::new(free.x, free.y, free.w, strip_h);
            let mut x = free.x;
            for (idx, area) in &items[i..end] {
                let w = area / strip_h;
                strip.items.push((*idx, Rect::new(x, free.y, w, strip_h)));
                x += w;
            }
            // 横条占满 free 的宽度，最后一项补到 free 右边
            if let Some((_, r)) = strip.items.last_mut() {
                r.w = (free.x + free.w - r.x).max(0.0);
            }
            free.y += strip_h;
            free.h = (free.h - strip_h).max(0.0);
        }

        strips.push(strip);
        i = end;
    }

    strips
}

/// 行内最差长宽比。`side` 是行所在的可用边长。
///
/// 行厚 = sum / side，项长 = area / 厚度，因此：
/// `ratio = max(area·side²/sum², sum²/(area·side²))`，
/// 行内最大项贡献前者、最小项贡献后者。
fn worst_ratio(sum: f32, max: f32, min: f32, side: f32) -> f32 {
    if sum <= f32::EPSILON || side <= f32::EPSILON || min <= f32::EPSILON {
        return f32::INFINITY;
    }
    let s2 = sum * sum;
    let side2 = side * side;
    (side2 * max / s2).max(s2 / (side2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: [u64; 8] = [400, 250, 150, 90, 60, 30, 15, 5];

    #[test]
    fn empty_input_yields_empty_output() {
        assert!(squarify(&[]).is_empty());
    }

    #[test]
    fn all_zero_yields_zero_rects() {
        let rects = squarify(&[0, 0, 0]);
        assert_eq!(rects.len(), 3);
        assert!(rects.iter().all(|r| r.area() == 0.0));
    }

    #[test]
    fn single_item_fills_whole_area() {
        let rects = squarify(&[42]);
        assert_eq!(rects.len(), 1);
        assert!((rects[0].area() - 1.0).abs() < 1e-4);
        assert_eq!(rects[0], Rect::FULL);
    }

    #[test]
    fn areas_are_proportional_and_sum_to_one() {
        let total: u64 = SAMPLE.iter().sum();
        let rects = squarify(&SAMPLE);
        let sum: f32 = rects.iter().map(|r| r.area()).sum();
        assert!((sum - 1.0).abs() < 1e-3, "面积总和应归一，实际 {sum}");
        for (r, v) in rects.iter().zip(SAMPLE.iter()) {
            let expect = *v as f32 / total as f32;
            assert!(
                (r.area() - expect).abs() < 1e-3,
                "面积应与体积成正比：{r:?} vs {expect}"
            );
        }
    }

    #[test]
    fn every_rect_stays_inside_unit_square() {
        for r in squarify(&SAMPLE) {
            assert!(r.is_inside_unit(), "矩形越界: {r:?}");
        }
    }

    #[test]
    fn aspect_ratios_stay_reasonable() {
        // squarified 的意义就在这个断言上：一刀切会产生几十倍的细长条
        for r in squarify(&SAMPLE) {
            assert!(
                r.aspect_ratio() < 6.0,
                "长宽比过大 {:.1}: {r:?}",
                r.aspect_ratio()
            );
        }
    }

    #[test]
    fn uniform_values_stay_square_ish() {
        let rects = squarify(&[50; 16]);
        for r in &rects {
            assert!(r.aspect_ratio() < 2.5, "等体积应接近正方形: {r:?}");
        }
    }

    #[test]
    fn extreme_skew_does_not_overflow() {
        let rects = squarify(&[100_000, 1, 1, 1, 1]);
        assert!(rects.iter().all(|r| r.is_inside_unit()));
        let sum: f32 = rects.iter().map(|r| r.area()).sum();
        assert!((sum - 1.0).abs() < 1e-3, "极端偏斜也不能丢面积: {sum}");
    }

    #[test]
    fn zero_items_keep_order_without_breaking_layout() {
        let rects = squarify(&[60, 0, 40]);
        assert_eq!(rects.len(), 3);
        assert_eq!(rects[1].area(), 0.0);
        assert!(rects[0].area() > rects[2].area());
        let sum: f32 = rects.iter().map(|r| r.area()).sum();
        assert!((sum - 1.0).abs() < 1e-3);
    }

    #[test]
    fn strip_items_share_the_cross_axis() {
        // 视图层按「竖条内各项同宽、横条内各项同高」搭 flex，
        // 这里把该约定钉住 —— 曾经因为从几何反推方向，近似正方形的条判反，
        // 整棵嵌套树切错，右侧矩形全挤成一条竖线。
        for strip in squarify_strips(&SAMPLE) {
            assert!(!strip.items.is_empty());
            let first = strip.items[0].1;
            for (_, r) in &strip.items {
                if strip.vertical {
                    assert!((r.x - first.x).abs() < 1e-4, "竖条内各项必须同 x");
                    assert!((r.w - first.w).abs() < 1e-4, "竖条内各项必须同宽");
                } else {
                    assert!((r.y - first.y).abs() < 1e-4, "横条内各项必须同 y");
                    assert!((r.h - first.h).abs() < 1e-4, "横条内各项必须同高");
                }
            }
        }
    }

    #[test]
    fn strips_partition_the_square_without_overlap() {
        let strips = squarify_strips(&[500, 220, 120, 80, 40, 25, 15, 8, 4, 2, 1]);
        let sum: f32 = strips.iter().map(|s| s.area()).sum();
        assert!((sum - 1.0).abs() < 1e-3, "条面积之和应为 1，实际 {sum}");

        for pair in strips.windows(2) {
            let (a, b) = (pair[0].rect, pair[1].rect);
            let separated = b.x >= a.x + a.w - 1e-3 || b.y >= a.y + a.h - 1e-3;
            assert!(separated, "相邻条不应重叠: {a:?} vs {b:?}");
        }
        for s in &strips {
            assert!(s.rect.is_inside_unit(), "条越界: {:?}", s.rect);
        }
    }

    #[test]
    fn strip_area_matches_sum_of_items() {
        for strip in squarify_strips(&SAMPLE) {
            let inner: f32 = strip.items.iter().map(|(_, r)| r.area()).sum();
            assert!(
                (inner - strip.area()).abs() < 1e-3,
                "条内面积之和应等于条面积: {inner} vs {}",
                strip.area()
            );
        }
    }

    #[test]
    fn layout_is_deterministic() {
        assert_eq!(squarify(&SAMPLE), squarify(&SAMPLE));
    }
}
