# Dot-source or execute before building native Windows ARM64 (aarch64-pc-windows-msvc).
# whisper.cpp's ggml ARM backend rejects MSVC cl.exe and requires Clang (clang-cl),
# paired with Ninja so cmake-rs invokes clang-cl directly with /MT static CRT flags.
$ErrorActionPreference = 'Stop'

# 1. Locate or install Ninja
$ninja = Get-Command ninja -ErrorAction SilentlyContinue
if (-not $ninja) {
    $candidates = @(
        Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe' -ErrorAction SilentlyContinue
        Get-ChildItem 'C:\Program Files (x86)\Microsoft Visual Studio\*\*\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe' -ErrorAction SilentlyContinue
    )
    if ($candidates) {
        $ninjaDir = $candidates[0].DirectoryName
        $env:PATH = "$ninjaDir;$env:PATH"
        if ($env:GITHUB_PATH) { $ninjaDir | Out-File -Append -Encoding utf8 $env:GITHUB_PATH }
        $ninja = Get-Command ninja -ErrorAction SilentlyContinue
    }
}
if (-not $ninja) {
    Write-Host 'Installing Ninja via winget...'
    winget install -e --id Ninja-build.Ninja --accept-source-agreements --accept-package-agreements --silent
    $env:PATH = [System.Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [System.Environment]::GetEnvironmentVariable('Path', 'User')
    $ninja = Get-Command ninja -ErrorAction Stop
    if ($env:GITHUB_PATH) { (Split-Path $ninja.Source) | Out-File -Append -Encoding utf8 $env:GITHUB_PATH }
}
Write-Host "Using ninja: $($ninja.Source)"

# 2. Locate or install clang-cl + libclang.dll (prefer native ARM64 LLVM)
function Find-ClangDir {
    $dirs = @(
        (Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\Llvm\ARM64\bin' -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName)
        'C:\Program Files\LLVM\bin'
        (Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\Llvm\x64\bin' -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName)
    ) | Where-Object { $_ -and (Test-Path (Join-Path $_ 'clang-cl.exe')) }
    if ($dirs) { return $dirs[0] }
    $cmd = Get-Command clang-cl -ErrorAction SilentlyContinue
    if ($cmd) { return Split-Path $cmd.Source }
    return $null
}

$clangDir = Find-ClangDir
if (-not $clangDir) {
    Write-Host 'Installing LLVM (clang-cl + libclang) via winget...'
    winget install -e --id LLVM.LLVM --accept-source-agreements --accept-package-agreements --silent
    $clangDir = Find-ClangDir
}
if (-not $clangDir) {
    throw 'clang-cl.exe not found after LLVM setup.'
}

$clangCl = (Join-Path $clangDir 'clang-cl.exe') -replace '\\', '/'
Write-Host "Using clang-cl: $clangCl"

$env:PATH = "$clangDir;$env:PATH"
if ($env:GITHUB_PATH) { $clangDir | Out-File -Append -Encoding utf8 $env:GITHUB_PATH }

# CMake + ggml ARM64 portable baseline (all Windows 11 ARM64 CPUs support ARMv8.2-A + dotprod + fp16)
$env:CMAKE_GENERATOR = 'Ninja'
$env:CMAKE_C_COMPILER = $clangCl
$env:CMAKE_CXX_COMPILER = $clangCl
$env:CMAKE_C_COMPILER_TARGET = 'aarch64-pc-windows-msvc'
$env:CMAKE_CXX_COMPILER_TARGET = 'aarch64-pc-windows-msvc'
$env:GGML_CPU_ARM_ARCH = 'armv8.2-a+dotprod+fp16'

if (Test-Path (Join-Path $clangDir 'libclang.dll')) {
    $env:LIBCLANG_PATH = $clangDir
    Write-Host "Using LIBCLANG_PATH: $clangDir"
}

if ($env:GITHUB_ENV) {
    @(
        "CMAKE_GENERATOR=$env:CMAKE_GENERATOR"
        "CMAKE_C_COMPILER=$env:CMAKE_C_COMPILER"
        "CMAKE_CXX_COMPILER=$env:CMAKE_CXX_COMPILER"
        "CMAKE_C_COMPILER_TARGET=$env:CMAKE_C_COMPILER_TARGET"
        "CMAKE_CXX_COMPILER_TARGET=$env:CMAKE_CXX_COMPILER_TARGET"
        "GGML_CPU_ARM_ARCH=$env:GGML_CPU_ARM_ARCH"
    ) | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
    if ($env:LIBCLANG_PATH) {
        "LIBCLANG_PATH=$env:LIBCLANG_PATH" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
    }
}
