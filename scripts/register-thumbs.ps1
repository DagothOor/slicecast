<#
    Register Explorer thumbnails for sliced files (per-user, no admin needed).
    Writes only to HKCU\Software\Classes.

    Run:
        powershell -ExecutionPolicy Bypass -File register-thumbs.ps1

    Switches:
        -NoExplorer   do not restart Explorer
        -Unregister   remove registration
#>
param(
    [switch]$NoExplorer,
    [switch]$Unregister
)

$CLSID     = "{8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}"
$THUMB_IID = "{E357FCCD-A995-4576-B01F-234630154E96}"
$EXTS = @("pwmx", "pwms", "pwma", "pwmo", "ctb", "cbddlp", "photon", "photons", "sl1", "goo", "fdg")

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe = Join-Path $root "target\release\slicecast.exe"
$dllSrc = Join-Path $root "..\slicecast-shell\target\release\slicecast_shell.dll"
$dll = Join-Path $root "target\release\slicecast_shell.dll"

if ($Unregister) {
    foreach ($e in $EXTS) {
        Remove-Item "HKCU:\Software\Classes\.$e\ShellEx\$THUMB_IID" -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item "HKCU:\Software\Classes\.$e\shell\slicecast" -Recurse -Force -ErrorAction SilentlyContinue
    }
    Remove-Item "HKCU:\Software\Classes\CLSID\$CLSID" -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "unregistered" -ForegroundColor Yellow
    if (-not $NoExplorer) { Stop-Process -Name explorer -Force -ErrorAction SilentlyContinue }
    exit 0
}

if (-not (Test-Path $dll) -and (Test-Path $dllSrc)) {
    Copy-Item $dllSrc $dll -Force
    Write-Host "dll copied next to exe"
}
if (-not (Test-Path $dll)) {
    Write-Host "slicecast_shell.dll not found; build it: cargo build --release (in slicecast-shell)" -ForegroundColor Red
    exit 2
}
if (-not (Test-Path $exe)) {
    Write-Host "slicecast.exe not found (build it first)" -ForegroundColor Red
    exit 2
}
Write-Host "dll: $dll"
Write-Host "exe: $exe"

# --- 1) always produce a .reg fallback first
$regPath = Join-Path $root "slicecast-thumbs.reg"
$escDll = $dll.Replace('\', '\\')
$escExe = $exe.Replace('\', '\\')
$lines = New-Object System.Collections.Generic.List[string]
$lines.Add("Windows Registry Editor Version 5.00")
$lines.Add("")
$lines.Add("[HKEY_CURRENT_USER\Software\Classes\CLSID\$CLSID]")
$lines.Add('@="slicecast thumbnail provider"')
$lines.Add('"DisableProcessIsolation"=dword:00000001')
$lines.Add("")
$lines.Add("[HKEY_CURRENT_USER\Software\Classes\CLSID\$CLSID\InprocServer32]")
$lines.Add('@="' + $escDll + '"')
$lines.Add('"ThreadingModel"="Apartment"')
$lines.Add("")
foreach ($e in $EXTS) {
    $lines.Add("[HKEY_CURRENT_USER\Software\Classes\.$e\ShellEx\$THUMB_IID]")
    $lines.Add('@="' + $CLSID + '"')
    $lines.Add("")
    $lines.Add("[HKEY_CURRENT_USER\Software\Classes\SystemFileAssociations\.$e\ShellEx\$THUMB_IID]")
    $lines.Add('@="' + $CLSID + '"')
    $lines.Add("")
    $progid = (Get-ItemProperty "Registry::HKEY_CLASSES_ROOT\.$e" -ErrorAction SilentlyContinue).'(default)'
    if ($progid) {
        $lines.Add("[HKEY_CURRENT_USER\Software\Classes\$progid\ShellEx\$THUMB_IID]")
        $lines.Add('@="' + $CLSID + '"')
        $lines.Add("")
    }
    $lines.Add("[HKEY_CURRENT_USER\Software\Classes\.$e\shell\slicecast]")
    $lines.Add('@="Open in slicecast"')
    $lines.Add("")
    $lines.Add("[HKEY_CURRENT_USER\Software\Classes\.$e\shell\slicecast\command]")
    $lines.Add('@="\"' + $escExe + '\" --view --layers \"%1\""')
    $lines.Add("")
}
$lines | Set-Content -Path $regPath -Encoding Unicode
Write-Host "reg fallback: $regPath"

# --- 2) try direct writes
function PutDword([string]$path, [string]$name, [int]$value) {
    $key = "HKCU:\$path"
    if (-not (Test-Path $key)) { New-Item -Path $key -Force -ErrorAction Stop | Out-Null }
    New-ItemProperty -Path $key -Name $name -Value $value -PropertyType DWord -Force -ErrorAction Stop | Out-Null
}

function Put([string]$path, [string]$name, [string]$value) {
    $key = "HKCU:\$path"
    if (-not (Test-Path $key)) { New-Item -Path $key -Force -ErrorAction Stop | Out-Null }
    if ($name -eq "") { Set-Item -Path $key -Value $value -ErrorAction Stop }
    else { New-ItemProperty -Path $key -Name $name -Value $value -PropertyType String -Force -ErrorAction Stop | Out-Null }
}

$denied = $false
try {
    Put "Software\Classes\CLSID\$CLSID" "" "slicecast thumbnail provider"
    # без этого оболочка грузит обработчик в изолированный процесс, и он не работает
    PutDword "Software\Classes\CLSID\$CLSID" "DisableProcessIsolation" 1
    Put "Software\Classes\CLSID\$CLSID\InprocServer32" "" $dll
    Put "Software\Classes\CLSID\$CLSID\InprocServer32" "ThreadingModel" "Apartment"
    foreach ($e in $EXTS) {
        Put "Software\Classes\.$e\ShellEx\$THUMB_IID" "" $CLSID
        Put "Software\Classes\.$e\shell\slicecast" "" "Open in slicecast"
        Put "Software\Classes\.$e\shell\slicecast\command" "" ('"{0}" --view --layers "%1"' -f $exe)

        # оболочка ищет обработчик и по ProgID, и через SystemFileAssociations
        $progid = (Get-ItemProperty "Registry::HKEY_CLASSES_ROOT\.$e" -ErrorAction SilentlyContinue).'(default)'
        if ($progid) {
            Put "Software\Classes\$progid\ShellEx\$THUMB_IID" "" $CLSID
            Write-Host "  .$e -> ProgID $progid"
        }
        Put "Software\Classes\SystemFileAssociations\.$e\ShellEx\$THUMB_IID" "" $CLSID
    }
} catch {
    $denied = $true
    Write-Host ("registry write denied: {0}" -f $_.Exception.Message) -ForegroundColor Red
}

# --- 3) verify
$ok = 0
foreach ($e in $EXTS) {
    $p = "Registry::HKEY_CLASSES_ROOT\.$e\ShellEx\$THUMB_IID"
    if (Test-Path $p) {
        if ((Get-ItemProperty $p -ErrorAction SilentlyContinue).'(default)' -eq $CLSID) { $ok++ }
    }
}
Write-Host ("registered extensions: {0} of {1}" -f $ok, $EXTS.Count) -ForegroundColor Green

if ($ok -eq 0) {
    Write-Host ""
    Write-Host "Direct registry write is blocked here." -ForegroundColor Yellow
    Write-Host "Double-click this file in Explorer (it writes to your own HKCU):" -ForegroundColor Yellow
    Write-Host "  $regPath" -ForegroundColor Cyan
    Write-Host "Then restart Explorer: taskkill /f /im explorer.exe & start explorer.exe"
    exit 3
}

if (-not $NoExplorer) {
    Write-Host "restarting Explorer..." -ForegroundColor Yellow
    Stop-Process -Name explorer -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2
    if (-not (Get-Process explorer -ErrorAction SilentlyContinue)) { Start-Process explorer.exe }
    Write-Host "done. Open the folder with sliced files; first thumbnail takes ~2-4 s per file."
} else {
    Write-Host "Explorer not restarted - restart it manually."
}
