//! Регистрация shell-расширения миниатюр в HKCU\Software\Classes (без прав админа).

use std::path::{Path, PathBuf};

pub const CLSID: &str = "{8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}";
const THUMB_IID: &str = "{E357FCCD-A995-4576-B01F-234630154E96}";
const EXTS: [&str; 11] = ["pwmx", "pwms", "pwma", "pwmo", "ctb", "cbddlp", "photon", "photons", "sl1", "goo", "fdg"];

fn reg(args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new("reg")
        .args(args)
        .output()
        .map_err(|e| format!("reg: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).to_string());
    }
    Ok(())
}

fn dll_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.join("slicecast_shell.dll"));
            v.push(dir.join("..").join("..").join("..").join("slicecast-shell").join("target").join("release").join("slicecast_shell.dll"));
        }
    }
    v
}

pub fn dll_path(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        let p = PathBuf::from(p);
        if p.exists() {
            return Ok(p);
        }
        return Err(format!("нет файла {}", p.display()));
    }
    for c in dll_candidates() {
        if c.exists() {
            let full = std::fs::canonicalize(&c).unwrap_or(c);
            // canonicalize добавляет префикс \?\, а COM в InprocServer32 его не принимает
            let text = full.to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text).to_string();
            return Ok(PathBuf::from(text));
        }
    }
    Err("slicecast_shell.dll не найден рядом с exe".into())
}

/// Пункт «Открыть в slicecast» в контекстном меню + сам обработчик миниатюр.
/// Ассоциацию по умолчанию не перехватываем — иначе отберём .pwmx у слайсера.
pub fn register_open_verb(exe: &Path) -> Result<(), String> {
    let cmd = format!("\"{}\" --view --layers \"%1\"", exe.display());
    for e in EXTS {
        let key = format!("HKCU\\Software\\Classes\\.{e}\\shell\\slicecast");
        reg(&["add", &key, "/ve", "/t", "REG_SZ", "/d", "Открыть в slicecast", "/f"])?;
        reg(&["add", &format!("{key}\\command"), "/ve", "/t", "REG_SZ", "/d", &cmd, "/f"])?;
    }
    Ok(())
}

pub fn unregister_open_verb() -> Result<(), String> {
    for e in EXTS {
        let _ = reg(&["delete", &format!("HKCU\\Software\\Classes\\.{e}\\shell\\slicecast"), "/f"]);
    }
    Ok(())
}

pub fn register(dll: &Path) -> Result<(), String> {
    let dll_s = dll.to_string_lossy().to_string();
    reg(&["add", &format!("HKCU\\Software\\Classes\\CLSID\\{CLSID}\\InprocServer32"), "/ve", "/t", "REG_SZ", "/d", &dll_s, "/f"])?;
    reg(&["add", &format!("HKCU\\Software\\Classes\\CLSID\\{CLSID}\\InprocServer32"), "/v", "ThreadingModel", "/t", "REG_SZ", "/d", "Apartment", "/f"])?;
    for e in EXTS {
        reg(&["add", &format!("HKCU\\Software\\Classes\\.{e}\\ShellEx\\{THUMB_IID}"), "/ve", "/t", "REG_SZ", "/d", CLSID, "/f"])?;
    }
    Ok(())
}

pub fn unregister() -> Result<(), String> {
    for e in EXTS {
        let _ = reg(&["delete", &format!("HKCU\\Software\\Classes\\.{e}\\ShellEx\\{THUMB_IID}"), "/f"]);
    }
    let _ = reg(&["delete", &format!("HKCU\\Software\\Classes\\CLSID\\{CLSID}"), "/f"]);
    Ok(())
}

/// Текст .reg-файла: запасной путь, если запись в реестр из программы запрещена.
pub fn reg_file(dll: &Path, exe: &Path) -> String {
    let mut out = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    out.push_str(&format!(
        "[HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{CLSID}\\InprocServer32]\r\n@=\"{}\"\r\n\"ThreadingModel\"=\"Apartment\"\r\n\r\n",
        dll.display().to_string().replace('\\', "\\\\")
    ));
    for e in EXTS {
        out.push_str(&format!(
            "[HKEY_CURRENT_USER\\Software\\Classes\\.{e}\\ShellEx\\{THUMB_IID}]\r\n@=\"{CLSID}\"\r\n\r\n"
        ));
        out.push_str(&format!(
            "[HKEY_CURRENT_USER\\Software\\Classes\\.{e}\\shell\\slicecast]\r\n@=\"Открыть в slicecast\"\r\n\r\n"
        ));
        out.push_str(&format!(
            "[HKEY_CURRENT_USER\\Software\\Classes\\.{e}\\shell\\slicecast\\command]\r\n@=\"\\\"{}\\\" --view --layers \\\"%1\\\"\"\r\n\r\n",
            exe.display().to_string().replace('\\', "\\\\")
        ));
    }
    out
}

/// Тот же набор ключей, но в HKLM (машинная регистрация, нужен админ).
pub fn reg_file_hklm(dll: &Path, exe: &Path) -> String {
    let mut out = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    out.push_str(&format!(
        "[HKEY_LOCAL_MACHINE\\Software\\Classes\\CLSID\\{CLSID}]\r\n@=\"slicecast thumbnail provider\"\r\n\"DisableProcessIsolation\"=dword:00000001\r\n\r\n"
    ));
    out.push_str(&format!(
        "[HKEY_LOCAL_MACHINE\\Software\\Classes\\CLSID\\{CLSID}\\InprocServer32]\r\n@=\"{}\"\r\n\"ThreadingModel\"=\"Apartment\"\r\n\r\n",
        dll.display().to_string().replace('\\', "\\\\")
    ));
    for e in EXTS {
        out.push_str(&format!(
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\.{e}\\ShellEx\\{THUMB_IID}]\r\n@=\"{CLSID}\"\r\n\r\n"
        ));
        out.push_str(&format!(
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\.{e}\\shell\\slicecast]\r\n@=\"Open in slicecast\"\r\n\r\n"
        ));
        out.push_str(&format!(
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\.{e}\\shell\\slicecast\\command]\r\n@=\"\\\"{}\\\" --view --layers \\\"%1\\\"\"\r\n\r\n",
            exe.display().to_string().replace('\\', "\\\\")
        ));
    }
    out
}
