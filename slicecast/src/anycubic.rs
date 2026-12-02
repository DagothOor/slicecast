//! Нативный разбор файлов Anycubic (pwmo/pwmx/pwms/pw0/pws без AA-плоскостей).
//!
//! Зачем: UVtools для каждого файла пишет PNG (сжатие), а мы их потом декодируем.
//! Здесь маски читаются прямо из RLE-потока — без промежуточных файлов.
//!
//! Формат (проверено на реальном файле пиксель в пиксель):
//!   "ANYCUBIC" | версия u32 | таблица смещений (u32 ...)
//!   чанк "HEADER"  (tag u32, 0 u32, длина u32) -> параметры печати, среди них W и H
//!   чанк "PREVIEW" -> картинка
//!   чанк "LAYERDEF": 8 байт тега, 0 u32, размер u32, число слоёв u32, смещение данных u32
//!       далее записи по 32 байта: 4 float (параметры), 2 u32, смещение u32, размер u32
//!   данные слоёв: RLE
//!
//! RLE (PW0), по одному байту-заголовку:
//!   code  = b >> 4, len = b & 0x0f
//!   code == 0x0 -> цвет 0,   len = (len << 8) | следующий байт   (до 4095)
//!   code == 0xf -> цвет 255, len = (len << 8) | следующий байт
//!   иначе       -> цвет (code << 4) | code, len = len (1..14)

use std::path::Path;

use crate::Layer;

pub struct Stack {
    pub w: u32,
    pub h: u32,
    pub layers: Vec<Option<Layer>>,
}

fn u32_at(d: &[u8], off: usize) -> Option<u32> {
    let b = d.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn find(d: &[u8], tag: &[u8]) -> Option<usize> {
    d.windows(tag.len()).position(|w| w == tag)
}

/// Похоже ли на нарезанный файл Anycubic (по магии).
pub fn sniff(path: &Path) -> bool {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut head = [0u8; 8];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    &head == b"ANYCUBIC"
}

/// Раскодировать один слой (PW0) в маску w*h.
fn decode_layer(blob: &[u8], n: usize, out: &mut Vec<u8>) -> usize {
    out.clear();
    out.resize(n, 0);
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < blob.len() && pos < n {
        let b = blob[i];
        i += 1;
        let code = b >> 4;
        let mut len = (b & 0x0f) as usize;
        let color;
        if code == 0x0 || code == 0x0f {
            color = if code == 0 { 0u8 } else { 255u8 };
            if i < blob.len() {
                len = (len << 8) | blob[i] as usize;
                i += 1;
            } else {
                len = n - pos;
            }
        } else {
            color = (code << 4) | code;
        }
        let end = (pos + len).min(n);
        if color != 0 {
            out[pos..end].fill(color);
        }
        pos = end;
    }
    pos
}

pub fn read(path: &Path) -> Result<Stack, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() < 64 || &data[0..8] != b"ANYCUBIC" {
        return Err("не файл Anycubic".into());
    }

    let ld = find(&data, b"LAYERDEF").ok_or("нет блока LAYERDEF")?;
    let count = u32_at(&data, ld + 16).ok_or("битый LAYERDEF")? as usize;
    let records = ld + 28;

    // записи: 32 байта, смещение и размер в конце
    let mut blocks = Vec::with_capacity(count);
    for i in 0..count {
        let o = records + i * 32;
        let off = match u32_at(&data, o + 24) {
            Some(v) => v as usize,
            None => break,
        };
        let size = match u32_at(&data, o + 28) {
            Some(v) => v as usize,
            None => break,
        };
        if off + size > data.len() || size == 0 {
            break;
        }
        blocks.push((off, size));
    }
    if blocks.is_empty() {
        return Err("пустая таблица слоёв".into());
    }

    // размеры: ищем в заголовке пару u32, произведение которых равно числу пикселей слоя.
    // Сначала узнаём это число, раскодировав первый блок «наугад» — поток сам кончается.
    let (off0, size0) = blocks[0];
    let mut total = 0usize;
    {
        let blob = &data[off0..off0 + size0];
        let mut i = 0usize;
        while i < blob.len() {
            let b = blob[i];
            i += 1;
            let code = b >> 4;
            let mut len = (b & 0x0f) as usize;
            if code == 0x0 || code == 0x0f {
                if i < blob.len() {
                    len = (len << 8) | blob[i] as usize;
                    i += 1;
                } else {
                    break;
                }
            }
            total += len;
        }
    }
    if total == 0 {
        return Err("не удалось определить размер слоя".into());
    }

    let hdr = find(&data, b"HEADER").ok_or("нет блока HEADER")?;
    // чанк: тег 8 байт, 4 нуля, длина u32, затем данные
    let hdr_len = u32_at(&data, hdr + 12).unwrap_or(0) as usize;
    let payload = &data[hdr + 16..(hdr + 16 + hdr_len).min(data.len())];
    let mut dims: Option<(u32, u32)> = None;
    for i in (0..payload.len().saturating_sub(8)).step_by(4) {
        for j in ((i + 4)..payload.len().saturating_sub(4)).step_by(4) {
            let (a, b) = match (u32_at(payload, i), u32_at(payload, j)) {
                (Some(a), Some(b)) => (a, b),
                _ => continue,
            };
            if a >= 256 && b >= 256 && a <= 16384 && b <= 16384 && (a as usize) * (b as usize) == total {
                dims = Some((a, b));
            }
        }
        if dims.is_some() {
            break;
        }
    }
    let (w, h) = dims.ok_or_else(|| format!("не нашёл размеры для {total} пикселей"))?;
    let n = (w as usize) * (h as usize);

    let mut layers = Vec::with_capacity(blocks.len());
    let mut buf = Vec::with_capacity(n);
    for &(off, size) in &blocks {
        decode_layer(&data[off..off + size], n, &mut buf);
        layers.push(crate::crop_mask(&buf, w as i32, h as i32));
    }

    Ok(Stack { w, h, layers })
}

/// Потоковая упаковка сразу в формат рендера: слой декодируется, при необходимости
/// прореживается, обрезается и дописывается в общий буфер, а сам слой сразу
/// освобождается. Полный стек в памяти не появляется.
pub fn pack_stream(path: &Path, max_layers: usize) -> Result<crate::layers::Packed, String> {
    // решаем по числу блоков, насколько прореживать (для значков)
    let count = layer_count(path)?;
    let step = (count + max_layers.max(1) - 1) / max_layers.max(1);
    // полное разрешение масок: именно оно даёт гладкую кромку значка
    let factor = if count <= 800 { 1 } else if count <= 2000 { 2 } else { 4 };
    pack(path, step, factor)
}

/// Число слоёв в файле (без разбора данных).
pub fn layer_count(path: &Path) -> Result<usize, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut head = vec![0u8; 8];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    if &head != b"ANYCUBIC" {
        return Err("не файл Anycubic".into());
    }
    // ищем LAYERDEF по всему файлу кусками
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0u64;
    while f.seek(SeekFrom::Start(pos)).is_ok() {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if let Some(i) = buf[..n].windows(8).position(|w| w == b"LAYERDEF") {
            let at = pos as usize + i;
            let mut hdr = [0u8; 4];
            f.seek(SeekFrom::Start((at + 16) as u64)).map_err(|e| e.to_string())?;
            f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            return Ok(u32::from_le_bytes(hdr) as usize);
        }
        pos += n as u64;
        if n < buf.len() {
            break;
        }
    }
    Err("нет блока LAYERDEF".into())
}

/// Разбор с заданным прореживанием: step — каждый N-й слой, factor — по пикселям.
pub fn pack(path: &Path, step: usize, factor: usize) -> Result<crate::layers::Packed, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() < 64 || &data[0..8] != b"ANYCUBIC" {
        return Err("не файл Anycubic".into());
    }
    let ld = find(&data, b"LAYERDEF").ok_or("нет блока LAYERDEF")?;
    let count = u32_at(&data, ld + 16).ok_or("битый LAYERDEF")? as usize;
    let records = ld + 28;
    let mut blocks = Vec::with_capacity(count);
    for i in 0..count {
        let o = records + i * 32;
        let (off, size) = match (u32_at(&data, o + 24), u32_at(&data, o + 28)) {
            (Some(a), Some(b)) => (a as usize, b as usize),
            _ => break,
        };
        if off + size > data.len() || size == 0 {
            break;
        }
        blocks.push((off, size));
    }
    if blocks.is_empty() {
        return Err("пустая таблица слоёв".into());
    }

    // размеры определяем по числу пикселей в первом блоке
    let (off0, size0) = blocks[0];
    let mut total = 0usize;
    {
        let blob = &data[off0..off0 + size0];
        let mut i = 0usize;
        while i < blob.len() {
            let b = blob[i];
            i += 1;
            let code = b >> 4;
            let mut len = (b & 0x0f) as usize;
            if code == 0x0 || code == 0x0f {
                if i < blob.len() {
                    len = (len << 8) | blob[i] as usize;
                    i += 1;
                } else {
                    break;
                }
            }
            total += len;
        }
    }
    let hdr = find(&data, b"HEADER").ok_or("нет блока HEADER")?;
    let hdr_len = u32_at(&data, hdr + 12).unwrap_or(0) as usize;
    let payload = &data[hdr + 16..(hdr + 16 + hdr_len).min(data.len())];
    let mut dims: Option<(u32, u32)> = None;
    for i in (0..payload.len().saturating_sub(8)).step_by(4) {
        for j in ((i + 4)..payload.len().saturating_sub(4)).step_by(4) {
            if let (Some(a), Some(b)) = (u32_at(payload, i), u32_at(payload, j)) {
                if a >= 256 && b >= 256 && a <= 16384 && b <= 16384 && (a as usize) * (b as usize) == total {
                    dims = Some((a, b));
                }
            }
        }
        if dims.is_some() {
            break;
        }
    }
    let (w, h) = dims.ok_or_else(|| format!("не нашёл размеры для {total} пикселей"))?;
    let n = (w as usize) * (h as usize);
    let step = step.max(1);

    crate::layers::pack_from_blocks(blocks.len(), |i, buf| {
        let (off, size) = blocks[i];
        decode_layer(&data[off..off + size], n, buf);
    }, step, w, h, factor)
}
