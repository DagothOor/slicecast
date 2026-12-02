# Одна кнопка: проверяет всё, что нужно для миниатюр, и пишет отчёт.
# Запуск: diagnose.cmd (двойной клик) или
#   powershell -ExecutionPolicy Bypass -File diagnose.ps1
param(
    [string]$Dll = (Join-Path $env:LOCALAPPDATA "slicecast\slicecast_shell.dll"),
    [string]$Exe = (Join-Path $env:LOCALAPPDATA "slicecast\slicecast.exe"),
    [string]$TestFile = ""
)

$out = Join-Path $env:TEMP "slicecast-diagnose.txt"
$lines = New-Object System.Collections.Generic.List[string]
function Say([string]$s) {
    Write-Host $s
    $lines.Add($s)
}

Say "=== slicecast diagnose ==="
Say ("время: " + (Get-Date -Format "yyyy-MM-dd HH:mm:ss"))
Say ("ОС: " + [System.Environment]::OSVersion.VersionString)
Say ("explorer.exe: " + (Get-Item "$env:WINDIR\explorer.exe").VersionInfo.FileVersion)
Say ""

# --- 1. файлы
Say "--- файлы ---"
foreach ($p in @($Dll, $Exe)) {
    if (Test-Path $p) {
        $i = Get-Item $p
        Say ("ЕСТЬ  {0}  {1} байт  {2}" -f $p, $i.Length, $i.LastWriteTime)
    } else {
        Say ("НЕТ   {0}" -f $p)
    }
}
Say ""

# --- 2. реестр
$CLSID = "{8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}"
$THUMB = "{E357FCCD-A995-4576-B01F-234630154E96}"
Say "--- реестр ---"
$cls = "HKCU:\Software\Classes\CLSID\$CLSID"
if (Test-Path $cls) {
    $v = Get-ItemProperty $cls -ErrorAction SilentlyContinue
    Say ("CLSID default: " + $v.'(default)')
    Say ("DisableProcessIsolation: " + $v.DisableProcessIsolation)
} else { Say "CLSID ключа нет" }
$inproc = "$cls\InprocServer32"
if (Test-Path $inproc) {
    $v = Get-ItemProperty $inproc -ErrorAction SilentlyContinue
    Say ("InprocServer32: " + $v.'(default)')
    Say ("ThreadingModel: " + $v.ThreadingModel)
    if ($v.'(default)' -and (Test-Path $v.'(default)')) { Say "  файл по этому пути существует" }
    else { Say "  ФАЙЛА ПО ЭТОМУ ПУТИ НЕТ" }
} else { Say "InprocServer32 ключа нет" }

foreach ($k in @(
    "HKCU:\Software\Classes\.pwmo\ShellEx\$THUMB",
    "HKCU:\Software\Classes\.pwmx\ShellEx\$THUMB",
    "HKCU:\Software\Classes\SystemFileAssociations\.pwmo\ShellEx\$THUMB",
    "HKCU:\Software\Classes\PhotonWorkShop\ShellEx\$THUMB"
)) {
    if (Test-Path $k) { Say ("{0} -> {1}" -f $k, (Get-ItemProperty $k).'(default)') }
    else { Say ("{0} -> НЕТ" -f $k) }
}
Say ""

# --- 3. загрузка dll и создание объекта
Say "--- COM ---"
if (Test-Path $Dll) {
    $code = @'
using System;
using System.Runtime.InteropServices;
public static class Diag {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr LoadLibraryW(string p);
    [DllImport("kernel32.dll", CharSet = CharSet.Ansi)]
    public static extern IntPtr GetProcAddress(IntPtr h, string n);
    [DllImport("ole32.dll")]
    public static extern int CoInitializeEx(IntPtr p, uint f);
    [DllImport("ole32.dll")]
    public static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, uint ctx, ref Guid iid, out IntPtr ppv);
    public static string TryLoad(string dll) {
        IntPtr h = LoadLibraryW(dll);
        if (h == IntPtr.Zero) return "LoadLibrary FAIL " + Marshal.GetLastWin32Error();
        IntPtr p1 = GetProcAddress(h, "DllGetClassObject");
        IntPtr p2 = GetProcAddress(h, "DllCanUnloadNow");
        return "LoadLibrary OK, DllGetClassObject=" + (p1 != IntPtr.Zero) + ", DllCanUnloadNow=" + (p2 != IntPtr.Zero);
    }
    public static string TryCreate() {
        CoInitializeEx(IntPtr.Zero, 2);
        Guid clsid = new Guid("8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10");
        Guid iid = new Guid("E357FCCD-A995-4576-B01F-234630154E96");
        IntPtr p;
        int hr = CoCreateInstance(ref clsid, IntPtr.Zero, 5, ref iid, out p);
        if (hr != 0) return "CoCreateInstance FAIL 0x" + hr.ToString("X8");
        Marshal.Release(p);
        return "CoCreateInstance OK";
    }
}
'@
    Add-Type -TypeDefinition $code -ErrorAction SilentlyContinue
    Say ([Diag]::TryLoad($Dll))
    Say ([Diag]::TryCreate())
} else { Say "dll нет, COM не проверить" }
Say ""

# --- 4. движок: рендер миниатюры напрямую
Say "--- движок ---"
if (-not $TestFile) {
    $scan = if ($env:SLICECAST_TEST_DIR) { $env:SLICECAST_TEST_DIR } else { Join-Path $PSScriptRoot ".." }
    $cand = Get-ChildItem $scan -Recurse -Filter *.pwmo -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cand) { $TestFile = $cand.FullName }
}
if ($TestFile -and (Test-Path $TestFile) -and (Test-Path $Exe)) {
    Say ("файл: " + $TestFile)
    $png = Join-Path $env:TEMP "slicecast-diag-thumb.png"
    Remove-Item $png -ErrorAction SilentlyContinue
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $err = & $Exe --thumb $TestFile $png --thumb-size 256 --thumb-ssaa 2 --thumb-aa 1 2>&1
    $code2 = $LASTEXITCODE
    Say ("exit=" + $code2 + "  время=" + [math]::Round($sw.Elapsed.TotalSeconds,1) + " с  png=" + (Test-Path $png))
    foreach ($e in $err) { Say ("  " + $e) }
} else {
    Say "нет тестового файла или exe"
}
Say ""

# --- 5. запущен ли обработчик Проводником
Say "--- журнал обработчика ---"
$log1 = Join-Path $env:TEMP "slicecast-shell.log"
if (Test-Path $log1) {
    $lw = (Get-Item $log1).LastWriteTime
    Say ("есть, изменён " + $lw + ", строк " + (Get-Content $log1 | Measure-Object).Count)
    Get-Content $log1 -Tail 5 | ForEach-Object { Say ("  " + $_) }
} else { Say "лога нет (Проводник обработчик не вызывал)" }
$log2 = Join-Path $env:TEMP "slicecast-thumb-errors.log"
if (Test-Path $log2) { Get-Content $log2 -Tail 5 | ForEach-Object { Say ("  err: " + $_) } }

$lines | Set-Content -Path $out -Encoding UTF8
Say ""
Say ("отчёт: " + $out)
