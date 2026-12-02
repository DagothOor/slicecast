//! Точный евклидов трансформ расстояний (Felzenszwalb & Huttenlocher).
//! Нужен для нормалей стенок: ∇EDT маски слоя даёт горизонтальную нормаль
//! границы футпринта — резкую, без размытия карты глубины.

const INF: f64 = 1e12;

fn dt1d(f: &[f64], d: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    let mut k = 0usize;
    v[0] = 0;
    z[0] = -INF;
    z[1] = INF;
    for q in 1..n {
        let qf = q as f64;
        let mut s = ((f[q] + qf * qf) - (f[v[k]] + (v[k] * v[k]) as f64))
            / (2.0 * qf - 2.0 * v[k] as f64);
        while s <= z[k] {
            k -= 1;
            s = ((f[q] + qf * qf) - (f[v[k]] + (v[k] * v[k]) as f64))
                / (2.0 * qf - 2.0 * v[k] as f64);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = INF;
    }
    k = 0;
    for q in 0..n {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let dq = q as f64 - v[k] as f64;
        d[q] = dq * dq + f[v[k]];
    }
}

/// Расстояние от каждого пикселя маски (1 = материал) до ближайшего фона.
/// Возвращает массив f32, где снаружи 0.
pub fn distance_transform(mask: &[u8], w: usize, h: usize) -> Vec<f32> {
    let n = w * h;
    let mut f = vec![0.0f64; n];
    for i in 0..n {
        f[i] = if mask[i] != 0 { INF } else { 0.0 };
    }
    let m = w.max(h);
    let mut out = vec![0.0f64; m];
    let mut v = vec![0usize; m];
    let mut z = vec![0.0f64; m + 1];

    // по строкам
    for y in 0..h {
        dt1d(&f[y * w..y * w + w], &mut out[..w], &mut v[..w], &mut z[..w + 1]);
        f[y * w..y * w + w].copy_from_slice(&out[..w]);
    }
    // по столбцам
    let mut col = vec![0.0f64; h];
    let mut dcol = vec![0.0f64; h];
    for x in 0..w {
        for y in 0..h {
            col[y] = f[y * w + x];
        }
        dt1d(&col, &mut dcol, &mut v[..h], &mut z[..h + 1]);
        for y in 0..h {
            f[y * w + x] = dcol[y];
        }
    }
    f.iter().map(|&s| s.sqrt() as f32).collect()
}
