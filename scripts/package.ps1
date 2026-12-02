<#
    Собирает переносимый дистрибутив: dist\slicecast\ + zip.
    Запуск:
        powershell -ExecutionPolicy Bypass -File package.ps1
#>
param(
    [string]$Out = "dist"
)

$ErrorActionPreference = "Stop"
$scripts = Split-Path -Parent $MyInvocation.MyCommand.Path
$root = Split-Path -Parent $scripts       # корень репозитория
$ws = $root                              # обе крейты лежат рядом

$msvc = "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\VC\Tools\MSVC\14.51.36231"
if (Test-Path $msvc) { $env:Path = "$msvc\bin\Hostx64\x64;" + $env:Path }
$env:Path = "$env:USERPROFILE\.cargo\bin;" + $env:Path

Write-Host "Сборка slicecast.exe..."
Push-Location (Join-Path $root "slicecast")
cargo +stable-x86_64-pc-windows-msvc build --release --bin slicecast
if ($LASTEXITCODE -ne 0) { Pop-Location; throw "сборка slicecast не удалась" }

Write-Host "Сборка slicecast_shell.dll..."
Push-Location (Join-Path $root "slicecast-shell")
cargo +stable-x86_64-pc-windows-msvc build --release
if ($LASTEXITCODE -ne 0) { Pop-Location; throw "сборка shell не удалась" }
Pop-Location

$dst = Join-Path $root $Out
$pkg = Join-Path $dst "slicecast"
if (Test-Path $pkg) { Remove-Item $pkg -Recurse -Force }
New-Item -ItemType Directory $pkg -Force | Out-Null
New-Item -ItemType Directory (Join-Path $pkg "tools") -Force | Out-Null

Copy-Item (Join-Path $root "target\release\slicecast.exe") $pkg -Force
Copy-Item (Join-Path $root "target\release\slicecast_shell.dll") $pkg -Force

# --- install / uninstall
@'
@echo off
chcp 65001 >nul
echo Registering Explorer thumbnails for sliced files...
"%~dp0slicecast.exe" --register-thumbs
if errorlevel 1 (
    echo Registration failed. Run this from a normal console of your user.
    pause
    exit /b 1
)
echo Restarting Explorer...
taskkill /f /im explorer.exe >nul 2>&1
timeout /t 2 /nobreak >nul
start explorer.exe
echo.
echo Done. Thumbnails will appear for .pwmx .pwmo .ctb .photon .sl1 and others.
echo First thumbnail per file takes a few seconds, later ones are cached.
pause
'@ | Set-Content -Path (Join-Path $pkg "install.cmd") -Encoding ASCII

@'
@echo off
chcp 65001 >nul
echo Removing Explorer thumbnail registration...
"%~dp0slicecast.exe" --unregister-thumbs
taskkill /f /im explorer.exe >nul 2>&1
timeout /t 2 /nobreak >nul
start explorer.exe
echo Done.
pause
'@ | Set-Content -Path (Join-Path $pkg "uninstall.cmd") -Encoding ASCII

@'
slicecast — просмотр нарезок фотополимерника как 3D-модели
==========================================================

Что это
--------
Программа читает нарезанный файл (слои-маски) и показывает его объёмно:
трассирует лучи прямо по маскам слоёв, без построения воксельного объёма
и без пересчёта в STL.

Запуск окна
-----------
  slicecast.exe

Откроется пустое окно. Перетащи в него папку с PNG-слоями или сам
нарезанный файл (.pwmx, .pwms, .pwma, .pwmo, .ctb, .photon, .sl1, .goo).
ЛКМ — вращение, колесо — зум, Esc — выход.

Можно и сразу с файлом:
  slicecast.exe "D:\модель.pwmo"

Миниатюры в Проводнике
----------------------
  1. Запусти install.cmd (права администратора не нужны).
  2. Перезапустится Проводник.
  3. В папке с нарезками включи крупные значки — появятся 3D-миниатюры.

Первая миниатюра каждого файла считается несколько секунд (извлечение
слоёв + инициализация GPU), дальше берётся из кэша.

Снять регистрацию: uninstall.cmd

Нужен UVtools (только для чтения форматов нарезки)
-------------------------------------------------
Программа не умеет сама разбирать .pwmx/.ctb/.photon, для этого нужен
UVtoolsCmd.exe. Варианты:
  * положи UVtoolsCmd.exe в папку tools рядом с slicecast.exe, или
  * положи рядом с slicecast.exe, или
  * установи UVtools (C:\Program Files\UVtools), или
  * добавь его в PATH.

Для простого просмотра папки с PNG-слоями UVtools не нужен вообще.

Где лежит кэш
-------------
  %LOCALAPPDATA%\slicecast\layers  — извлечённые слои
  %LOCALAPPDATA%\slicecast\thumbs  — готовые миниатюры
Если писать туда нельзя, программа сама переключится на %TEMP%\slicecast.

Командная строка (кратко)
-------------------------
  slicecast.exe --view --layers <файл|папка>   открыть окно
  slicecast.exe --gpu --layers <папка> -o out.png --size 900 --ssaa 2
  slicecast.exe --thumb <файл> out.png --thumb-size 256
  slicecast.exe --register-thumbs / --unregister-thumbs
'@ | Set-Content -Path (Join-Path $pkg "README.txt") -Encoding UTF8

@'
Положи сюда UVtoolsCmd.exe, если не хочешь ставить UVtools в систему.
Это нужно только для чтения форматов нарезки (.pwmx, .ctb, .photon, ...).
Для папок с PNG-слоями не требуется.
'@ | Set-Content -Path (Join-Path $pkg "tools\ПОЛОЖИ-СЮДА-UVtoolsCmd.txt") -Encoding UTF8

$zip = Join-Path $dst ("slicecast-" + (Get-Date -Format "yyyy-MM-dd") + ".zip")
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path $pkg -DestinationPath $zip

Write-Host ""
Write-Host ("пакет: " + $pkg) -ForegroundColor Green
Write-Host ("архив: " + $zip + "  (" + [math]::Round((Get-Item $zip).Length/1MB,1) + " МБ)") -ForegroundColor Green
Get-ChildItem $pkg | Select-Object Name, @{n='КБ';e={[math]::Round($_.Length/1KB)}} | Format-Table -AutoSize
Pop-Location
