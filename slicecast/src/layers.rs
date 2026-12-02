//! Загрузка слоёв для приложения: папка с PNG, либо нарезанный файл через UVtoolsCmd.
//! Извлечённые слои кэшируются на диск, чтобы повторный дроп был мнгновенным.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{cache_path, find_layers, load_cache, save_cache, Layer};

/// Где UVtoolsCmd: переменная окружения, известные пути установки, затем PATH.
fn uvtools() -> String {
    // 1) явная настройка
    if let Ok(p) = std::env::var("UVTOOLS_CMD") {
        if Path::new(&p).exists() {
            return p;
        }
    }
    // 2) рядом с программой — так пакет остаётся переносимым
    let mut local: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            local.push(dir.join("UVtoolsCmd.exe"));
            local.push(dir.join("tools").join("UVtoolsCmd.exe"));
        }
    }
    // 3) обычные места установки
    for c in [
        r"C:\Program Files\UVtools\UVtoolsCmd.exe",
        r"C:\Program Files (x86)\UVtools\UVtoolsCmd.exe",
        r"C:\UVtools\UVtoolsCmd.exe",
    ] {
        local.push(PathBuf::from(c));
    }
    for c in local {
        if c.exists() {
            return c.to_string_lossy().to_string();
        }
    }
    // 4) PATH
    "UVtoolsCmd.exe".to_string()
}

pub fn known_extension(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("pwmx") | Some("pwms") | Some("pwma") | Some("ctb") | Some("cbddlp")
            | Some("photon") | Some("photons") | Some("sl1") | Some("goo") | Some("zip")
            | Some("fdg") | Some("jxs") | Some("lgs")
    )
}

/// Папка кэша слоёв: %LOCALAPPDATA%\slicecast\layers\<ключ>
fn cache_root() -> PathBuf {
    // несколько кандидатов: рабочий каталог пользователя, а не только TEMP,
    // иначе в чужом процессе/песочнице запись может быть запрещена
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(base).join("slicecast"));
    }
    if let Ok(base) = std::env::var("APPDATA") {
        candidates.push(PathBuf::from(base).join("slicecast"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("slicecast-cache"));
        }
    }
    candidates.push(std::env::temp_dir().join("slicecast"));
    for c in candidates {
        if std::fs::create_dir_all(&c).is_ok() && probe_writable(&c) {
            return c;
        }
    }
    std::env::temp_dir()
}

/// Реальная проверка записи: create_dir_all может пройти, а файл — нет.
fn probe_writable(dir: &Path) -> bool {
    let probe = dir.join(".write-probe");
    let ok = std::fs::write(&probe, b"1").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn layers_cache_root() -> PathBuf {
    cache_root().join("layers")
}

fn key_for(file: &Path) -> String {
    let meta = std::fs::metadata(file).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    let h = simple_hash(file.to_string_lossy().as_bytes());
    format!("{safe}-{size}-{mtime}-{h:08x}")
}

fn simple_hash(b: &[u8]) -> u32 {
    let mut h: u32 = 2166136261;
    for &x in b {
        h ^= x as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

/// Извлечь слои нарезанного файла в кэш. Возвращает папку со PNG.
pub fn extract_sliced(file: &Path) -> Result<PathBuf, String> {
    let dir = layers_cache_root().join(key_for(file));
    if dir.join("layer000.png").exists() {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("cache {}: {e}", dir.display()))?;
    let out = Command::new(uvtools())
        .arg("extract")
        .arg(file)
        .arg(&dir)
        .arg("-c")
        .arg("Layers")
        .output()
        .map_err(|e| format!("UVtoolsCmd не запустился: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "UVtoolsCmd: {}",
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()
        ));
    }
    Ok(dir)
}

/// Загрузить слои из папки PNG (с дисковым кэшем масок).
pub fn load_dir(dir: &Path) -> Result<(Vec<Option<Layer>>, i32, i32), String> {
    let files = find_layers(dir).map_err(|e| format!("{e}"))?;
    if files.is_empty() {
        return Err("no PNG layers in folder".into());
    }
    if let Some(l) = load_cache(dir, files.len()) {
        let (x0, y0, x1, y1) = bounds(&l);
        return Ok((l, x1 - x0, y1 - y0));
    }
    let layers: Vec<Option<Layer>> = files
        .iter()
        .map(|p| crate::load_mask(p).ok())
        .collect();
    let _ = save_cache(dir, &layers);
    let (x0, y0, x1, y1) = bounds(&layers);
    Ok((layers, x1 - x0, y1 - y0))
}

fn bounds(l: &[Option<Layer>]) -> (i32, i32, i32, i32) {
    let mut bb = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for l in l.iter().flatten() {
        bb.0 = bb.0.min(l.ox);
        bb.1 = bb.1.min(l.oy);
        bb.2 = bb.2.max(l.ox + l.w as i32);
        bb.3 = bb.3.max(l.oy + l.h as i32);
    }
    if bb.2 <= bb.0 {
        return (0, 0, 1, 1);
    }
    bb
}

/// Кэш готовых миниатюр (PNG-файлы рядом с кэшем слоёв).
pub fn thumb_path(file: &Path) -> PathBuf {
    cache_root().join("thumbs").join(format!("{}.png", key_for(file)))
}

/// Упаковка для миниатюр: слой прореживается по пикселям в `factor` раз
/// (усреднение блока) и обрезается по заполненной области.
/// Память падает в `factor²` раз, для значка 256 px это незаметно.
pub struct Packed {
    pub words: Vec<u32>,
    pub rects: Vec<[i32; 4]>,
    pub offs: Vec<u32>,
    pub nz: usize,
    pub x0: i32,
    pub y0: i32,
    pub nx: i32,
    pub ny: i32,
    pub step: usize,
    pub factor: usize,
}

pub fn pack_scaled(dir: &Path, factor: usize, max_layers: usize) -> Result<Packed, String> {
    let files = find_layers(dir).map_err(|e| format!("{e}"))?;
    if files.is_empty() {
        return Err("no PNG layers in folder".into());
    }
    let factor = factor.clamp(1, 16);
    let step = ((files.len() + max_layers - 1) / max_layers).max(1);

    let mut data: Vec<u8> = Vec::new();
    let mut rects: Vec<[i32; 4]> = Vec::new();
    let mut offs: Vec<u32> = Vec::new();
    let mut bb = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);

    for f in files.iter().step_by(step) {
        let l = match crate::load_mask(f) {
            Ok(l) => l,
            Err(_) => {
                rects.push([0, 0, 0, 0]);
                offs.push(0);
                continue;
            }
        };
        let (w, h) = (l.w, l.h);
        let dw = (w / factor).max(1);
        let dh = (h / factor).max(1);
        let mut small = vec![0u8; dw * dh];
        // усреднение блока: пиксель заполнен, если больше половины блока
        for y in 0..dh {
            for x in 0..dw {
                let mut acc = 0u32;
                for dy in 0..factor {
                    let sy = y * factor + dy;
                    if sy >= h { break; }
                    let row = sy * w;
                    for dx in 0..factor {
                        let sx = x * factor + dx;
                        if sx >= w { break; }
                        acc += l.mask[row + sx] as u32;
                    }
                }
                let total = (factor * factor) as u32;
                small[y * dw + x] = if acc * 2 >= total { 1 } else { 0 };
            }
        }
        // кроп по заполненному, чтобы не хранить пустые поля
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
        for y in 0..dh {
            for x in 0..dw {
                if small[y * dw + x] != 0 {
                    if x < x0 { x0 = x; }
                    if x > x1 { x1 = x; }
                    if y < y0 { y0 = y; }
                    if y > y1 { y1 = y; }
                }
            }
        }
        if x0 == usize::MAX {
            rects.push([0, 0, 0, 0]);
            offs.push(0);
            continue;
        }
        let cw = x1 - x0 + 1;
        let ch = y1 - y0 + 1;
        let ax = l.ox / factor as i32 + x0 as i32;
        let ay = l.oy / factor as i32 + y0 as i32;
        rects.push([ax, ay, cw as i32, ch as i32]);
        offs.push(data.len() as u32);
        for y in y0..=y1 {
            for x in x0..=x1 {
                data.push(small[y * dw + x]);
            }
        }
        bb.0 = bb.0.min(ax);
        bb.1 = bb.1.min(ay);
        bb.2 = bb.2.max(ax + cw as i32);
        bb.3 = bb.3.max(ay + ch as i32);
    }

    let mut words = vec![0u32; (data.len() + 31) / 32];
    for (i, b) in data.iter().enumerate() {
        if *b != 0 {
            words[i / 32] |= 1u32 << (i % 32);
        }
    }
    if bb.2 <= bb.0 {
        bb = (0, 0, 1, 1);
    }
    let nz = rects.len();
    Ok(Packed {
        words,
        rects,
        offs,
        nz,
        x0: bb.0,
        y0: bb.1,
        nx: bb.2 - bb.0,
        ny: bb.3 - bb.1,
        step,
        factor,
    })
}

pub fn cache_dir_ok() -> bool {
    let p = layers_cache_root();
    std::fs::create_dir_all(&p).is_ok()
}

/// Упаковка из потока блоков: `decode(i, buf)` кладёт i-ю маску в buf (w*h байт).
/// Слои обрабатываются параллельно, результат сразу пишется битами —
/// промежуточный байтовый стек (десятки гигабайт) не создаётся.
pub fn pack_from_blocks<F>(
    count: usize,
    decode: F,
    step: usize,
    w: u32,
    h: u32,
    factor: usize,
) -> Result<Packed, String>
where
    F: Fn(usize, &mut Vec<u8>) + Sync,
{
    use rayon::prelude::*;

    let factor = factor.clamp(1, 16);
    let step = step.max(1);
    let idx: Vec<usize> = (0..count).step_by(step).collect();
    let (wu, hu) = (w as usize, h as usize);
    let dw = (wu / factor).max(1);
    let dh = (hu / factor).max(1);
    let block = (factor * factor) as u32;

    // каждый слой -> обрезанная битовая маска; порядок сохраняем
    // буфер на поток: без 2443 аллокаций по 4 МБ
    let made: Vec<(Option<[i32; 4]>, Vec<u8>)> = idx
        .par_iter()
        .map_init(Vec::new, |full, &i| {
            decode(i, full);
            if full.len() < wu * hu {
                return (None, Vec::new());
            }

            // один проход: прореживание и поиск границ заполненного
            let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
            let mut sm: Vec<u8> = Vec::new();
            let src: &[u8] = if factor == 1 {
                &full[..]
            } else {
                let mut sm2 = vec![0u8; dw * dh];
                for y in 0..dh {
                    let sy = y * factor;
                    let mut row_min = usize::MAX;
                    let mut row_max = 0usize;
                    for x in 0..dw {
                        let sx = x * factor;
                        let mut acc = 0u32;
                        for dy in 0..factor {
                            let row = (sy + dy) * wu;
                            for dx in 0..factor {
                                acc += full[row + sx + dx] as u32;
                            }
                        }
                        if acc >= block {
                            sm2[y * dw + x] = 1;
                            if x < row_min { row_min = x; }
                            if x > row_max { row_max = x; }
                        }
                    }
                    if row_min != usize::MAX {
                        if row_min < x0 { x0 = row_min; }
                        if row_max > x1 { x1 = row_max; }
                        if y < y0 { y0 = y; }
                        y1 = y;
                    }
                }
                sm = sm2;
                &sm
            };
            // для factor=1 границы ищем построчно, без отдельного прохода по всему кадру
            if factor == 1 {
                for y in 0..dh {
                    let row = &src[y * dw..(y + 1) * dw];
                    let first = row.iter().position(|v| *v != 0);
                    if let Some(f) = first {
                        let last = row.iter().rposition(|v| *v != 0).unwrap();
                        if f < x0 { x0 = f; }
                        if last > x1 { x1 = last; }
                        if y < y0 { y0 = y; }
                        y1 = y;
                    }
                }
            }
            if x0 == usize::MAX {
                return (None, Vec::new());
            }
            let cw = x1 - x0 + 1;
            let ch = y1 - y0 + 1;

            // биты: накопитель по 64 пикселя, без побитовых записей в память
            let mut bits = vec![0u8; (cw * ch + 7) / 8];
            let mut acc: u64 = 0;
            let mut k = 0u32;
            let mut byte = 0usize;
            for y in y0..=y1 {
                let row = &src[y * dw + x0..y * dw + x1 + 1];
                for &v in row {
                    // AA в файлах бывает низким (17, 34...), поэтому «заполнено» = ненулевой
                    let one = v != 0;
                    if one {
                        acc |= 1u64 << k;
                    }
                    k += 1;
                    if k == 8 {
                        bits[byte] = acc as u8;
                        byte += 1;
                        acc = 0;
                        k = 0;
                    }
                }
            }
            if k > 0 {
                bits[byte] = acc as u8;
            }
            (Some([x0 as i32, y0 as i32, cw as i32, ch as i32]), bits)
        })
        .collect();

    // склейка в один битовый буфер
    let mut data: Vec<u8> = Vec::new();
    let mut rects: Vec<[i32; 4]> = Vec::with_capacity(made.len());
    let mut offs: Vec<u32> = Vec::with_capacity(made.len());
    let mut bb = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for (rect, bits) in made {
        match rect {
            Some(r) => {
                // смещение кратно 8 пикселям: слой начинается с целого байта
                let off_px = data.len() * 8;
                rects.push([r[0], r[1], r[2], r[3]]);
                offs.push(off_px as u32);
                data.extend_from_slice(&bits);
                bb.0 = bb.0.min(r[0]);
                bb.1 = bb.1.min(r[1]);
                bb.2 = bb.2.max(r[0] + r[2]);
                bb.3 = bb.3.max(r[1] + r[3]);
            }
            None => {
                rects.push([0, 0, 0, 0]);
                offs.push(0);
            }
        }
    }

    let mut words = vec![0u32; (data.len() + 3) / 4];
    for (i, b) in data.iter().enumerate() {
        words[i / 4] |= (*b as u32) << ((i % 4) * 8);
    }
    if bb.2 <= bb.0 {
        bb = (0, 0, 1, 1);
    }
    let nz = rects.len();
    Ok(Packed {
        words,
        rects,
        offs,
        nz,
        x0: bb.0,
        y0: bb.1,
        nx: bb.2 - bb.0,
        ny: bb.3 - bb.1,
        step,
        factor,
    })
}

/// Уборка кэша слоёв: удаляет мусор от временных файлов (`slicecast-in-*`),
/// дубли одного и того же файла (оставляет свежий) и самое старое сверх лимита.
/// Возвращает (удалено байт, удалено папок).
pub fn gc_cache(max_bytes: u64, max_age_days: u64) -> (u64, usize) {
    let root = cache_root().join("layers");
    let Ok(entries) = std::fs::read_dir(&root) else { return (0, 0) };

    struct Item {
        path: PathBuf,
        size: u64,
        mtime: std::time::SystemTime,
        key: String,
    }
    let mut items: Vec<Item> = Vec::new();
    let mut total = 0u64;

    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        // размер и время папки
        let mut size = 0u64;
        if let Ok(inner) = std::fs::read_dir(&path) {
            for f in inner.flatten() {
                if let Ok(m) = f.metadata() {
                    size += m.len();
                }
            }
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        // ключ без времени: <имя>-<размер>-<mtime>-<hash> -> <имя>-<размер>-<hash>
        let key = {
            let parts: Vec<&str> = name.split('-').collect();
            if parts.len() >= 4 {
                let head = parts[..parts.len() - 2].join("-");
                let hash = parts[parts.len() - 1];
                format!("{head}-{hash}")
            } else {
                name.clone()
            }
        };
        total += size;
        items.push(Item { path, size, mtime, key });
    }

    let now = std::time::SystemTime::now();
    let age_limit = std::time::Duration::from_secs(max_age_days * 24 * 3600);
    let mut removed = 0u64;
    let mut count = 0usize;
    let mut alive: Vec<Item> = Vec::new();

    // 1) мусор от временных файлов
    for it in items {
        let name = it.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.starts_with("slicecast-in-") {
            let _ = std::fs::remove_dir_all(&it.path);
            removed += it.size;
            count += 1;
        } else {
            alive.push(it);
        }
    }

    // 2) дубли: тот же источник, оставляем самый свежий
    alive.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut keep: Vec<Item> = Vec::new();
    for it in alive {
        if !seen.insert(it.key.clone()) {
            let _ = std::fs::remove_dir_all(&it.path);
            removed += it.size;
            count += 1;
            continue;
        }
        let too_old = now.duration_since(it.mtime).map(|d| d > age_limit).unwrap_or(false);
        if too_old {
            let _ = std::fs::remove_dir_all(&it.path);
            removed += it.size;
            count += 1;
            continue;
        }
        keep.push(it);
    }

    // 3) лимит по объёму: сносим самое старое
    let mut kept_total: u64 = keep.iter().map(|i| i.size).sum();
    let _ = total;
    keep.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    while kept_total > max_bytes {
        let Some(it) = keep.pop() else { break };
        let _ = std::fs::remove_dir_all(&it.path);
        kept_total -= it.size;
        removed += it.size;
        count += 1;
    }

    (removed, count)
}
