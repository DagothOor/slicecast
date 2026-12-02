//! Генерация миниатюры для Проводника: `--thumb <файл> <out.png> [--thumb-size N]`.
//! Результат кэшируется рядом: если out.png новее исходника, работа не повторяется.

use std::path::{Path, PathBuf};

use crate::gpu::{self, Gpu, GpuCam};
use crate::layers;

const DEFAULT_SIZE: u32 = 320;

/// Внутренний кадр не больше этого: при 1024 px и ssaa=8 иначе получается
/// 8192², а буферы G-буфера весят гигабайты.
const MAX_INTERNAL: u32 = 2048;

pub fn run(src: &Path, out: &Path, size: u32, ssaa: u32, aa: u32, aa_before: bool, taa: u32) -> Result<(), String> {
    // кэш: миниатюра новее файла
    if let (Ok(a), Ok(b)) = (std::fs::metadata(out), std::fs::metadata(src)) {
        if let (Ok(ta), Ok(tb)) = (a.modified(), b.modified()) {
            if ta >= tb {
                return Ok(());
            }
        }
    }
    let size = size.clamp(64, 1024);

    let packed = match prepare(src) {
        Ok(p) => p,
        Err(e) => {
            // запасной путь: встроенное превью из файла (мгновенно)
            if let Ok(p) = embedded(src) {
                if let Some(dir) = out.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::copy(&p, out);
                return Ok(());
            }
            return Err(e);
        }
    };
    let tg = std::time::Instant::now();
    let g = Gpu::new().ok_or("GPU not found")?;
    crate::note!("    GPU init: {:.1} s", tg.elapsed().as_secs_f32());
    let rgba = render_with(&g, packed, size, ssaa, taa.max(1))?;
    if let Some(p) = out.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    crate::write_png_rgba(out, size as usize, size as usize, &rgba)
}

fn render(dir: &Path, size: u32, ssaa: u32, aa: u32, aa_before: bool) -> Result<Vec<u8>, String> {
    let packed = prepare(dir)?;
    let tg = std::time::Instant::now();
    let g = Gpu::new().ok_or("GPU not found")?;
    crate::note!("    GPU init: {:.1} s", tg.elapsed().as_secs_f32());
    render_with(&g, packed, size, ssaa, 16)
}

/// Подготовка масок (без GPU): прореживание и упаковка.
pub fn prepare(src: &Path) -> Result<layers::Packed, String> {
    // нарезанный файл разбираем сами: без UVtools и без промежуточных PNG
    if src.is_file() && crate::anycubic::sniff(src) {
        let t0 = std::time::Instant::now();
        let packed = crate::anycubic::pack_stream(src, 1600)?;
        crate::note!(
            "    native: {:.1} s, {} layers, step {}, downsample {}x, {:.1} MB",
            t0.elapsed().as_secs_f32(),
            packed.rects.len(),
            packed.step,
            packed.factor,
            packed.words.len() as f32 * 4.0 / 1e6
        );
        return Ok(packed);
    }
    let dir = if src.is_dir() {
        src.to_path_buf()
    } else {
        layers::extract_sliced(src)?
    };
    let files = crate::find_layers(&dir).map_err(|e| format!("{e}"))?;
    let nz = files.len();
    let factor = if nz <= 800 { 1 } else if nz <= 2000 { 2 } else { 4 };
    let t0 = std::time::Instant::now();
    let packed = layers::pack_scaled(&dir, factor, 1600)?;
    crate::note!(
        "    pack: {:.1} s, {} layers, step {}, downsample {}x, {:.1} MB",
        t0.elapsed().as_secs_f32(),
        packed.nz,
        packed.step,
        packed.factor,
        packed.words.len() as f32 * 4.0 / 1e6
    );
    Ok(packed)
}

/// Рендер миниатюры на уже созданном устройстве (воркер переиспользует его).
pub fn render_with(g: &Gpu, packed: layers::Packed, size: u32, ssaa: u32, taa: u32) -> Result<Vec<u8>, String> {
    let size = size.clamp(64, 1024);
    let pixel = 0.05 * packed.factor as f32;
    let layer_h = 0.05 * packed.step as f32;
    let (x0, y0) = (packed.x0, packed.y0);
    let (nx, ny) = (packed.nx, packed.ny);
    let cx = (x0 as f32 + nx as f32 * 0.5) * pixel;
    let cy = (y0 as f32 + ny as f32 * 0.5) * pixel;
    let cz = packed.nz as f32 * layer_h * 0.5;
    let (dx, dy, dz) = (nx as f32 * pixel, ny as f32 * pixel, packed.nz as f32 * layer_h);

    let eff = (MAX_INTERNAL / size).clamp(1, ssaa.clamp(1, 8));
    let ssaa = eff;
    let big = size * eff;

    let (az, el) = (35.0f32.to_radians(), 22.0f32.to_radians());
    let d = [el.cos() * az.cos(), el.cos() * az.sin(), el.sin()];
    let u = [-az.sin(), az.cos(), 0.0];
    let w = [
        d[1] * u[2] - d[2] * u[1],
        d[2] * u[0] - d[0] * u[2],
        d[0] * u[1] - d[1] * u[0],
    ];

    // проекция габарита модели на экранные оси: так значок заполняется,
    // а не остаётся мелким пятном в центре
    let center = [cx, cy, cz];
    let (hx, hy, hz) = (dx * 0.5, dy * 0.5, dz * 0.5);
    let (mut umin, mut umax) = (f32::MAX, f32::MIN);
    let (mut wmin, mut wmax) = (f32::MAX, f32::MIN);
    for sx in [-1.0f32, 1.0] {
        for sy in [-1.0f32, 1.0] {
            for sz in [-1.0f32, 1.0] {
                let p = [center[0] + sx * hx, center[1] + sy * hy, center[2] + sz * hz];
                let rel = [p[0] - center[0], p[1] - center[1], p[2] - center[2]];
                let pu = rel[0] * u[0] + rel[1] * u[1] + rel[2] * u[2];
                let pw = rel[0] * w[0] + rel[1] * w[1] + rel[2] * w[2];
                umin = umin.min(pu); umax = umax.max(pu);
                wmin = wmin.min(pw); wmax = wmax.max(pw);
            }
        }
    }
    let span = ((umax - umin) / big as f32).max((wmax - wmin) / big as f32);
    let step = span * 1.02;

    // устройство уже создано снаружи: в воркере оно переиспользуется
    let gpu_packed = gpu::PackedLayers {
        words: packed.words,
        rects: packed.rects,
        offs: packed.offs,
        nz: packed.nz,
    };
    let fb = g.frame(&gpu_packed, big, big);
    let cam = GpuCam {
        center: [cx, cy, cz],
        u,
        w,
        d,
        step_mm: step,
        pixel,
        layer_h,
        size: big as usize,
        x0,
        y0,
        nx,
        ny,
        ao: 0.6,
        step_mult: 1.0,
        taa: [0.0, 0.0, 1.0, 1.0],
        ao_radius: 1.2,
        ambient: 0.24,
        debug: 0.0,
        lights: vec![
            ([0.38, 0.22, 0.45], [1.0, 0.98, 0.94], 0.62, 0.55),
            ([-0.45, 0.35, 0.30], [0.85, 0.90, 1.0], 0.28, 0.20),
        ],
    };
    // накопление: N дрожащих кадров дешевле, чем SSAA в 8 раз
    let frames = taa.max(1);
    for i in 0..frames {
        let mut c2 = cam.clone();
        c2.taa = [
            halton(i + 1, 2) - 0.5,
            halton(i + 1, 3) - 0.5,
            1.0 / (i as f32 + 1.0),
            if i == 0 { 1.0 } else { 0.0 },
        ];
        g.draw(&fb, &c2, &gpu_packed);
    }
    g.gpu_wait();
    let big_rgba = g.read_back_rgba(&fb);
    // SSAA усредняет и альфу, поэтому кромка силуэта остаётся гладкой
    Ok(crate::downsample_rgba(&big_rgba, big as usize, ssaa as usize))
}

fn bbox(l: &[Option<crate::Layer>]) -> (i32, i32, i32, i32) {
    let mut bb = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for l in l.iter().flatten() {
        bb.0 = bb.0.min(l.ox);
        bb.1 = bb.1.min(l.oy);
        bb.2 = bb.2.max(l.ox + l.w as i32);
        bb.3 = bb.3.max(l.oy + l.h as i32);
    }
    if bb.2 <= bb.0 { (0, 0, 1, 1) } else { bb }
}

/// Встроенное превью: UVtoolsCmd extract ... -c Thumbnails
fn embedded(src: &Path) -> Result<PathBuf, String> {
    if src.is_dir() {
        return Err("нет файла".into());
    }
    let tmp = std::env::temp_dir().join(format!("slicecast-thumb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let ok = std::process::Command::new(
        std::env::var("UVTOOLS_CMD").unwrap_or_else(|_| "UVtoolsCmd.exe".into()),
    )
    .arg("extract")
    .arg(src)
    .arg(&tmp)
    .arg("-c")
    .arg("Thumbnails")
    .output()
    .map(|o| o.status.success())
    .unwrap_or(false);
    if !ok {
        return Err("нет встроенного превью".into());
    }
    let mut best: Option<(u64, PathBuf)> = None;
    for e in std::fs::read_dir(&tmp).map_err(|e| e.to_string())?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("png") {
            let n = e.metadata().map(|m| m.len()).unwrap_or(0);
            if best.as_ref().map(|(b, _)| n > *b).unwrap_or(true) {
                best = Some((n, p));
            }
        }
    }
    best.map(|(_, p)| p).ok_or_else(|| "превью не найдено".to_string())
}

// ───────────────────────── воркер для Проводника ─────────────────────────
//
// Живёт, пока есть запросы: GPU поднимается ОДИН раз на сессию, дальше каждая
// миниатюра стоит только разбором слоёв. По простою выходит сам, чтобы не
// держать видеопамять, когда значки уже отрисованы.
//
// Протокол построчный, поля через табуляцию:
//   thumb <TAB> <исходник> <TAB> <out.png> <TAB> <размер>
// ответ: "ok" либо "err<TAB><текст>"

pub fn run_worker(idle_secs: u64) {
    use std::io::{BufRead, Write};

    let last = std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
    // пока запрос выполняется, сторож не должен убивать процесс:
    // большая нарезка может разбираться дольше, чем таймаут простоя
    let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let last = last.clone();
        let busy = busy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if busy.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            let idle = last
                .lock()
                .map(|t| t.elapsed().as_secs())
                .unwrap_or(0);
            if idle >= idle_secs {
                crate::note!("worker: idle {idle} s, exit");
                std::process::exit(0);
            }
        });
    }

    let g = match Gpu::new() {
        Some(g) => {
            crate::note!("worker: GPU ready, idle exit {} s", idle_secs);
            g
        }
        None => {
            crate::note!("worker: no GPU");
            std::process::exit(3);
        }
    };

    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if let Ok(mut t) = last.lock() {
            *t = std::time::Instant::now();
        }
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        if line.is_empty() {
            continue;
        }
        busy.store(true, std::sync::atomic::Ordering::SeqCst);
        let parts: Vec<&str> = line.split('\t').collect();
        let resp = if parts.len() >= 4 && parts[0] == "thumb" {
            let src = Path::new(parts[1]);
            let out_p = Path::new(parts[2]);
            let size: u32 = parts[3].parse().unwrap_or(256);
            match worker_thumb(&g, src, out_p, size) {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("err\t{e}"),
            }
        } else {
            "err\tbad request".to_string()
        };
        busy.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut t) = last.lock() {
            *t = std::time::Instant::now();
        }
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
    crate::note!("worker: stdin closed, exit");
}

fn worker_thumb(g: &Gpu, src: &Path, out: &Path, size: u32) -> Result<(), String> {
    if let (Ok(a), Ok(b)) = (std::fs::metadata(out), std::fs::metadata(src)) {
        if let (Ok(ta), Ok(tb)) = (a.modified(), b.modified()) {
            if ta >= tb {
                return Ok(());
            }
        }
    }
    let packed = prepare(src)?;
    let rgba = render_with(g, packed, size.clamp(64, 1024), 1, 16)?;
    if let Some(p) = out.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    crate::write_png_rgba(out, size as usize, size as usize, &rgba)
}

/// Последовательность Халтона для субпиксельного дрожания.
fn halton(mut i: u32, base: u32) -> f32 {
    let mut f = 1.0f32;
    let mut r = 0.0f32;
    while i > 0 {
        f /= base as f32;
        r += f * (i % base) as f32;
        i /= base;
    }
    r
}
