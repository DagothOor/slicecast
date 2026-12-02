//! GPU-рендер (wgpu/Vulkan): рейкаст по маскам слоёв, GTAO, затенение.
//!
//! Всё живёт в VRAM: маски слоёв, G-буфер, кадр. Кадр рисуется в текстуру,
//! поэтому батч-режим читает её обратно, а вьюер отдаёт прямо в окно.

use bytemuck::{Pod, Zeroable};
use std::borrow::Cow;

use crate::Layer;

const SHADER: &str = r#"
struct Cam {
    center: vec4<f32>,   // xyz + шаг экрана (мм/пиксель)
    u:      vec4<f32>,   // xyz + размер пикселя маски
    w:      vec4<f32>,   // xyz + высота слоя
    d:      vec4<f32>,   // xyz + nz
    misc:   vec4<f32>,   // ширина, высота, x0, ao
    misc2:  vec4<f32>,   // y0, nx, ny, множитель шага марша
    light_dir:  array<vec4<f32>, 4>,
    light_tint: array<vec4<f32>, 4>,
    light_spec: array<vec4<f32>, 4>,
    params: vec4<f32>,   // ambient, light_count, ao_radius, debug
    taa:    vec4<f32>,   // дрожание x, y, вес кадра, сброс
};

@group(0) @binding(0) var<uniform> cam: Cam;
@group(0) @binding(1) var<storage, read> masks: array<u32>;
@group(0) @binding(2) var<storage, read> rects: array<vec4<i32>>;
@group(0) @binding(3) var<storage, read> offs: array<u32>;
@group(0) @binding(4) var<storage, read_write> g_depth: array<f32>;
@group(0) @binding(5) var<storage, read_write> g_lidx: array<i32>;
@group(0) @binding(6) var<storage, read_write> g_uv: array<vec2<i32>>;
@group(0) @binding(7) var<storage, read_write> g_nrm: array<vec4<f32>>;  // шаг 16 байт, не 12!
@group(0) @binding(8) var<storage, read_write> g_ao: array<f32>;
@group(0) @binding(9) var g_img: texture_storage_2d<rgba8unorm, write>;
// история для временного накопления: rgb в 0..255, a = вес
@group(0) @binding(10) var<storage, read_write> g_hist: array<vec4<f32>>;

fn W() -> i32 { return i32(cam.misc.x); }
fn H() -> i32 { return i32(cam.misc.y); }
fn NZ() -> i32 { return i32(cam.d.w); }

fn mask_at(k: i32, x: i32, y: i32) -> f32 {
    if (k < 0 || k >= NZ()) { return 0.0; }
    let r = rects[k];
    let dx = x - r.x;
    let dy = y - r.y;
    if (dx < 0 || dy < 0 || dx >= r.z || dy >= r.w) { return 0.0; }
    let idx = offs[k] + u32(dy) * u32(r.z) + u32(dx);
    // одна u32 на 32 пикселя: в 8 раз меньше памяти в горячем цикле
    let word = masks[idx >> 5u];
    return f32((word >> (idx & 31u)) & 1u);
}

fn hash01(x: u32, y: u32) -> f32 {
    var h = x * 747796405u ^ y * 2891336453u;
    h = h ^ (h >> 15u);
    h = h * 2246822519u;
    h = h ^ (h >> 13u);
    return f32(h & 0xffffffu) / 16777216.0;
}

// Границы сетки в мировых координатах: x/y — из bbox, z — от 0 до nz*layer.
fn grid_bounds() -> vec4<f32> {
    let p = cam.u.w;
    let nx = cam.misc2.y;
    let ny = cam.misc2.z;
    return vec4<f32>(cam.misc.z * p, cam.misc2.x * p, cam.misc.z * p + nx * p, cam.misc2.x * p + ny * p);
}


// Для самого нижнего слоя «ниже» — это плита, а не пустота: без этого
// у поверхности k=0 пропадает вертикальная составляющая нормали.
fn mask_below(k: i32, x: i32, y: i32) -> f32 {
    if (k <= 0) { return 1.0; }
    return mask_at(k - 1, x, y);
}

fn store_hit(p: u32, k: i32, i: i32, j: i32, t: f32, d: vec3<f32>) {
    g_depth[p] = t;
    g_lidx[p] = k;
    g_uv[p] = vec2<i32>(i, j);
    var gx = 0.0;
    var gy = 0.0;
    var gz = 0.0;
    for (var dk = -1; dk <= 1; dk = dk + 1) {
        for (var e = -1; e <= 1; e = e + 1) {
            gx = gx + mask_at(k + dk, i + 1, j + e) - mask_at(k + dk, i - 1, j + e);
            gy = gy + mask_at(k + dk, i + e, j + 1) - mask_at(k + dk, i + e, j - 1);
        }
    }
    for (var e = -1; e <= 1; e = e + 1) {
        for (var f = -1; f <= 1; f = f + 1) {
            gz = gz + mask_at(k + 1, i + e, j + f) - mask_below(k, i + e, j + f);
        }
    }
    let gn = vec3<f32>(-gx, -gy, -gz);
    var n = vec3<f32>(0.0, 0.0, 1.0);
    if (length(gn) > 1e-6) { n = normalize(gn); }
    if (dot(n, d) < 0.0) { n = -n; }
    g_nrm[p] = vec4<f32>(n, 0.0);
}

fn miss(p: u32) {
    g_depth[p] = -1.0e30;
    g_lidx[p] = -1;
    g_uv[p] = vec2<i32>(-1, -1);
    g_nrm[p] = vec4<f32>(0.0, 0.0, 1.0, 0.0);
}

@compute @workgroup_size(8, 8)
fn cs_ray(@builtin(global_invocation_id) gid: vec3<u32>) {
    let w = W();
    let h = H();
    if (i32(gid.x) >= w || i32(gid.y) >= h) { return; }
    let p = u32(gid.y) * u32(w) + u32(gid.x);
    // субпиксельное дрожание: кадры накапливаются, кромки сглаживаются
    let a = f32(gid.x) - f32(w) * 0.5 + cam.taa.x;
    let b = f32(gid.y) - f32(h) * 0.5 + cam.taa.y;
    let d = cam.d.xyz;
    let o = cam.center.xyz + a * cam.center.w * cam.u.xyz - b * cam.center.w * cam.w.xyz;
    let pixel = cam.u.w;
    let layer = cam.w.w;
    let total = NZ();

    let bb = grid_bounds();
    let zmax = f32(total) * layer;

    // пересечение луча с bbox (слэб-тест)
    var t0 = -1.0e30;
    var t1 = 1.0e30;
    if (abs(d.x) < 1e-9) {
        if (o.x < bb.x || o.x > bb.z) { miss(p);
            return; }
    } else {
        let ta = (bb.x - o.x) / d.x;
        let tb = (bb.z - o.x) / d.x;
        t0 = max(t0, min(ta, tb));
        t1 = min(t1, max(ta, tb));
    }
    if (abs(d.y) < 1e-9) {
        if (o.y < bb.y || o.y > bb.w) { miss(p);
            return; }
    } else {
        let ta = (bb.y - o.y) / d.y;
        let tb = (bb.w - o.y) / d.y;
        t0 = max(t0, min(ta, tb));
        t1 = min(t1, max(ta, tb));
    }
    if (abs(d.z) < 1e-9) {
        if (o.z < 0.0 || o.z > zmax) { miss(p);
            return; }
    } else {
        let ta = (0.0 - o.z) / d.z;
        let tb = (zmax - o.z) / d.z;
        t0 = max(t0, min(ta, tb));
        t1 = min(t1, max(ta, tb));
    }
    if (t0 > t1) { miss(p);
            return; }

    // идём ОТ камеры: старт на дальнем конце (t1) и шаг против d,
    // иначе первым ловится дальняя поверхность
    let dir = -d;
    let start = o + t1 * d;
    // Обход как в референсе: шаг вдоль луча, затем уточнение внутри шага —
    // без него первая занятая точка уезжает на воксель вглубь, и на ступеньках
    // подложки крышка подменяется боковой гранью (чёрная полоса).
    let step = layer * 0.5 * max(cam.misc2.w, 0.05);
    let inv_pixel = 1.0 / pixel;
    let inv_layer = 1.0 / layer;
    // инкрементальный сдвиг точки: без умножений на t на каждом шаге
    var q = o + t1 * d;
    let dq = -d * step;
    var t = t1;
    // метаданные слоя переиспользуются: два шага подряд обычно в одном слое
    var prev_k = -1000000;
    var rect = vec4<i32>(0, 0, 0, 0);
    var off = 0u;
    for (var it = 0; it < 8192; it = it + 1) {
        if (t < t0) { break; }
        let i = i32(round(q.x * inv_pixel));
        let j = i32(round(q.y * inv_pixel));
        let k = i32(round(q.z * inv_layer));
        if (k >= 0 && k < total) {
            if (k != prev_k) {
                rect = rects[k];
                off = offs[k];
                prev_k = k;
            }
            let dx = i - rect.x;
            let dy = j - rect.y;
            if (dx >= 0 && dy >= 0 && dx < rect.z && dy < rect.w) {
                let idx = off + u32(dy) * u32(rect.z) + u32(dx);
                if (((masks[idx >> 5u] >> (idx & 31u)) & 1u) == 1u) {
                    let fine = step / 8.0;
                    var tt = max(t - step, t0);
                    for (var s2 = 0; s2 < 8; s2 = s2 + 1) {
                        let q2 = o + tt * d;
                        let i2 = i32(round(q2.x * inv_pixel));
                        let j2 = i32(round(q2.y * inv_pixel));
                        let k2 = i32(round(q2.z * inv_layer));
                        if (k2 >= 0 && k2 < total && mask_at(k2, i2, j2) > 0.5) {
                            store_hit(p, k2, i2, j2, tt, d);
                            return;
                        }
                        tt = tt + fine;
                    }
                    store_hit(p, k, i, j, t, d);
                    return;
                }
            }
        }
        t = t - step;
        q = q + dq;
    }
    miss(p);
    return;
}

@compute @workgroup_size(8, 8)
fn cs_ao(@builtin(global_invocation_id) gid: vec3<u32>) {
    // фон не затеняется: AO для него не нужен (экономит ~3/4 работы прохода)
    let wa = i32(cam.misc.x);
    let ha = i32(cam.misc.y);
    if (i32(gid.x) < wa && i32(gid.y) < ha) {
        let pa = u32(gid.y) * u32(wa) + u32(gid.x);
        if (g_lidx[pa] < 0) {
            g_ao[pa] = 1.0;
            return;
        }
    }
    // radius <= 0: AO отключён (для замеров и быстрого превью)
    if (cam.params.z <= 0.0) {
        let w0 = i32(cam.misc.x);
        let h0 = i32(cam.misc.y);
        if (i32(gid.x) < w0 && i32(gid.y) < h0) {
            let p0 = u32(gid.y) * u32(w0) + u32(gid.x);
            g_ao[p0] = 1.0;
        }
        return;
    }
    let w = W();
    let h = H();
    if (i32(gid.x) >= w || i32(gid.y) >= h) { return; }
    let p = u32(gid.y) * u32(w) + u32(gid.x);
    let strength = cam.misc.w;
    if (strength <= 0.001 || g_depth[p] < -1.0e29) {
        g_ao[p] = 1.0;
        return;
    }
    // GTAO (Jimenez 2016): поиск горизонтов по срезам + интеграл косинуса.
    // Глубина — расстояние вдоль луча в мм, больше = ближе к камере.
    let d0 = g_depth[p];
    let mm = cam.center.w;
    let radius_mm = cam.params.z;
    let radius_px = max(radius_mm / mm, 1.5);
    let rot = hash01(gid.x, gid.y) * 3.14159265;

    let slices = 6;
    let steps = 8;
    var vis = 0.0;
    let cx = f32(gid.x);
    let cy = f32(gid.y);

    for (var s = 0; s < slices; s = s + 1) {
        let ang = rot + f32(s) * 3.14159265 / f32(slices);
        let dir = vec2<f32>(cos(ang), sin(ang));
        var h1 = -1.5707963;
        var h2 = -1.5707963;
        for (var i = 1; i <= steps; i = i + 1) {
            let rp = radius_px * (f32(i) / f32(steps));
            let lat = rp * mm;
            // срез в обе стороны от пикселя
            let c1 = cx + dir.x * rp;
            let r1 = cy + dir.y * rp;
            if (c1 >= 0.0 && c1 < f32(w) && r1 >= 0.0 && r1 < f32(h)) {
                let j = u32(r1) * u32(w) + u32(c1);
                if (g_depth[j] > -1.0e29) {
                    let dz = g_depth[j] - d0;
                    // дальние перекрыватели дают меньший вклад, иначе AO превращается
                    // в «тень от вспышки» позади объекта
                    let fall = 1.0 - (rp / radius_px) * (rp / radius_px);
                    h1 = max(h1, atan2(dz, lat) * fall);
                }
            }
            let c2 = cx - dir.x * rp;
            let r2 = cy - dir.y * rp;
            if (c2 >= 0.0 && c2 < f32(w) && r2 >= 0.0 && r2 < f32(h)) {
                let j = u32(r2) * u32(w) + u32(c2);
                if (g_depth[j] > -1.0e29) {
                    let dz = g_depth[j] - d0;
                    let fall = 1.0 - (rp / radius_px) * (rp / radius_px);
                    h2 = max(h2, atan2(dz, lat) * fall);
                }
            }
        }
        // интеграл по косинусу для среза: 1 - 0.5*(sin h1 + sin h2), диапазон 0..2
        vis = vis + (1.0 - 0.5 * (sin(h1) + sin(h2)));
    }

    // h = 0 (плоская поверхность) даёт 1.0 — «открыто»; отрицательные h обрезаем
    let v = clamp(vis / f32(slices), 0.0, 1.0);
    // контраст: мелкие перекрытия почти не темнят, тесные контакты темнят сильно
    g_ao[p] = 1.0 - strength * pow(1.0 - v, 1.8);
}

fn shade_pixel(n: vec3<f32>, vd: vec3<f32>, occ: f32) -> vec3<f32> {
    let base = vec3<f32>(150.0, 166.0, 186.0);
    let ambient = cam.params.x;
    let sky = 0.68 + 0.32 * clamp(n.z, -1.0, 1.0);
    var col = base * ambient * sky;
    let head = max(dot(n, vd), 0.0) * 0.30;
    col = col + head * vec3<f32>(0.92, 0.95, 1.00) * base;
    let count = i32(cam.params.y);
    for (var i = 0; i < count; i = i + 1) {
        let ld = cam.light_dir[i].xyz;
        let tint = cam.light_tint[i].xyz;
        let power = cam.light_tint[i].w;
        let specp = cam.light_spec[i].x;
        let ndl = max(dot(n, ld), 0.0);
        col = col + ndl * power * tint * base;
        let hv = normalize(ld + vd);
        let ndh = max(dot(n, hv), 0.0);
        let sp = pow(ndh, 28.0) * specp * 255.0;
        col = col + sp * tint;
    }
    return col * occ;
}

@compute @workgroup_size(8, 8)
fn cs_shade(@builtin(global_invocation_id) gid: vec3<u32>) {
    let w = W();
    let h = H();
    if (i32(gid.x) >= w || i32(gid.y) >= h) { return; }
    let p = u32(gid.y) * u32(w) + u32(gid.x);
    var rgb = vec3<f32>(255.0, 255.0, 255.0);
    var alpha = 0.0;
    if (cam.params.w > 0.5) {
        var v = 0.0;
        let dm = cam.params.w;
        if (g_lidx[p] >= 0) {
            if (dm < 1.5) { v = 255.0 * f32(g_lidx[p]) / f32(NZ()); }
            else if (dm < 2.5) { v = 255.0; }
            else if (dm < 3.5) { v = 255.0 * abs(g_nrm[p].z); }
            else if (dm < 4.5) { v = 127.0 + 127.0 * g_nrm[p].z; }
            else { v = 255.0 * g_ao[p]; }
        }
        rgb = vec3<f32>(v, v, v);
    } else if (g_lidx[p] >= 0) {
        // подавление шума AO: среднее по 5x5 только в пределах той же поверхности
        let d0 = g_depth[p];
        var ssum = 0.0;
        var wsum = 0.0;
        for (var dy = -2; dy <= 2; dy = dy + 1) {
            for (var dx = -2; dx <= 2; dx = dx + 1) {
                let xx = i32(gid.x) + dx;
                let yy = i32(gid.y) + dy;
                if (xx < 0 || yy < 0 || xx >= w || yy >= h) { continue; }
                let j = u32(yy) * u32(w) + u32(xx);
                let dz = abs(g_depth[j] - d0);
                if (dz > 0.4) { continue; }
                let wgt = 1.0 / (1.0 + dz * dz * 16.0);
                ssum = ssum + g_ao[j] * wgt;
                wsum = wsum + wgt;
            }
        }
        let occ = select(g_ao[p], ssum / wsum, wsum > 1e-4);
        rgb = shade_pixel(g_nrm[p].xyz, cam.d.xyz, occ);
        alpha = 1.0;
    }
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(255.0));
    // временное накопление: двигаясь — показываем кадр как есть,
    // стоя — подмешиваем новые дрожащие кадры
    let hist = g_hist[p];
    let wgt = select(clamp(cam.taa.z, 0.0, 1.0), 1.0, cam.taa.w > 0.5);
    // цвет и покрытие копятся одинаково: кромка силуэта получает ту же AA
    var acc = select(mix(hist.rgb, rgb, wgt), rgb, cam.taa.w > 0.5);
    var cov = select(mix(hist.a, alpha, wgt), alpha, cam.taa.w > 0.5);
    if (cam.taa.w > 0.5 || wgt >= 1.0) { acc = rgb; cov = alpha; }
    g_hist[p] = vec4<f32>(acc, cov);
    textureStore(g_img, vec2<i32>(gid.xy), vec4<f32>(acc / 255.0, clamp(cov, 0.0, 1.0)));
}
"#;

const BLIT: &str = r#"
@group(0) @binding(9) var src: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0), vec2<f32>(-1.0, 1.0), vec2<f32>(3.0, 1.0)
    );
    return vec4<f32>(p[i], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = vec2<i32>(i32(pos.x), i32(pos.y));
    return textureLoad(src, uv, 0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CamUniform {
    center: [f32; 4],
    u: [f32; 4],
    w: [f32; 4],
    d: [f32; 4],
    misc: [f32; 4],
    misc2: [f32; 4],
    light_dir: [[f32; 4]; 4],
    light_tint: [[f32; 4]; 4],
    light_spec: [[f32; 4]; 4],
    params: [f32; 4],
    taa: [f32; 4],
}

pub struct Gpu {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    ray: wgpu::ComputePipeline,
    ao: wgpu::ComputePipeline,
    shade: wgpu::ComputePipeline,
    bgl: wgpu::BindGroupLayout,
    blit_bgl: wgpu::BindGroupLayout,
}

pub struct PackedLayers {
    pub words: Vec<u32>,
    pub rects: Vec<[i32; 4]>,
    pub offs: Vec<u32>,
    pub nz: usize,
}

#[derive(Clone)]
pub struct GpuCam {
    pub center: [f32; 3],
    pub u: [f32; 3],
    pub w: [f32; 3],
    pub d: [f32; 3],
    pub step_mm: f32,
    pub pixel: f32,
    pub layer_h: f32,
    pub size: usize,
    pub x0: i32,
    pub y0: i32,
    pub nx: i32,
    pub ny: i32,
    pub ao: f32,
    pub step_mult: f32,
    /// x,y — дрожание в пикселях, z — вес нового кадра, w — сброс истории
    pub taa: [f32; 4],
    pub ao_radius: f32,
    pub ambient: f32,
    pub debug: f32,
    pub lights: Vec<([f32; 3], [f32; 3], f32, f32)>,
}

/// Кадровый буфер в VRAM: текстура результата + G-буфер + bind group.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub view: wgpu::TextureView,
    pub bind: wgpu::BindGroup,
    _uni: wgpu::Buffer,
    _masks: wgpu::Buffer,
    _rects: wgpu::Buffer,
    _offs: wgpu::Buffer,
    _depth: wgpu::Buffer,
    _lidx: wgpu::Buffer,
    _uv: wgpu::Buffer,
    _nrm: wgpu::Buffer,
    _ao: wgpu::Buffer,
    _hist: wgpu::Buffer,
    _tex: wgpu::Texture,
}

impl Gpu {
    pub fn new() -> Option<Gpu> {
        let inst = wgpu::Instance::default();
        let adapter = match pollster::block_on(inst.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        })) {
            Some(a) => a,
            None => {
                crate::note!("GPU: no adapter (Vulkan unavailable to this process)");
                return None;
            }
        };
        let (device, queue) = match pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("slicecast"),
                required_features: wgpu::Features::empty(),
                required_limits: adapter.limits(),
                memory_hints: wgpu::MemoryHints::default(),
            },
            None,
        )) {
            Ok(v) => v,
            Err(e) => {
                crate::note!("GPU: device creation failed: {e}");
                return None;
            }
        };

        {
            let info = adapter.get_info();
            crate::note!("GPU: {} ({:?}, {:?})", info.name, info.backend, info.device_type);
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("slicecast"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
        });

        let buf = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("slicecast bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                buf(1, true),
                buf(2, true),
                buf(3, true),
                buf(4, false),
                buf(5, false),
                buf(6, false),
                buf(7, false),
                buf(8, false),
                wgpu::BindGroupLayoutEntry {
                    binding: 9,
                    visibility: wgpu::ShaderStages::COMPUTE | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                buf(10, false), // история накопления
            ],
        });

        let blit_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 9,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&bgl],
            push_constant_ranges: &[],
        });
        let mk = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };

        Some(Gpu {
            ray: mk("cs_ray"),
            ao: mk("cs_ao"),
            shade: mk("cs_shade"),
            device,
            queue,
            bgl,
            blit_bgl,
            adapter,
            instance: inst,
        })
    }

    /// Создать кадр нужного размера и залить в него слои.
    pub fn frame(&self, packed: &PackedLayers, width: u32, height: u32) -> Frame {
        let d = &self.device;
        let q = &self.queue;
        let n = (width as u64) * (height as u64);

        let tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("frame"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());

        let uni = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("uni"),
            size: std::mem::size_of::<CamUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let masks = storage(d, q, bytemuck::cast_slice(&packed.words));
        let rects = storage(d, q, bytemuck::cast_slice(&packed.rects));
        let offs = storage(d, q, bytemuck::cast_slice(&packed.offs));
        let depth = storage_bytes(d, n * 4);
        let lidx = storage_bytes(d, n * 4);
        let uv = storage_bytes(d, n * 8);
        let nrm = storage_bytes(d, n * 16);
        let ao = storage_bytes(d, n * 4);
        // история накопления: vec4<f32> на пиксель
        let hist = storage_bytes(d, n * 16);

        let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uni.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: masks.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: rects.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: offs.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: depth.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 5, resource: lidx.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 6, resource: uv.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 7, resource: nrm.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 8, resource: ao.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 9, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 10, resource: hist.as_entire_binding() },
            ],
        });

        Frame {
            width, height, view, bind,
            _uni: uni, _masks: masks, _rects: rects, _offs: offs,
            _depth: depth, _lidx: lidx, _uv: uv, _nrm: nrm, _ao: ao, _hist: hist, _tex: tex,
        }
    }

    /// Один кадр: рейкаст → AO → затенение в текстуру кадра.
    pub fn draw(&self, fb: &Frame, cam: &GpuCam, packed: &PackedLayers) {
        let mut uni = CamUniform {
            center: [cam.center[0], cam.center[1], cam.center[2], cam.step_mm],
            u: [cam.u[0], cam.u[1], cam.u[2], cam.pixel],
            w: [cam.w[0], cam.w[1], cam.w[2], cam.layer_h],
            d: [cam.d[0], cam.d[1], cam.d[2], packed.nz as f32],
            misc: [fb.width as f32, fb.height as f32, cam.x0 as f32, cam.ao],
            misc2: [cam.y0 as f32, cam.nx as f32, cam.ny as f32, cam.step_mult],
            light_dir: [[0.0; 4]; 4],
            light_tint: [[0.0; 4]; 4],
            light_spec: [[0.0; 4]; 4],
            params: [cam.ambient, cam.lights.len() as f32, cam.ao_radius, cam.debug],
            taa: cam.taa,
        };
        for (i, l) in cam.lights.iter().take(4).enumerate() {
            uni.light_dir[i] = [l.0[0], l.0[1], l.0[2], 0.0];
            uni.light_tint[i] = [l.1[0], l.1[1], l.1[2], l.2];
            uni.light_spec[i] = [l.3, 0.0, 0.0, 0.0];
        }
        self.queue.write_buffer(&fb._uni, 0, bytemuck::bytes_of(&uni));

        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let gx = (fb.width + 7) / 8;
        let gy = (fb.height + 7) / 8;
        for pipe in [&self.ray, &self.ao, &self.shade] {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, &fb.bind, &[]);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        self.queue.submit(Some(enc.finish()));
    }

    /// Прочитать кадр в RGBA: альфа нужна для миниатюр с прозрачным фоном.
    pub fn read_back_rgba(&self, fb: &Frame) -> Vec<u8> {
        let row = (fb.width * 4 + 255) / 256 * 256;
        let size = (row * fb.height) as u64;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback rgba"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &fb._tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &buf,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(fb.height),
                },
            },
            wgpu::Extent3d { width: fb.width, height: fb.height, depth_or_array_layers: 1 },
        );
        self.queue.submit(Some(enc.finish()));
        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        self.device.poll(wgpu::Maintain::Wait);
        let _ = rx.recv();
        let out = {
            let data = slice.get_mapped_range();
            let mut rgba = vec![0u8; (fb.width * fb.height * 4) as usize];
            for y in 0..fb.height {
                for x in 0..fb.width {
                    let i = (y * row + x * 4) as usize;
                    let o = ((y * fb.width + x) * 4) as usize;
                    rgba[o] = data[i];
                    rgba[o + 1] = data[i + 1];
                    rgba[o + 2] = data[i + 2];
                    rgba[o + 3] = data[i + 3];
                }
            }
            rgba
        };
        buf.unmap();
        out
    }

    /// Дождаться выполнения всех отправленных команд (для замеров).
    pub fn gpu_wait(&self) {
        self.device.poll(wgpu::Maintain::Wait);
    }

    /// Батч-режим: прочитать кадр из текстуры в RGB.
    pub fn read_back(&self, fb: &Frame) -> Vec<u8> {
        let row = (fb.width * 4 + 255) / 256 * 256;
        let size = (row * fb.height) as u64;
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &fb._tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &buf,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(fb.height),
                },
            },
            wgpu::Extent3d { width: fb.width, height: fb.height, depth_or_array_layers: 1 },
        );
        self.queue.submit(Some(enc.finish()));

        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        self.device.poll(wgpu::Maintain::Wait);
        let _ = rx.recv();
        let out = {
            let data = slice.get_mapped_range();
            let mut rgb = vec![0u8; (fb.width * fb.height * 3) as usize];
            for y in 0..fb.height {
                for x in 0..fb.width {
                    let i = (y * row + x * 4) as usize;
                    let o = ((y * fb.width + x) * 3) as usize;
                    rgb[o] = data[i];
                    rgb[o + 1] = data[i + 1];
                    rgb[o + 2] = data[i + 2];
                }
            }
            rgb
        };
        buf.unmap();
        out
    }

    /// Пайплайн вывода текстуры кадра в окно.
    pub fn blit_pipeline(&self, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(BLIT)),
        });
        let layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&self.blit_bgl],
            push_constant_ranges: &[],
        });
        self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("blit"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        })
    }
}

pub fn pack_layers(layers: &[Option<Layer>]) -> PackedLayers {
    let mut data = Vec::new();
    let mut rects = Vec::with_capacity(layers.len());
    let mut offs = Vec::with_capacity(layers.len());
    for l in layers {
        match l {
            Some(l) => {
                rects.push([l.ox, l.oy, l.w as i32, l.h as i32]);
                offs.push(data.len() as u32);
                data.extend_from_slice(&l.mask);
            }
            None => {
                rects.push([0, 0, 0, 0]);
                offs.push(0);
            }
        }
    }
    let mut words = vec![0u32; (data.len() + 31) / 32];
    for (i, b) in data.iter().enumerate() {
        if *b != 0 {
            words[i / 32] |= 1u32 << (i % 32);
        }
    }
    PackedLayers { words, rects, offs, nz: layers.len() }
}

fn storage(device: &wgpu::Device, queue: &wgpu::Queue, data: &[u8]) -> wgpu::Buffer {
    let size = if data.is_empty() { 4 } else { data.len() as u64 };
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    if !data.is_empty() {
        queue.write_buffer(&buf, 0, data);
    }
    buf
}

fn storage_bytes(device: &wgpu::Device, bytes: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl Gpu {
    pub fn blit_bind(&self, view: &wgpu::TextureView) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit bind"),
            layout: &self.blit_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 9,
                resource: wgpu::BindingResource::TextureView(view),
            }],
        })
    }
}
