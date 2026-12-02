<#
    Removes every system change made by the thumbnail setup:
      HKCU\Software\Classes\CLSID\{8F2A1B7C-...}          (COM class + DisableProcessIsolation)
      HKCU\Software\Classes\.<ext>\ShellEx\{E357FCCD-...}  (thumbnail handler)
      HKCU\Software\Classes\.<ext>\shell\slicecast         (context menu verb)
      HKCU\Software\Classes\SystemFileAssociations\.<ext>\ShellEx\{...}
      HKCU\Software\Classes\<ProgID>\ShellEx\{...}
      the same under HKLM if running elevated
      leftover temp files and the app cache (optionally)

    Run:
        powershell -ExecutionPolicy Bypass -File unregister-all.ps1
        powershell -ExecutionPolicy Bypass -File unregister-all.ps1 -RemoveCache
#>
param(
    [switch]$NoExplorer,
    [switch]$RemoveCache
)

$CLSID = "{8F2A1B7C-3D4E-4F60-9A11-5C2D7E9B4A10}"
$THUMB = "{E357FCCD-A995-4576-B01F-234630154E96}"
$EXTS = @("pwmx", "pwms", "pwma", "pwmo", "ctb", "cbddlp", "photon", "photons", "sl1", "goo", "fdg")

function Remove-Key([string]$p) {
    if (Test-Path $p) {
        try { Remove-Item $p -Recurse -Force -ErrorAction Stop; Write-Host "removed  $p" }
        catch { Write-Host ("FAILED   {0}: {1}" -f $p, $_.Exception.Message) -ForegroundColor Red }
    }
}

$hives = @("HKCU:")
if (([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $hives += "HKLM:"
}

foreach ($h in $hives) {
    Write-Host "=== $h ===" -ForegroundColor Cyan
    Remove-Key "$h\Software\Classes\CLSID\$CLSID"
    foreach ($e in $EXTS) {
        Remove-Key "$h\Software\Classes\.$e\ShellEx\$THUMB"
        Remove-Key "$h\Software\Classes\.$e\shell\slicecast"
        Remove-Key "$h\Software\Classes\SystemFileAssociations\.$e\ShellEx\$THUMB"
        # drop now-empty parents
        foreach ($parent in @("$h\Software\Classes\.$e\ShellEx", "$h\Software\Classes\SystemFileAssociations\.$e\ShellEx", "$h\Software\Classes\SystemFileAssociations\.$e")) {
            if ((Test-Path $parent) -and -not (Get-ChildItem $parent -ErrorAction SilentlyContinue)) {
                Remove-Item $parent -Force -ErrorAction SilentlyContinue
            }
        }
    }
    Remove-Key "$h\Software\Classes\PhotonWorkShop\ShellEx\$THUMB"
    if ((Test-Path "$h\Software\Classes\PhotonWorkShop\ShellEx") -and -not (Get-ChildItem "$h\Software\Classes\PhotonWorkShop\ShellEx" -ErrorAction SilentlyContinue)) {
        Remove-Item "$h\Software\Classes\PhotonWorkShop\ShellEx" -Force -ErrorAction SilentlyContinue
    }
}

# --- temp leftovers
Write-Host "=== temp ===" -ForegroundColor Cyan
foreach ($pat in @("slicecast-shell.log", "slicecast-viewer.log", "slicecast-in-*.pwmx", "slicecast-in-*.ctb", "slicecast-in-*.sl1", "slicecast-thumb-*.png")) {
    Get-ChildItem (Join-Path $env:TEMP $pat) -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item $_.FullName -Force -ErrorAction SilentlyContinue
        Write-Host ("removed  {0}" -f $_.FullName)
    }
}

if ($RemoveCache) {
    Write-Host "=== app cache ===" -ForegroundColor Cyan
    foreach ($dir in @((Join-Path $env:LOCALAPPDATA "slicecast"), (Join-Path $env:APPDATA "slicecast"))) {
        if (Test-Path $dir) {
            Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
            Write-Host ("removed  {0}" -f $dir)
        }
    }
}

# --- verify
Write-Host ""
Write-Host "=== verify ===" -ForegroundColor Cyan
$left = 0
foreach ($h in @("HKCU:", "HKLM:")) {
    if (Test-Path "$h\Software\Classes\CLSID\$CLSID") { $left++; Write-Host "still there: $h CLSID" -ForegroundColor Red }
    foreach ($e in $EXTS) {
        foreach ($p in @("$h\Software\Classes\.$e\ShellEx\$THUMB",
                         "$h\Software\Classes\.$e\shell\slicecast",
                         "$h\Software\Classes\SystemFileAssociations\.$e\ShellEx\$THUMB")) {
            if (Test-Path $p) { $left++; Write-Host "still there: $p" -ForegroundColor Red }
        }
    }
    if (Test-Path "$h\Software\Classes\PhotonWorkShop\ShellEx\$THUMB") { $left++; Write-Host "still there: $h PhotonWorkShop" -ForegroundColor Red }
}
if ($left -eq 0) {
    Write-Host "clean: no slicecast keys left" -ForegroundColor Green
} else {
    Write-Host ("{0} keys still present - run elevated to clean HKLM" -f $left) -ForegroundColor Yellow
}

if (-not $NoExplorer) {
    Write-Host "restarting Explorer..." -ForegroundColor Yellow
    Stop-Process -Name explorer -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2
    if (-not (Get-Process explorer -ErrorAction SilentlyContinue)) { Start-Process explorer.exe }
}
Write-Host "done."
