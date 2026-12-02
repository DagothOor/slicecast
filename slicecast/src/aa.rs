//! Морфологическое сглаживание кромок (ядро SMAA без таблицы площадей).
//!
//! SMAA: сначала кромки по яркости, затем для каждой кромки ищется её длина вдоль
//! линии, и из длины считается покрытие. Классический SMAA берёт покрытие из
//! предпосчитанной area-текстуры; здесь оно считается формулой на месте.

use rayon::prelude::*;

const THRESHOLD: f32 = 0.05; // чувствительность к перепаду яркости
const MAX_LEN: usize = 12; // до какой длины ищем кромку
const STRENGTH: f32 = 0.9;

fn luma_map(pix: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut l = vec![0f32; w * h];
    l.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let i = (y * w + x) * 3;
            row[x] = 0.2126 * pix[i] + 0.7152 * pix[i + 1] + 0.0722 * pix[i + 2];
        }
    });
    l
}

fn pass(src: &[f32], w: usize, h: usize) -> Vec<f32> {
    let l = luma_map(src, w, h);
    let at = |x: isize, y: isize| -> f32 {
        let xx = x.clamp(0, w as isize - 1) as usize;
        let yy = y.clamp(0, h as isize - 1) as usize;
        l[yy * w + xx]
    };

    let mut out = vec![0f32; w * h * 3];
    out.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let (xi, yi) = (x as isize, y as isize);
            let c = at(xi, yi);
            let dx = (at(xi + 1, yi) - at(xi - 1, yi)).abs();
            let dy = (at(xi, yi + 1) - at(xi, yi - 1)).abs();
            let g = dx.max(dy);

            let mut blend = 0f32;
            let mut vertical = true;
            if g > THRESHOLD {
                // кромка вертикальная (перепад по X) — сглаживаем по X, и наоборот
                vertical = dx >= dy;
                let (ax, ay) = if vertical { (0isize, 1isize) } else { (1isize, 0isize) };
                // длина кромки в обе стороны вдоль её направления
                let mut len = 1usize;
                while len < MAX_LEN && (at(xi + ax * len as isize, yi + ay * len as isize) - c).abs() > THRESHOLD {
                    len += 1;
                }
                let mut len2 = 1usize;
                while len2 < MAX_LEN
                    && (at(xi - ax * len2 as isize, yi - ay * len2 as isize) - c).abs() > THRESHOLD
                {
                    len2 += 1;
                }
                let total = (len + len2 - 1).min(MAX_LEN) as f32 / MAX_LEN as f32;
                // короткая кромка (ступенька) сглаживается сильно, длинная прямая — почти нет
                blend = STRENGTH * 0.5 * (1.0 - total);
                // на совсем мягких местах не трогаем
                blend *= ((g - THRESHOLD) / 0.15).min(1.0);
            }

            for ch in 0..3 {
                let v = src[(y * w + x) * 3 + ch];
                let res = if blend > 0.0 {
                    let avg = if vertical {
                        (src[(y * w + x.saturating_sub(1)) * 3 + ch]
                            + src[(y * w + (x + 1).min(w - 1)) * 3 + ch])
                            * 0.5
                    } else {
                        (src[((y.saturating_sub(1)) * w + x) * 3 + ch]
                            + src[((y + 1).min(h - 1) * w + x) * 3 + ch])
                            * 0.5
                    };
                    v * (1.0 - blend) + avg * blend
                } else {
                    v
                };
                row[x * 3 + ch] = res;
            }
        }
    });
    out
}

/// `passes` — сколько раз применить (2 обычно достаточно).
pub fn apply(rgb: &[u8], w: usize, h: usize, passes: usize) -> Vec<u8> {
    if passes == 0 {
        return rgb.to_vec();
    }
    let mut src: Vec<f32> = rgb.iter().map(|&v| v as f32 / 255.0).collect();
    for _ in 0..passes {
        src = pass(&src, w, h);
    }
    src.iter().map(|&v| (v.clamp(0.0, 1.0) * 255.0).round() as u8).collect()
}
