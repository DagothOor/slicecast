//! Shell-расширение Windows: миниатюры в Проводнике для нарезанных файлов.
//!
//! COM реализован вручную (явные vtables), без макросов: предсказуемо и без
//! зависимости от версии windows-крейта. Картинку рисует slicecast.exe --thumb,
//! DLL только конвертирует PNG в HBITMAP.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::Mutex;

use windows::core::Interface as _;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Graphics::Gdi::{
    CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP,
    HGDIOBJ,
};
use windows::Win32::System::Com::{CoTaskMemFree, IClassFactory};
use windows::Win32::UI::Shell::{IShellItem, SIGDN_FILESYSPATH};

type HR = i32;
const S_OK: HR = 0;
const S_FALSE: HR = 1;
const E_NOINTERFACE: HR = 0x8000_4002u32 as i32;
const E_FAIL: HR = 0x8000_4005u32 as i32;
const E_NOTIMPL: HR = 0x8000_4001u32 as i32;
const E_INVALIDARG: HR = 0x8007_0057u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: HR = 0x8004_0111u32 as i32;
const WTSAT_ARGB: i32 = 2;

/// Наш CLSID: {8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}
pub const CLSID_SLICECAST_THUMB: GUID = GUID::from_u128(0x8F2A1B7C_3D4E_4F60_9A11_5C2D7E9B4A10);
const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_C000_000000000046);
const IID_IINITIALIZEWITHITEM: GUID = GUID::from_u128(0x7F73BE3F_FB79_493C_A6C7_7EE14E245841);
const IID_ITHUMBNAILPROVIDER: GUID = GUID::from_u128(0xE357FCCD_A995_4576_B01F_234630154E96);
const IID_IINITIALIZEWITHFILE: GUID = GUID::from_u128(0xB7D14566_0509_4CCE_A71F_0A554233BD9B);
const IID_IINITIALIZEWITHSTREAM: GUID = GUID::from_u128(0xB824B49D_22AC_4161_AC8A_9916E8FA3F7F);

// ---------------------------------------------------------------- общее состояние

struct Shared {
    refs: AtomicU32,
    path: Mutex<Option<PathBuf>>,
    init: AtomicPtr<InitObj>,
    file: AtomicPtr<FileObj>,
    stream: AtomicPtr<StreamObj>,
    content_key: Mutex<Option<String>>,
    thumb: AtomicPtr<ThumbObj>,
}

impl Shared {
    fn add(&self) -> u32 {
        self.refs.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn release(&self) -> u32 {
        let n = self.refs.fetch_sub(1, Ordering::SeqCst) - 1;
        if n == 0 {
            unsafe {
                let i = self.init.swap(std::ptr::null_mut(), Ordering::SeqCst);
                let f = self.file.swap(std::ptr::null_mut(), Ordering::SeqCst);
                let s = self.stream.swap(std::ptr::null_mut(), Ordering::SeqCst);
                if !s.is_null() {
                    drop(Box::from_raw(s));
                }
                let t = self.thumb.swap(std::ptr::null_mut(), Ordering::SeqCst);
                if !i.is_null() {
                    drop(Box::from_raw(i));
                }
                if !f.is_null() {
                    drop(Box::from_raw(f));
                }
                if !t.is_null() {
                    drop(Box::from_raw(t));
                }
            }
        }
        n
    }
}

#[repr(C)]
struct InitObj {
    vtbl: *const InitVtbl,
    shared: *mut Shared,
}

#[repr(C)]
struct ThumbObj {
    vtbl: *const ThumbVtbl,
    shared: *mut Shared,
}

#[repr(C)]
struct InitVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HR,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    initialize: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HR,
}

#[repr(C)]
struct StreamObj {
    vtbl: *const StreamVtbl,
    shared: *mut Shared,
}

#[repr(C)]
struct StreamVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HR,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    initialize: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> HR,
}

#[repr(C)]
struct FileObj {
    vtbl: *const FileVtbl,
    shared: *mut Shared,
}

#[repr(C)]
struct FileVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HR,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    initialize: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HR,
}

#[repr(C)]
struct ThumbVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HR,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_thumbnail: unsafe extern "system" fn(*mut c_void, u32, *mut HBITMAP, *mut i32) -> HR,
}

// ---------------------------------------------------------------- IInitializeWithItem

unsafe extern "system" fn init_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HR {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let obj = this as *mut InitObj;
    let shared = &*(*obj).shared;
    let iid = &*iid;
    if *iid == IID_IUNKNOWN || *iid == IID_IINITIALIZEWITHITEM {
        *out = this;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHFILE {
        *out = shared.file.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHSTREAM {
        *out = shared.stream.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_ITHUMBNAILPROVIDER {
        *out = shared.thumb.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn init_add_ref(this: *mut c_void) -> u32 {
    (*(*(this as *mut InitObj)).shared).add()
}

unsafe extern "system" fn init_release(this: *mut c_void) -> u32 {
    (*(*(this as *mut InitObj)).shared).release()
}

unsafe extern "system" fn init_initialize(this: *mut c_void, item: *mut c_void, _mode: u32) -> HR {
    if item.is_null() {
        return E_FAIL;
    }
    if item.is_null() {
        return E_INVALIDARG;
    }
    let item: IShellItem = IShellItem::from_raw(item as *mut c_void);
    let name = match item.GetDisplayName(SIGDN_FILESYSPATH) {
        Ok(n) => n,
        Err(_) => return E_FAIL,
    };
    let s = match name.to_string() {
        Ok(s) => s,
        Err(_) => {
            CoTaskMemFree(Some(name.0 as *const _));
            return E_FAIL;
        }
    };
    CoTaskMemFree(Some(name.0 as *const _));
    let shared = &*(*(this as *mut InitObj)).shared;
    *shared.path.lock().unwrap_or_else(|e| e.into_inner()) = Some(PathBuf::from(s));
    S_OK
}

unsafe extern "system" fn file_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HR {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let obj = this as *mut FileObj;
    let shared = &*(*obj).shared;
    let iid = &*iid;
    if *iid == IID_IUNKNOWN || *iid == IID_IINITIALIZEWITHFILE {
        *out = this;
        shared.add();
        S_OK
    } else if *iid == IID_ITHUMBNAILPROVIDER {
        *out = shared.thumb.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHITEM {
        *out = shared.init.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn file_add_ref(this: *mut c_void) -> u32 {
    (*(*(this as *mut FileObj)).shared).add()
}

unsafe extern "system" fn file_release(this: *mut c_void) -> u32 {
    (*(*(this as *mut FileObj)).shared).release()
}

unsafe extern "system" fn file_initialize(this: *mut c_void, psz: *const u16, _mode: u32) -> HR {
    if psz.is_null() {
        return E_FAIL;
    }
    let s = PCWSTR(psz).to_string();
    let s = match s {
        Ok(s) => s,
        Err(_) => return E_FAIL,
    };
    let shared = &*(*(this as *mut FileObj)).shared;
    *shared.path.lock().unwrap_or_else(|e| e.into_inner()) = Some(PathBuf::from(s));
    S_OK
}

unsafe extern "system" fn stream_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HR {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let obj = this as *mut StreamObj;
    let shared = &*(*obj).shared;
    let iid = &*iid;
    if *iid == IID_IUNKNOWN || *iid == IID_IINITIALIZEWITHSTREAM {
        *out = this;
        shared.add();
        S_OK
    } else if *iid == IID_ITHUMBNAILPROVIDER {
        *out = shared.thumb.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHITEM {
        *out = shared.init.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHFILE {
        *out = shared.file.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHSTREAM {
        *out = shared.stream.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn stream_add_ref(this: *mut c_void) -> u32 {
    (*(*(this as *mut StreamObj)).shared).add()
}

unsafe extern "system" fn stream_release(this: *mut c_void) -> u32 {
    (*(*(this as *mut StreamObj)).shared).release()
}

/// Проводник присылает поток: читаем его в файл с угаданным расширением.
unsafe fn shared_key_hint(this: *mut c_void) -> &'static Mutex<Option<String>> {
    &(*(*(this as *mut StreamObj)).shared).content_key
}

unsafe extern "system" fn stream_initialize(this: *mut c_void, stream: *mut c_void, _mode: u32) -> HR {
    if stream.is_null() {
        return E_FAIL;
    }
    use windows::Win32::System::Com::IStream;
    if stream.is_null() {
        return E_INVALIDARG;
    }
    let st: IStream = IStream::from_raw(stream as *mut c_void);
    let mut data = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let mut read = 0u32;
        let hr = st.Read(buf.as_mut_ptr() as *mut core::ffi::c_void, buf.len() as u32, Some(&mut read));
        if hr.is_err() || read == 0 {
            break;
        }
        data.extend_from_slice(&buf[..read as usize]);
        if data.len() > 512 * 1024 * 1024 {
            break;
        }
    }
    log(&format!("IInitializeWithStream: {} байт", data.len()));
    *shared_key_hint(this).lock().unwrap_or_else(|e| e.into_inner()) =
        Some(format!("{:08x}-{}", fnv(&data), data.len()));
    let ext = sniff_ext(&data);
    // имя по содержимому: один и тот же файл всегда даёт один путь,
    // иначе кэш извлечённых слоёв не попадает никогда
    let tmp = std::env::temp_dir().join(format!("slicecast-in-{:08x}-{}.{}", fnv(&data), data.len(), ext));
    if std::fs::write(&tmp, &data).is_err() {
        return E_FAIL;
    }
    let shared = &*(*(this as *mut StreamObj)).shared;
    *shared.path.lock().unwrap_or_else(|e| e.into_inner()) = Some(tmp);
    S_OK
}

fn sniff_ext(data: &[u8]) -> &'static str {
    if data.len() > 8 && &data[0..8] == b"ANYCUBIC" {
        "pwmx"
    } else if data.len() > 6 && &data[0..6] == b"CBDDLP" {
        "ctb"
    } else if data.len() > 4 && &data[0..4] == b"PK\x03\x04" {
        "sl1"
    } else {
        "pwmx"
    }
}

static STREAM_VTBL: StreamVtbl = StreamVtbl {
    query: stream_query,
    add_ref: stream_add_ref,
    release: stream_release,
    initialize: stream_initialize,
};

static FILE_VTBL: FileVtbl = FileVtbl {
    query: file_query,
    add_ref: file_add_ref,
    release: file_release,
    initialize: file_initialize,
};

static INIT_VTBL: InitVtbl = InitVtbl {
    query: init_query,
    add_ref: init_add_ref,
    release: init_release,
    initialize: init_initialize,
};

// ---------------------------------------------------------------- IThumbnailProvider

unsafe extern "system" fn thumb_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HR {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let obj = this as *mut ThumbObj;
    let shared = &*(*obj).shared;
    let iid = &*iid;
    if *iid == IID_IUNKNOWN || *iid == IID_ITHUMBNAILPROVIDER {
        *out = this;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHITEM {
        *out = shared.init.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHFILE {
        *out = shared.file.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else if *iid == IID_IINITIALIZEWITHSTREAM {
        *out = shared.stream.load(Ordering::SeqCst) as *mut c_void;
        shared.add();
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn thumb_add_ref(this: *mut c_void) -> u32 {
    (*(*(this as *mut ThumbObj)).shared).add()
}

unsafe extern "system" fn thumb_release(this: *mut c_void) -> u32 {
    (*(*(this as *mut ThumbObj)).shared).release()
}

fn log(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("slicecast-shell.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{msg}");
    }
}

unsafe extern "system" fn get_thumbnail(
    this: *mut c_void,
    cx: u32,
    phbmp: *mut HBITMAP,
    palpha: *mut i32,
) -> HR {
    // ни одна паника не должна убивать explorer.exe
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        get_thumbnail_inner(this, cx, phbmp, palpha)
    })) {
        Ok(hr) => hr,
        Err(_) => {
            log("ПАНИКА в GetThumbnail, возвращаю E_FAIL");
            E_FAIL
        }
    }
}

unsafe fn get_thumbnail_inner(
    this: *mut c_void,
    cx: u32,
    phbmp: *mut HBITMAP,
    palpha: *mut i32,
) -> HR {
    if phbmp.is_null() {
        return E_FAIL;
    }
    let shared = &*(*(this as *mut ThumbObj)).shared;
    let path = match shared.path.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        Some(p) => p,
        None => {
            log("GetThumbnail: путь не задан (Initialize не вызывался)");
            return E_FAIL;
        }
    };
    log(&format!("GetThumbnail cx={cx} {path:?}"));
    let side = cx.clamp(32, 1024);

    // ключ кэша: по содержимому (поток) или путь+размер+mtime
    let key = {
        let hint = shared.content_key.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match hint {
            Some(k) => k,
            None => {
                let meta = std::fs::metadata(&path).ok();
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let mtime = meta
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                format!("{:08x}-{}-{}", fnv(path.to_string_lossy().as_bytes()), size, mtime)
            }
        }
    };
    // версия стиля: меняется оформление -> старые файлы не должны переиспользоваться
    const STYLE: &str = "v5-alpha-taa";
    let out: PathBuf = match cache_dir() {
        Some(d) => d.join(format!("{STYLE}-{key}-{side}.png")),
        None => std::env::temp_dir().join(format!("slicecast-thumb-{key}-{side}.png")),
    };

    // свежий кэш — отдаём без запуска дочернего процесса
    let cached = std::fs::metadata(&out)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) > 0
        })
        .unwrap_or(false);
    let mut done = cached;
    if cached {
        log(&format!("cache: {}", out.display()));
    } else {
        // сначала постоянный воркер: GPU уже поднят, платим только за слои
        let req = format!("thumb\t{}\t{}\t{}", path.display(), out.display(), side);
        match worker_request(&req, std::time::Duration::from_secs(180)) {
            Some(line) if line == "ok" => {
                log("worker: ok");
                done = true;
            }
            Some(line) => log(&format!("worker: {}", line)),
            None => log("worker недоступен, разовый запуск"),
        }
    }
    if done {
        // готово: либо кэш, либо воркер уже записал файл
    } else {
        let exe = match exe_path() {
            Some(p) => p,
            None => return E_FAIL,
        };
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--thumb")
            .arg(&path)
            .arg(&out)
            .arg("--thumb-size")
            .arg(side.to_string())
            .arg("--thumb-ssaa")
            .arg("2")
            .arg("--thumb-aa")
            .arg("1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        if let Some(dir) = out.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        log(&format!("exe={} out={}", exe.display(), out.display()));
        let child_log = std::env::temp_dir().join("slicecast-child.log");
        let _ = std::fs::remove_file(&child_log);
        match std::fs::File::create(&child_log) {
            Ok(f) => {
                let f2 = match f.try_clone() {
                    Ok(f2) => f2,
                    Err(_) => return E_FAIL,
                };
                cmd.stdout(std::process::Stdio::from(f));
                cmd.stderr(std::process::Stdio::from(f2));
            }
            Err(_) => {}
        }
        let t0 = std::time::Instant::now();
        let ok = match cmd.spawn() {
            Ok(mut child) => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) => {
                            log(&format!("child exit={:?} за {:.1} с", st.code(), t0.elapsed().as_secs_f32()));
                            break st.success();
                        }
                        Ok(None) => {
                            if std::time::Instant::now() > deadline {
                                log("--thumb не уложился в 120 с, убиваю");
                                let _ = child.kill();
                                let _ = child.wait();
                                break false;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        Err(e) => {
                            log(&format!("try_wait: {e}"));
                            break false;
                        }
                    }
                }
            }
            Err(e) => {
                log(&format!("spawn failed: {e}"));
                false
            }
        };
        if !ok {
            log(&format!("--thumb упал для {path:?}"));
            return E_FAIL;
        }
        log("--thumb ok");
    }

    let rgba = match read_png_rgba(&out) {
        Ok(v) => v,
        Err(_) => return E_FAIL,
    };

    let mut bi = BITMAPINFO::default();
    bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = side as i32;
    bi.bmiHeader.biHeight = -(side as i32);
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = 0;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let hbm = match CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(h) => h,
        Err(_) => return E_FAIL,
    };
    if bits.is_null() {
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        return E_FAIL;
    }
    let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (side * side * 4) as usize);
    for i in 0..(side * side) as usize {
        dst[i * 4] = rgba[i * 4 + 2];
        dst[i * 4 + 1] = rgba[i * 4 + 1];
        dst[i * 4 + 2] = rgba[i * 4];
        // альфу сохраняем: проводник рисует значок с прозрачным фоном
        dst[i * 4 + 3] = rgba[i * 4 + 3];
    }
    *phbmp = hbm;
    if !palpha.is_null() {
        *palpha = WTSAT_ARGB;
    }
    log(&format!("отдал HBITMAP {side}px"));
    S_OK
}

static THUMB_VTBL: ThumbVtbl = ThumbVtbl {
    query: thumb_query,
    add_ref: thumb_add_ref,
    release: thumb_release,
    get_thumbnail,
};

// ---------------------------------------------------------------- класс-фабрика

struct FactoryObj {
    vtbl: *const FactoryVtbl,
    refs: AtomicU32,
}

#[repr(C)]
struct FactoryVtbl {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HR,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    create_instance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> HR,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> HR,
}

unsafe extern "system" fn fac_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HR {
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    let f = this as *mut FactoryObj;
    let iid = &*iid;
    if *iid == IID_IUNKNOWN || *iid == IID_ICLASSFACTORY {
        (*f).refs.fetch_add(1, Ordering::SeqCst);
        *out = this;
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn fac_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut FactoryObj)).refs.fetch_add(1, Ordering::SeqCst) + 1
}

unsafe extern "system" fn fac_release(this: *mut c_void) -> u32 {
    let f = this as *mut FactoryObj;
    let n = (*f).refs.fetch_sub(1, Ordering::SeqCst) - 1;
    n
}

unsafe extern "system" fn fac_create(
    _this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HR {
    if !outer.is_null() {
        return 0x8004_0104u32 as i32; // CLASS_E_NOAGGREGATION
    }
    let shared = Box::into_raw(Box::new(Shared {
        refs: AtomicU32::new(1),
        path: Mutex::new(None),
        init: AtomicPtr::new(std::ptr::null_mut()),
        file: AtomicPtr::new(std::ptr::null_mut()),
        stream: AtomicPtr::new(std::ptr::null_mut()),
        content_key: Mutex::new(None),
        thumb: AtomicPtr::new(std::ptr::null_mut()),
    }));
    let init = Box::into_raw(Box::new(InitObj { vtbl: &INIT_VTBL, shared }));
    let file = Box::into_raw(Box::new(FileObj { vtbl: &FILE_VTBL, shared }));
    let stream = Box::into_raw(Box::new(StreamObj { vtbl: &STREAM_VTBL, shared }));
    let thumb = Box::into_raw(Box::new(ThumbObj { vtbl: &THUMB_VTBL, shared }));
    (*shared).file.store(file, Ordering::SeqCst);
    (*shared).stream.store(stream, Ordering::SeqCst);
    (*shared).init.store(init, Ordering::SeqCst);
    (*shared).thumb.store(thumb, Ordering::SeqCst);
    let hr = thumb_query(thumb as *mut c_void, iid, out);
    thumb_release(thumb as *mut c_void);
    hr
}

unsafe extern "system" fn fac_lock(_this: *mut c_void, _lock: i32) -> HR {
    S_OK
}

static FACTORY_VTBL: FactoryVtbl = FactoryVtbl {
    query: fac_query,
    add_ref: fac_add_ref,
    release: fac_release,
    create_instance: fac_create,
    lock_server: fac_lock,
};

// ---------------------------------------------------------------- экспорт

#[no_mangle]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HR {
    unsafe {
        if rclsid.is_null() || ppv.is_null() {
            return E_FAIL;
        }
        if *rclsid != CLSID_SLICECAST_THUMB {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let fac = Box::into_raw(Box::new(FactoryObj {
            vtbl: &FACTORY_VTBL,
            refs: AtomicU32::new(1),
        }));
        let hr = fac_query(fac as *mut c_void, riid, ppv);
        fac_release(fac as *mut c_void);
        hr
    }
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HR {
    S_FALSE
}

// ---------------------------------------------------------------- утилиты

// ───────────────────────── постоянный воркер ─────────────────────────
//
// Держим один процесс: инициализация Vulkan платится один раз на сессию,
// дальше каждая миниатюра стоит только разбором слоёв. Воркер сам выходит
// по простою, поэтому видеопамять не занята, когда значки уже готовы.

struct Worker {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<String>,
}

static WORKER: std::sync::Mutex<Option<Worker>> = std::sync::Mutex::new(None);

fn spawn_worker(exe: &std::path::Path) -> Option<Worker> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(exe);
    cmd.arg("--worker").arg("--idle").arg("60");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    // поток-читатель владеет stdout и складывает строки в канал:
    // так запрос можно ждать с таймаутом, не блокируясь навсегда
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut br = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match br.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(line.trim().to_string()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    Some(Worker { child, stdin, rx })
}

fn worker_request(req: &str, timeout: std::time::Duration) -> Option<String> {
    use std::io::Write;

    let mut guard = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        let exe = exe_path()?;
        log(&format!("worker: start {}", exe.display()));
        match spawn_worker(&exe) {
            Some(w) => *guard = Some(w),
            None => {
                log("worker: не запустился");
                return None;
            }
        }
    }

    let w = guard.as_mut()?;
    if w.stdin.write_all(req.as_bytes()).is_err()
        || w.stdin.write_all(b"\n").is_err()
        || w.stdin.flush().is_err()
    {
        log("worker: запись не прошла, перезапуск");
        *guard = None;
        return None;
    }

    match w.rx.recv_timeout(timeout) {
        Ok(line) => Some(line),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            log("worker: не ответил вовремя, убиваю");
            if let Some(mut w) = guard.take() {
                let _ = w.child.kill();
                let _ = w.child.wait();
            }
            None
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            log("worker: закрылся, следующий запрос поднимет новый");
            *guard = None;
            None
        }
    }
}

fn cache_dir() -> Option<PathBuf> {
    // перебираем варианты и ПРОВЕРЯЕМ запись: каталог может существовать,
    // но быть недоступным (например, создан другим процессом)
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        candidates.push(std::path::Path::new(&base).join("slicecast").join("thumbs"));
    }
    candidates.push(std::env::temp_dir().join("slicecast").join("thumbs"));
    if let Ok(base) = std::env::var("APPDATA") {
        candidates.push(std::path::Path::new(&base).join("slicecast").join("thumbs"));
    }
    for dir in candidates {
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        let probe = dir.join(".write-probe");
        match std::fs::write(&probe, b"1") {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                return Some(dir);
            }
            Err(_) => continue,
        }
    }
    None
}

fn fnv(bytes: &[u8]) -> u32 {
    let mut h: u32 = 2166136261;
    for b in bytes {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

fn exe_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SLICECAST_EXE") {
        return Some(PathBuf::from(p));
    }
    if let Some(dll) = dll_path() {
        if let Some(mut dir) = dll.parent().map(|d| d.to_path_buf()) {
            // ищем slicecast.exe рядом и на несколько уровней выше
            for _ in 0..5 {
                let cand = dir.join("slicecast.exe");
                if cand.exists() {
                    return Some(cand);
                }
                if !dir.pop() {
                    break;
                }
            }
        }
    }
    Some(PathBuf::from("slicecast.exe"))
}

/// Путь к нашей dll. Через GetModuleFileNameW(None, ..) нельзя: в чужом процессе
/// (explorer.exe) это вернёт путь exe, а не dll.
fn dll_path() -> Option<PathBuf> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };
    let mut hmod = HMODULE::default();
    let addr = dll_path as *const u16;
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(addr),
            &mut hmod,
        )
    };
    if ok.is_err() {
        return None;
    }
    let mut buf = vec![0u16; 2048];
    let n = unsafe { GetModuleFileNameW(hmod, &mut buf) };
    if n == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
}

fn read_png_rgba(path: &std::path::Path) -> Result<Vec<u8>, ()> {
    let file = std::fs::File::open(path).map_err(|_| ())?;
    let dec = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = dec.read_info().map_err(|_| ())?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|_| ())?;
    let (w, h) = (info.width, info.height);
    let channels = match info.color_type {
        png::ColorType::Rgba => 4,
        _ => 3,
    };
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let si = ((y * w + x) as usize) * channels;
            let di = ((y * w + x) as usize) * 4;
            out[di] = buf[si];
            out[di + 1] = buf[si + 1];
            out[di + 2] = buf[si + 2];
            out[di + 3] = if channels == 4 { buf[si + 3] } else { 255 };
        }
    }
    Ok(out)
}

/// Регистрация/снятие регистрации в HKCU\Software\Classes — без прав администратора.
pub fn register(enable: bool, dll: &std::path::Path, exe: &std::path::Path) -> Result<(), String> {
    let exts = ["pwmx", "pwms", "pwma", "ctb", "cbddlp", "photon", "photons", "sl1", "goo", "fdg"];
    let clsid = "{8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}";
    let shell_iid = "{E357FCCD-A995-4576-B01F-234630154E96}";
    let _ = exe;
    let run = |args: &[&str]| -> Result<(), String> {
        let out = std::process::Command::new("reg")
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).to_string());
        }
        Ok(())
    };
    if enable {
        run(&["add", &format!("HKCU\\Software\\Classes\\CLSID\\{clsid}\\InprocServer32"), "/ve", "/t", "REG_SZ", "/d", &dll.to_string_lossy(), "/f"])?;
        run(&["add", &format!("HKCU\\Software\\Classes\\CLSID\\{clsid}\\InprocServer32"), "/v", "ThreadingModel", "/t", "REG_SZ", "/d", "Apartment", "/f"])?;
        for e in exts {
            run(&["add", &format!("HKCU\\Software\\Classes\\.{e}\\ShellEx\\{shell_iid}"), "/ve", "/t", "REG_SZ", "/d", clsid, "/f"])?;
        }
    } else {
        for e in exts {
            let _ = run(&["delete", &format!("HKCU\\Software\\Classes\\.{e}\\ShellEx\\{shell_iid}"), "/f"]);
        }
        let _ = run(&["delete", &format!("HKCU\\Software\\Classes\\CLSID\\{clsid}"), "/f"]);
    }
    Ok(())
}
