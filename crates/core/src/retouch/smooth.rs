//! 磨皮（v1.7.0）：Portraiture 风格的「边缘保留基础层分离 + 高频细节回植」。
//!
//! 与 [`super::frequency_smooth`]（三级频率分离，预设用）互补：
//!
//! | 项 | 频率分离（旧） | 本模块（磨皮面板 / 自动磨皮） |
//! | --- | --- | --- |
//! | 强度 | 低 / 中 / 高三段各自 0..100 | 一个总强度 0..100 |
//! | 细节 | 固定 80% 高频衰减 | 细节滑杆 0..100（0 = 全平，100 = 全留） |
//! | 半径 | 按长边固定 | 半径滑杆 0..100（按长边缩放，最大 ≈ 32px） |
//! | 边缘 | 细尺度模糊差值保护 | 引导滤波（guided filter）+ 梯度闸门双重保护 |
//! | 色彩 | 逐通道分别处理（可能偏色） | 只动亮度，色度按同一位移平移（不偏色） |
//!
//! 核心是**只对亮度做引导滤波**：`q = guided(Y, Y, r, eps)` 得到保边基础层，
//! 再把 `Y - q`（毛孔 / 细纹 / 噪点）按「细节保留」和「局部梯度」重新加回去，
//! 最后按「强度 × 皮肤权重」把结果混回原图，三个通道整体平移同一亮度差 → 肤色不变。
//!
//! 速度：基础层在 ≤1024 长边的缩略图上算（引导滤波 O(N)，盒滤波滑动窗口），
//! 全分辨率只做一次逐像素混合（rayon 按行并行）；2048 长边 ≈ 20–40ms（桌面 CPU），
//! iPhone 同量级，滑杆可以实时预览。

use rayon::prelude::*;

use super::{MaskPlane, Planes, RetouchMasks};

/// 磨皮建议（自动磨皮：按图像 + 蒙版统计给出强度 / 细节 / 半径）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SmoothSuggestion {
    /// 建议强度 0..100。
    pub strength: f32,
    /// 建议细节保留 0..100（越大越保纹理）。
    pub detail: f32,
    /// 建议半径 0..100（越大磨得越「大块」）。
    pub radius: f32,
    /// 皮肤占比 0..1（蒙版缺失时是 1.0 = 全图估计）。
    pub skin: f32,
    /// 皮肤纹理强度 0..1（毛孔 / 噪点 / 痘印的高频能量）。
    pub texture: f32,
    /// 人脸占比 0..1（最大脸框宽度 / 图像宽度）。
    pub face_share: f32,
    /// 是否拿到皮肤蒙版（false = 按全图 / 人脸兜底估计）。
    pub has_skin_mask: bool,
    /// 给 UI 的说明文案。
    pub notes: Vec<String>,
}

impl Default for SmoothSuggestion {
    fn default() -> Self {
        Self {
            strength: 40.0,
            detail: 50.0,
            radius: 50.0,
            skin: 1.0,
            texture: 0.4,
            face_share: 0.0,
            has_skin_mask: false,
            notes: Vec::new(),
        }
    }
}

/// 磨皮参数（0..100；由 [`super::RetouchParams`] 归一化后传入）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmoothOptions {
    /// 总强度 0..100。
    pub strength: f32,
    /// 细节保留 0..100（缺省 / 0 视为 50）。
    pub detail: f32,
    /// 磨皮半径 0..100（缺省 / 0 视为 50）。
    pub radius: f32,
}

impl SmoothOptions {
    /// 从修图参数取（未填写的细节 / 半径按 50 兜底，老编辑记录也能直接生效）。
    pub fn from_params(params: &super::RetouchParams) -> Self {
        let pick = |value: f32| {
            if value > 0.0 {
                value.clamp(0.0, 100.0)
            } else {
                50.0
            }
        };
        Self {
            strength: params.smooth.clamp(0.0, 100.0),
            detail: pick(params.smooth_detail),
            radius: pick(params.smooth_radius),
        }
    }

    /// 是否什么都不做。
    pub fn is_identity(&self) -> bool {
        self.strength <= 0.0
    }
}

/// 磨皮主入口：就地修改三通道平面（只动亮度，色度保持）。
pub(super) fn apply(
    planes: &mut Planes,
    skin: &MaskPlane,
    width: u32,
    height: u32,
    options: &SmoothOptions,
) {
    let strength = (options.strength / 100.0).clamp(0.0, 1.0);
    if strength <= 0.0 || width < 8 || height < 8 {
        return;
    }
    let (w, h) = (width as usize, height as usize);
    let count = w * h;
    let detail = (options.detail / 100.0).clamp(0.0, 1.0);
    let radius = (options.radius / 100.0).clamp(0.0, 1.0);

    // 1) 全分辨率亮度。
    let luma: Vec<f32> = (0..count)
        .map(|index| 0.299 * planes.r[index] + 0.587 * planes.g[index] + 0.114 * planes.b[index])
        .collect();

    // 2) 基础层：缩略图上做引导滤波（长边 ≤1024，速度快且足够「大块」）。
    let long_edge = width.max(height) as f32;
    let base_limit = 1024.0f32;
    let scale = (base_limit / long_edge).min(1.0);
    let base_width = ((w as f32 * scale).round() as usize).max(1);
    let base_height = ((h as f32 * scale).round() as usize).max(1);
    let small = downsample(&luma, w, h, base_width, base_height);
    // 半径按长边缩放：0..100 → 1..32px（缩略图空间），大图小图观感一致。
    let radius_px = (radius * 0.022 * long_edge * scale)
        .round()
        .clamp(1.0, 32.0) as usize;
    // 细节越小，eps 越大 → 越会跨过边缘平滑（更「糊」）；细节越大越保边。
    let epsilon = 0.0008 + (1.0 - detail).powi(2) * 0.028;
    let base = guided_filter(&small, base_width, base_height, radius_px, epsilon);
    let base_up = upsample(&base, base_width, base_height, w, h);

    // 3) 细节回植：强边缘（睫毛 / 唇线 / 鼻翼 / 发际线 / 眼镜框）保留 94% 高频；
    //    闸门阈值取在「皮肤纹理」之上，毛孔 / 细纹仍按强度平滑。
    let detail_gain = detail * 0.98;
    let edge_low = 0.14f32;
    let edge_high = 0.42f32;

    planes
        .r
        .par_chunks_mut(w)
        .zip(planes.g.par_chunks_mut(w))
        .zip(planes.b.par_chunks_mut(w))
        .enumerate()
        .for_each(|(y, ((row_r, row_g), row_b))| {
            let y_prev = y.saturating_sub(1);
            let y_next = (y + 1).min(h - 1);
            let row_index = y * w;
            for x in 0..w {
                let mask = skin.get(x as u32, y as u32);
                if mask <= 0.004 {
                    continue;
                }
                let weight = strength * mask.clamp(0.0, 1.0);
                if weight <= 0.002 {
                    continue;
                }
                let index = row_index + x;
                let center = luma[index];
                let left = luma[row_index + x.saturating_sub(1)];
                let right = luma[row_index + (x + 1).min(w - 1)];
                let up = luma[y_prev * w + x];
                let down = luma[y_next * w + x];
                // 梯度闸门：局部对比越强，越保留原始高频（边缘保护）。
                let gradient = (right - left).abs() + (down - up).abs();
                let gate = smoothstep(edge_low, edge_high, gradient);
                let gain = detail_gain.max(gate * 0.94);
                let blend = (1.0 - gain) * weight;
                if blend <= 0.002 {
                    continue;
                }
                let delta = (base_up[index] - center) * blend;
                if delta.abs() < 0.0005 {
                    continue;
                }
                row_r[x] = (row_r[x] + delta).clamp(0.0, 1.0);
                row_g[x] = (row_g[x] + delta).clamp(0.0, 1.0);
                row_b[x] = (row_b[x] + delta).clamp(0.0, 1.0);
            }
        });
}

/// 自动磨皮建议：按皮肤占比 / 纹理强度 / 人脸大小给一组保守可用的参数。
pub fn suggest(image: &image::RgbaImage, masks: &RetouchMasks) -> SmoothSuggestion {
    let width = image.width().max(1);
    let height = image.height().max(1);
    let mut notes = Vec::new();
    let mut suggestion = SmoothSuggestion::default();

    // 1) 缩略图亮度（≤384 长边：统计足够，速度最快）。
    let long_edge = width.max(height) as f32;
    let scale = (384.0 / long_edge).min(1.0);
    let small_width = ((width as f32 * scale).round() as usize).max(1);
    let small_height = ((height as f32 * scale).round() as usize).max(1);
    let full: Vec<f32> = image
        .pixels()
        .map(|pixel| {
            (0.299 * pixel.0[0] as f32 + 0.587 * pixel.0[1] as f32 + 0.114 * pixel.0[2] as f32)
                / 255.0
        })
        .collect();
    if small_width * small_height < 16 {
        return suggestion;
    }
    let luma = downsample(
        &full,
        width as usize,
        height as usize,
        small_width,
        small_height,
    );

    // 2) 皮肤蒙版（缺省时退化：人脸 → 人像 → 全图）。
    let (skin_small, has_skin_mask) = match skin_fallback(masks, width, height) {
        Some(plane) => (
            resize_plane(
                &plane.data,
                plane.width as usize,
                plane.height as usize,
                small_width,
                small_height,
            ),
            masks.skin.is_some(),
        ),
        None => (vec![1.0f32; small_width * small_height], false),
    };
    let weight_sum: f32 = skin_small.iter().sum();
    let coverage = if weight_sum <= 0.0 {
        0.0
    } else {
        (weight_sum / (small_width * small_height) as f32).clamp(0.0, 1.0)
    };
    suggestion.skin = coverage;
    suggestion.has_skin_mask = has_skin_mask;

    // 3) 纹理强度：高频能量（缩略图上 3px 左右引导滤波取残差）。
    let base = guided_filter(&luma, small_width, small_height, 2, 0.01);
    let mut texture_sum = 0.0f32;
    let mut texture_weight = 0.0f32;
    let mut edge_sum = 0.0f32;
    for y in 0..small_height {
        for x in 0..small_width {
            let index = y * small_width + x;
            let mask = skin_small[index];
            if mask <= 0.05 {
                continue;
            }
            let residual = (luma[index] - base[index]).abs();
            texture_sum += residual * mask;
            texture_weight += mask;
            let left = luma[y * small_width + x.saturating_sub(1)];
            let right = luma[y * small_width + (x + 1).min(small_width - 1)];
            let up = luma[y.saturating_sub(1) * small_width + x];
            let down = luma[(y + 1).min(small_height - 1) * small_width + x];
            edge_sum += ((right - left).abs() + (down - up).abs()) * mask;
        }
    }
    let texture = if texture_weight <= 0.0 {
        0.35
    } else {
        (texture_sum / texture_weight / 0.055).clamp(0.0, 1.0)
    };
    let edge_energy = if texture_weight <= 0.0 {
        0.2
    } else {
        (edge_sum / texture_weight / 0.16).clamp(0.0, 1.0)
    };
    suggestion.texture = texture;

    // 4) 人脸占比（脸框宽度 / 图像宽度）。
    let face_share = masks
        .face
        .as_ref()
        .and_then(plane_bbox)
        .map(|(min_x, _, max_x, _)| ((max_x - min_x) / width as f32).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    suggestion.face_share = face_share;

    // 5) 参数决策：纹理越强越需要磨；脸越大人可以磨得越狠；无人脸收敛。
    let mut strength = 24.0 + 52.0 * texture + 14.0 * coverage;
    // 已经拍得很「平」的皮肤（没纹理）没必要重磨，避免塑料感。
    strength *= 0.55 + 0.45 * texture.max(edge_energy);
    let mut detail = 66.0 - 26.0 * texture;
    if face_share > 0.0 && face_share < 0.12 {
        // 小脸：细节多留一点，避免糊成一团。
        detail += 4.0;
    }
    let radius = 30.0 + 45.0 * (face_share / 0.45).clamp(0.0, 1.0);
    suggestion.strength = strength.clamp(16.0, 82.0).round();
    suggestion.detail = detail.clamp(30.0, 78.0).round();
    suggestion.radius = radius.clamp(22.0, 78.0).round();

    // 6) 说明文案。
    if !has_skin_mask {
        notes.push("没有皮肤蒙版：按人脸 / 人像兜底估计（可先跑一次「识别」）".to_string());
    }
    if masks.face.is_none() {
        notes.push("未检测到人脸：磨皮只按全图纹理给保守强度".to_string());
        suggestion.strength = (suggestion.strength * 0.8).max(15.0).round();
    }
    if texture < 0.18 {
        notes.push("皮肤纹理很细腻：自动强度已调低，避免糊成塑料感".to_string());
    } else if texture > 0.62 {
        notes.push("毛孔 / 噪点明显：自动强度已调高".to_string());
    }
    if coverage > 0.0 && coverage < 0.02 {
        notes.push("皮肤占比很小：建议放大画面后再磨皮".to_string());
    }
    suggestion.notes = notes;
    suggestion
}

/// 皮肤蒙版兜底顺序：皮肤 → 人脸 → 人像 → 全图。
///
/// iOS 端没有随包人脸解析时，人脸来自 Vision 关键点 / 人像来自 Vision 分割，
/// 至少能把磨皮限制在人物范围内（比全图磨皮质量高一档）。
pub fn skin_fallback(masks: &RetouchMasks, width: u32, height: u32) -> Option<MaskPlane> {
    let pick = |plane: &MaskPlane| -> MaskPlane {
        if plane.width == width && plane.height == height {
            plane.clone()
        } else {
            MaskPlane {
                width: width.max(1),
                height: height.max(1),
                data: crate::smartmask::mask::resize_plane(
                    &plane.data,
                    plane.width.max(1),
                    plane.height.max(1),
                    width.max(1),
                    height.max(1),
                ),
            }
        }
    };
    masks
        .skin
        .as_ref()
        .or(masks.face.as_ref())
        .or(masks.person.as_ref())
        .map(pick)
}

/// 蒙版权重包围盒（阈值 0.35；空蒙版返回 None）。
fn plane_bbox(plane: &MaskPlane) -> Option<(f32, f32, f32, f32)> {
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    for y in 0..plane.height {
        for x in 0..plane.width {
            if plane.get(x, y) < 0.35 {
                continue;
            }
            let (fx, fy) = (x as f32, y as f32);
            min_x = min_x.min(fx);
            min_y = min_y.min(fy);
            max_x = max_x.max(fx);
            max_y = max_y.max(fy);
        }
    }
    if min_x > max_x {
        None
    } else {
        Some((min_x, min_y, max_x, max_y))
    }
}

/// 盒式平均下采样（面积平均；尺寸相同返回拷贝）。
fn downsample(
    source: &[f32],
    width: usize,
    height: usize,
    target_width: usize,
    target_height: usize,
) -> Vec<f32> {
    if width == target_width && height == target_height {
        return source.to_vec();
    }
    let mut output = vec![0.0f32; target_width * target_height];
    let scale_x = width as f32 / target_width as f32;
    let scale_y = height as f32 / target_height as f32;
    for target_y in 0..target_height {
        let y0 = (target_y as f32 * scale_y) as usize;
        let y1 = (((target_y + 1) as f32 * scale_y) as usize).clamp(y0 + 1, height);
        for target_x in 0..target_width {
            let x0 = (target_x as f32 * scale_x) as usize;
            let x1 = (((target_x + 1) as f32 * scale_x) as usize).clamp(x0 + 1, width);
            let mut sum = 0.0f32;
            let mut count = 0usize;
            for y in y0..y1 {
                let row = y * width;
                for x in x0..x1 {
                    sum += source[row + x];
                    count += 1;
                }
            }
            output[target_y * target_width + target_x] = sum / count.max(1) as f32;
        }
    }
    output
}

/// 双线性上采样（半像素中心对齐）。
fn upsample(
    source: &[f32],
    width: usize,
    height: usize,
    target_width: usize,
    target_height: usize,
) -> Vec<f32> {
    if width == target_width && height == target_height {
        return source.to_vec();
    }
    let mut output = vec![0.0f32; target_width * target_height];
    let scale_x = width as f32 / target_width as f32;
    let scale_y = height as f32 / target_height as f32;
    output
        .par_chunks_mut(target_width)
        .enumerate()
        .for_each(|(target_y, row)| {
            let source_y = ((target_y as f32 + 0.5) * scale_y - 0.5).max(0.0);
            let y0 = (source_y.floor() as usize).min(height.saturating_sub(1));
            let y1 = (y0 + 1).min(height.saturating_sub(1));
            let fy = source_y - y0 as f32;
            for target_x in 0..target_width {
                let source_x = ((target_x as f32 + 0.5) * scale_x - 0.5).max(0.0);
                let x0 = (source_x.floor() as usize).min(width.saturating_sub(1));
                let x1 = (x0 + 1).min(width.saturating_sub(1));
                let fx = source_x - x0 as f32;
                let top = source[y0 * width + x0] * (1.0 - fx) + source[y0 * width + x1] * fx;
                let bottom = source[y1 * width + x0] * (1.0 - fx) + source[y1 * width + x1] * fx;
                row[target_x] = top * (1.0 - fy) + bottom * fy;
            }
        });
    output
}

/// 快速盒式均值（O(N) 滑动窗口；边缘按有效像素数归一化）。
///
/// 不用 `super::box_blur`（那里每像素走 Option 闭包，3 次近似高斯，
/// 引导滤波只要一次盒均值，这里直接前缀滑动更快）。
fn box_mean(source: &[f32], width: usize, height: usize, radius: usize) -> Vec<f32> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let radius = radius.max(1);
    let mut horizontal = vec![0.0f32; width * height];
    for y in 0..height {
        let row = y * width;
        let mut sum = 0.0f32;
        let mut count = 0usize;
        for offset in 0..=radius.min(width - 1) {
            sum += source[row + offset];
            count += 1;
        }
        for x in 0..width {
            horizontal[row + x] = sum / count.max(1) as f32;
            let removed = x as isize - radius as isize;
            let added = x as isize + radius as isize + 1;
            if removed >= 0 {
                sum -= source[row + removed as usize];
                count -= 1;
            }
            if added < width as isize {
                sum += source[row + added as usize];
                count += 1;
            }
        }
    }
    let mut output = vec![0.0f32; width * height];
    for x in 0..width {
        let mut sum = 0.0f32;
        let mut count = 0usize;
        for offset in 0..=radius.min(height - 1) {
            sum += horizontal[offset * width + x];
            count += 1;
        }
        for y in 0..height {
            output[y * width + x] = sum / count.max(1) as f32;
            let removed = y as isize - radius as isize;
            let added = y as isize + radius as isize + 1;
            if removed >= 0 {
                sum -= horizontal[removed as usize * width + x];
                count -= 1;
            }
            if added < height as isize {
                sum += horizontal[added as usize * width + x];
                count += 1;
            }
        }
    }
    output
}

/// 引导滤波（单通道；guide = input）：保边基础层。
fn guided_filter(
    source: &[f32],
    width: usize,
    height: usize,
    radius: usize,
    epsilon: f32,
) -> Vec<f32> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let count = width * height;
    let radius = radius.max(1);
    // mean(I) 与 mean(I²) → 方差 → a / b → 均值滤波 → q = mean(a)·I + mean(b)。
    let mean_i = box_mean(source, width, height, radius);
    let squared: Vec<f32> = source.iter().map(|value| value * value).collect();
    let mean_ii = box_mean(&squared, width, height, radius);
    let mut a = vec![0.0f32; count];
    let mut b = vec![0.0f32; count];
    for index in 0..count {
        let mean = mean_i[index];
        let variance = (mean_ii[index] - mean * mean).max(0.0);
        let coefficient = variance / (variance + epsilon.max(1e-6));
        a[index] = coefficient;
        b[index] = mean * (1.0 - coefficient);
    }
    let a = box_mean(&a, width, height, radius);
    let b = box_mean(&b, width, height, radius);
    let mut output = vec![0.0f32; count];
    output.par_iter_mut().enumerate().for_each(|(index, slot)| {
        *slot = a[index] * source[index] + b[index];
    });
    output
}

/// 缩放单通道平面（双线性；尺寸相同返回拷贝）。
fn resize_plane(
    source: &[f32],
    width: usize,
    height: usize,
    target_width: usize,
    target_height: usize,
) -> Vec<f32> {
    if width == target_width && height == target_height {
        return source.to_vec();
    }
    if width == 0 || height == 0 {
        return vec![0.0; target_width * target_height];
    }
    let mut output = vec![0.0f32; target_width * target_height];
    for target_y in 0..target_height {
        let source_y =
            ((target_y as f32 + 0.5) * height as f32 / target_height as f32 - 0.5).max(0.0);
        let y0 = (source_y.floor() as usize).min(height - 1);
        let y1 = (y0 + 1).min(height - 1);
        let fy = source_y - y0 as f32;
        for target_x in 0..target_width {
            let source_x =
                ((target_x as f32 + 0.5) * width as f32 / target_width as f32 - 0.5).max(0.0);
            let x0 = (source_x.floor() as usize).min(width - 1);
            let x1 = (x0 + 1).min(width - 1);
            let fx = source_x - x0 as f32;
            let top = source[y0 * width + x0] * (1.0 - fx) + source[y0 * width + x1] * fx;
            let bottom = source[y1 * width + x0] * (1.0 - fx) + source[y1 * width + x1] * fx;
            output[target_y * target_width + target_x] = top * (1.0 - fy) + bottom * fy;
        }
    }
    output
}

/// GLSL 风格 smoothstep（0..1 平滑过渡）。
fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    if edge1 <= edge0 {
        return if value >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成「皮肤」：中间一块平坦底色 + 高频噪点；左上角强对比边缘。
    fn skin_image(width: u32, height: u32) -> image::RgbaImage {
        let mut image = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let checker = ((x / 3 + y / 3) % 2) as f32 * 0.16;
                let edge = if x < 8 || y < 8 { 0.45 } else { 0.0 };
                let value = (0.62 + checker + edge).clamp(0.0, 1.0);
                let byte = (value * 255.0).round() as u8;
                image.put_pixel(x, y, image::Rgba([byte, byte, byte, 255]));
            }
        }
        image
    }

    fn planes_of(image: &image::RgbaImage) -> Planes {
        let count = (image.width() as usize) * (image.height() as usize);
        let mut planes = Planes {
            r: vec![0.0; count],
            g: vec![0.0; count],
            b: vec![0.0; count],
        };
        for (index, pixel) in image.pixels().enumerate() {
            planes.r[index] = pixel.0[0] as f32 / 255.0;
            planes.g[index] = pixel.0[1] as f32 / 255.0;
            planes.b[index] = pixel.0[2] as f32 / 255.0;
        }
        planes
    }

    fn flat_mask(width: u32, height: u32, value: f32) -> MaskPlane {
        MaskPlane {
            width,
            height,
            data: vec![value; (width as usize) * (height as usize)],
        }
    }

    #[test]
    fn smooth_reduces_texture_inside_mask_only() {
        let (width, height) = (64u32, 64u32);
        let image = skin_image(width, height);
        let mut planes = planes_of(&image);
        let mut mask = flat_mask(width, height, 0.0);
        // 只磨左半边 → 右半边必须完全不动。
        for y in 0..height {
            for x in 0..width / 2 {
                mask.data[(y as usize) * width as usize + x as usize] = 1.0;
            }
        }
        let before = planes.r.clone();
        apply(
            &mut planes,
            &mask,
            width,
            height,
            &SmoothOptions {
                strength: 100.0,
                detail: 20.0,
                radius: 60.0,
            },
        );
        let variance = |values: &[f32], x0: usize, x1: usize| -> f32 {
            let mut sum = 0.0f64;
            let mut sum_sq = 0.0f64;
            let mut count = 0usize;
            for y in 8..height as usize - 8 {
                for x in x0..x1 {
                    let value = values[y * width as usize + x] as f64;
                    sum += value;
                    sum_sq += value * value;
                    count += 1;
                }
            }
            let mean = sum / count as f64;
            (sum_sq / count as f64 - mean * mean) as f32
        };
        let half = width as usize / 2;
        let variance_before = variance(&before, 10, half - 4);
        let variance_after = variance(&planes.r, 10, half - 4);
        assert!(
            variance_after < variance_before * 0.8,
            "皮肤内纹理应被磨掉：{variance_before} → {variance_after}"
        );
        for y in 0..height as usize {
            for x in half..width as usize {
                assert_eq!(
                    before[y * width as usize + x],
                    planes.r[y * width as usize + x],
                    "蒙版外不应改动（{x},{y}）"
                );
            }
        }
    }

    #[test]
    fn smooth_preserves_chroma() {
        let (width, height) = (48u32, 48u32);
        let mut image = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let noise = if (x + y) % 2 == 0 { 200u8 } else { 230u8 };
                image.put_pixel(x, y, image::Rgba([noise, 170, 150, 255]));
            }
        }
        let mut planes = planes_of(&image);
        let mask = flat_mask(width, height, 1.0);
        apply(
            &mut planes,
            &mask,
            width,
            height,
            &SmoothOptions {
                strength: 100.0,
                detail: 0.0,
                radius: 50.0,
            },
        );
        // 三通道加的是同一个亮度差 → 通道差（色度）保持。
        for index in 0..planes.r.len() {
            let x = index as u32 % width;
            let y = index as u32 / width;
            let pixel = image.get_pixel(x, y);
            let original = pixel.0[0] as f32 / 255.0 - pixel.0[1] as f32 / 255.0;
            let delta = (planes.r[index] - planes.g[index]) - original;
            assert!(delta.abs() < 1.0 / 255.0, "色度不应被改变：{delta}");
        }
    }

    #[test]
    fn suggestion_is_in_range_and_prefers_more_strength_on_texture() {
        let (width, height) = (96u32, 128u32);
        let mut masks = RetouchMasks::default();
        masks.skin = Some(flat_mask(width, height, 1.0));
        masks.face = Some(flat_mask(width, height, 1.0));
        let smooth_image = {
            let mut image = image::RgbaImage::new(width, height);
            for pixel in image.pixels_mut() {
                pixel.0 = [160, 120, 110, 255];
            }
            image
        };
        let textured_image = skin_image(width, height);
        let smooth = suggest(&smooth_image, &masks);
        let textured = suggest(&textured_image, &masks);
        for value in [smooth.strength, smooth.detail, smooth.radius] {
            assert!((0.0..=100.0).contains(&value));
        }
        assert!(
            textured.strength > smooth.strength,
            "纹理越强建议强度应越高：{} vs {}",
            textured.strength,
            smooth.strength
        );
        assert!(textured.texture > smooth.texture);
        assert!(smooth.has_skin_mask);
    }

    #[test]
    fn suggestion_without_masks_still_works() {
        let image = skin_image(64, 64);
        let suggestion = suggest(&image, &RetouchMasks::default());
        assert!(!suggestion.has_skin_mask);
        assert!(suggestion.strength >= 15.0);
        assert!(!suggestion.notes.is_empty(), "应给出兜底说明");
    }
}
