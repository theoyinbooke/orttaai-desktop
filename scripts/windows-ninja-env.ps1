# Dot-source or execute after `ilammy/msvc-dev-cmd` (arch: x64) on Windows x64.
# Switches CMake (whisper.cpp / ggml / ggml-cuda) from slow MSBuild to Ninja
# while explicitly pinning MSVC cl.exe so CMake never picks MinGW gcc from PATH.
$ErrorActionPreference = 'Stop'

# 1. Verify MSVC cl.exe is active from ilammy/msvc-dev-cmd
$cl = Get-Command cl.exe -ErrorAction SilentlyContinue
if (-not $cl) {
    throw 'cl.exe not found on PATH. Run ilammy/msvc-dev-cmd (arch: x64) before windows-ninja-env.ps1.'
}
Write-Host "Using cl.exe: $($cl.Source)"

# 2. Locate or install Ninja (Visual Studio bundles ninja.exe inside CMake extensions)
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

$env:CMAKE_GENERATOR = 'Ninja'
$env:CMAKE_C_COMPILER = 'cl'
$env:CMAKE_CXX_COMPILER = 'cl'

if ($env:GITHUB_ENV) {
    @(
        "CMAKE_GENERATOR=$env:CMAKE_GENERATOR"
        "CMAKE_C_COMPILER=$env:CMAKE_C_COMPILER"
        "CMAKE_CXX_COMPILER=$env:CMAKE_CXX_COMPILER"
    ) | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
}
