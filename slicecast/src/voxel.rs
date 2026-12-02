//! Референсный рендер: честная вокселизация + марш лучей по объёму.
//!
//! Ничего общего с основным пайплайном (там — аффинная выборка масок и EDT):
//! здесь строится булев объём, луч идёт по вокселям (грубый шаг + уточнение),
//! нормаль — из градиента занятости, AO — реальные лучи по полусфере.
//! Нужен, чтобы отличить артефакты реконструкции от настоящей геометрии.

use rayon::prelude::*;

use crate::Layer;

pub struct Vol {
    pub nx: usize,
    pub ny: usize,
    pub nz: usize,
    pub x0: i32,
    pub y0: i32,
    pub data: Vec<u8>,
}

impl Vol {
    pub fn build(layers: &[Option<Layer>], x0: i32, y0: i32, x1: i32, y1: i32) -> Vol {
        let nx = (x1 - x0) as usize;
        let ny = (y1 - y0) as usize;
        let nz = layers.len();
        let mut data = vec![0u8; nx * ny * nz];
        for (k, l) in layers.iter().enumerate() {
            if let Some(l) = l {
                for yy in 0..l.h {
                    let gy = (l.oy - y0) as usize + yy;
                    let src = yy * l.w;
                    let dst = (k * ny + gy) * nx + (l.ox - x0) as usize;
                    data[dst..dst + l.w].copy_from_slice(&l.mask[src..src + l.w]);
                }
            }
        }
        Vol { nx, ny, nz, x0, y0, data }
    }

    #[inline]
    pub fn occ(&self, i: i32, j: i32, k: i32) -> bool {
        if i < 0 || j < 0 || k < 0 || i >= self.nx as i32 || j >= self.ny as i32 || k >= self.nz as i32 {
            return false;
        }
        self.data[(k as usize * self.ny + j as usize) * self.nx + i as usize] != 0
    }

    /// Нормаль из градиента занятости (центральные разности по 2 вокселя).
    pub fn normal(&self, i: i32, j: i32, k: i32) -> Option<[f32; 3]> {
        let gx = self.occ(i + 1, j, k) as i32 - self.occ(i - 1, j, k) as i32;
        let gy = self.occ(i, j + 1, k) as i32 - self.occ(i, j - 1, k) as i32;
        let gz = self.occ(i, j, k + 1) as i32 - self.occ(i, j, k - 1) as i32;
        let n = [-(gx as f32), -(gy as f32), -(gz as f32)];
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if l < 1e-6 {
            None
        } else {
            Some([n[0] / l, n[1] / l, n[2] / l])
        }
    }
}

pub struct Cam {
    pub center: [f32; 3],
    pub u: [f32; 3],
    pub w: [f32; 3],
    pub d: [f32; 3],
    pub step_mm: f32,
    pub size: usize,
}

pub struct Light {
    pub dir: [f32; 3],
    pub tint: [f32; 3],
    pub power: f32,
    pub spec: f32,
}

#[inline]
fn hash01(x: u32, y: u32) -> f32 {
    let mut h = x.wrapping_mul(0x27d4_eb2d) ^ y.wrapping_mul(0x1656_67b1);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2545_f491);
    h ^= h >> 13;
    (h & 0xffffff) as f32 / 16777216.0
}

#[inline]
fn norm(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    [v[0] / l, v[1] / l, v[2] / l]
}

/// Марш по объёму: грубый шаг, затем уточнение вокруг найденного вокселя.
fn trace(vol: &Vol, o: [f32; 3], d: [f32; 3], tmax: f32, pixel: f32, layer: f32) -> Option<([f32; 3], i32, i32, i32)> {
    let dt = 0.06f32;
    let mut t = 0.0f32;
    while t < tmax {
        let p = [o[0] + d[0] * t, o[1] + d[1] * t, o[2] + d[2] * t];
        let i = (p[0] / pixel).round() as i32 - vol.x0;
        let j = (p[1] / pixel).round() as i32 - vol.y0;
        let k = (p[2] / layer).round() as i32;
        if vol.occ(i, j, k) {
            // уточнение: ищем первую занятую точку на отрезке [t-dt, t]
            let mut tt = (t - dt).max(0.0);
            let fine = dt / 8.0;
            while tt <= t {
                let q = [o[0] + d[0] * tt, o[1] + d[1] * tt, o[2] + d[2] * tt];
                let ii = (q[0] / pixel).round() as i32 - vol.x0;
                let jj = (q[1] / pixel).round() as i32 - vol.y0;
                let kk = (q[2] / layer).round() as i32;
                if vol.occ(ii, jj, kk) {
                    return Some((q, ii, jj, kk));
                }
                tt += fine;
            }
            return Some((p, i, j, k));
        }
        t += dt;
    }
    None
}

pub fn render(vol: &Vol, cam: &Cam, pixel: f32, layer: f32, lights: &[Light], ambient: f32, ao_rays: usize, debug: u32) -> Vec<u8> {
    let size = cam.size;
    let sz = size as f32;
    let lt: Vec<([f32; 3], [f32; 3], f32, f32)> =
        lights.iter().map(|l| (l.dir, l.tint, l.power, l.spec)).collect();
    let tmax = 70.0f32;
    let back = 35.0f32;
    let mut out = vec![0u8; size * size * 3];

    out.par_chunks_mut(size * 3).enumerate().for_each(|(r, row)| {
        let b = r as f32 - sz * 0.5;
        for c in 0..size {
            let a = c as f32 - sz * 0.5;
            let o = [
                cam.center[0] + a * cam.step_mm * cam.u[0] - b * cam.step_mm * cam.w[0] + cam.d[0] * back,
                cam.center[1] + a * cam.step_mm * cam.u[1] - b * cam.step_mm * cam.w[1] + cam.d[1] * back,
                cam.center[2] + a * cam.step_mm * cam.u[2] - b * cam.step_mm * cam.w[2] + cam.d[2] * back,
            ];
            let o3 = c * 3;
            // камера в +d: стартуем перед моделью и идём против d — первым
            // попадается ближняя поверхность, а не дальняя
            let rd = [-cam.d[0], -cam.d[1], -cam.d[2]];
            let hit = trace(vol, o, rd, tmax, pixel, layer);
            let (p, i, j, k) = match hit {
                Some(h) => h,
                None => {
                    row[o3] = 250;
                    row[o3 + 1] = 250;
                    row[o3 + 2] = 252;
                    continue;
                }
            };
            // если градиент нулевой (внутри однородной области) — берём нормаль к камере
            let mut n = vol.normal(i, j, k).unwrap_or(cam.d);
            // нормаль всегда к камере (объёмный градиент может смотреть внутрь)
            if n[0] * cam.d[0] + n[1] * cam.d[1] + n[2] * cam.d[2] < 0.0 {
                n = [-n[0], -n[1], -n[2]];
            }

            // AO: настоящие лучи по полусфере
            let mut t1 = if n[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
            t1 = norm([
                n[1] * t1[2] - n[2] * t1[1],
                n[2] * t1[0] - n[0] * t1[2],
                n[0] * t1[1] - n[1] * t1[0],
            ]);
            let t2 = [n[1] * t1[2] - n[2] * t1[1], n[2] * t1[0] - n[0] * t1[2], n[0] * t1[1] - n[1] * t1[0]];
            let mut blocked = 0.0f32;
            for s in 0..ao_rays {
                let h1 = hash01((c as u32) * 3 + s as u32, (r as u32) * 7 + 1);
                let h2 = hash01((c as u32) * 11 + 5, (r as u32) * 13 + s as u32);
                let phi = h1 * std::f32::consts::TAU;
                let cos_t = (1.0 - h2).sqrt();
                let sin_t = (1.0 - cos_t * cos_t).sqrt();
                let dir = [
                    t1[0] * phi.cos() * sin_t + t2[0] * phi.sin() * sin_t + n[0] * cos_t,
                    t1[1] * phi.cos() * sin_t + t2[1] * phi.sin() * sin_t + n[1] * cos_t,
                    t1[2] * phi.cos() * sin_t + t2[2] * phi.sin() * sin_t + n[2] * cos_t,
                ];
                let start = [p[0] + n[0] * 0.25, p[1] + n[1] * 0.25, p[2] + n[2] * 0.25];
                // короткий марш: 1.2 мм
                let mut dist = 0.25f32;
                let mut hit_ao = false;
                while dist < 1.5 {
                    let q = [
                        start[0] + dir[0] * dist,
                        start[1] + dir[1] * dist,
                        start[2] + dir[2] * dist,
                    ];
                    let ii = (q[0] / pixel).round() as i32 - vol.x0;
                    let jj = (q[1] / pixel).round() as i32 - vol.y0;
                    let kk = (q[2] / layer).round() as i32;
                    if vol.occ(ii, jj, kk) {
                        hit_ao = true;
                        break;
                    }
                    dist += 0.06;
                }
                blocked += if hit_ao { 1.0 } else { 0.0 };
            }
            let occ = if ao_rays == 0 {
                1.0
            } else {
                let a = 1.0 - 0.85 * (blocked / ao_rays as f32);
                0.25 + 0.75 * a
            };

            let col = crate::shade_pixel(n, cam.d, occ, &lt, ambient);
            if debug == 2 {
                let v = (255.0 * k as f32 / vol.nz as f32).clamp(0.0, 255.0) as u8;
                row[o3] = v; row[o3 + 1] = v; row[o3 + 2] = v;
            } else if debug == 1 {
                let v = (occ * 255.0).clamp(0.0, 255.0) as u8;
                row[o3] = v; row[o3 + 1] = v; row[o3 + 2] = v;
            } else {
                for q in 0..3 {
                    row[o3 + q] = (col[q] * occ).clamp(0.0, 255.0) as u8;
                }
            }
        }
    });
    out
}
