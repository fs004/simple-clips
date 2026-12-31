# Builds simple clips.exe. Needs Rust (rustup, MSVC) and the Visual Studio C++ tools, which compile the noise suppression and link.
# Usage:  powershell -ExecutionPolicy Bypass -File build.ps1
#         -Out <path>.exe builds a separate copy and leaves simple clips.exe alone. -Version 1.2.3 is for testing updates; the real one is in Cargo.toml.
param([string]$Out, [string]$Version)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot; $obj = Join-Path $here 'obj'; $exe = if ($Out) { $Out } else { Join-Path $here 'simple clips.exe' }
New-Item -ItemType Directory -Force $obj | Out-Null

$cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe"; if (-not (Test-Path $cargo)) { throw 'Rust not found. Install it from https://rustup.rs (MSVC version).' }
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -prerelease -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw 'Visual Studio C++ tools not found.' }
function Invoke-Tool { $a = @($args | ForEach-Object { $_ }); & $a[0] $a[1..($a.Count - 1)]; if ($LASTEXITCODE) { throw "$($a[0]) failed" } }
function Test-Older($file, $sources) { -not (Test-Path $file) -or @($sources | Where-Object { (Get-Item $_).LastWriteTime -gt (Get-Item $file).LastWriteTime }).Count }

# The version goes in the exe's properties too, and in Cargo.lock.
$real = [regex]::Match([IO.File]::ReadAllText("$here\Cargo.toml"), '(?m)^version = "(\d+\.\d+\.\d+)"').Groups[1].Value; if (-not $real) { throw 'Cargo.toml needs a version like 1.2.3' }
$lock = [IO.File]::ReadAllText("$here\Cargo.lock"); $fixed = [regex]::Replace($lock, '(name = "simple-clips"\r?\nversion = ")[^"]*', "`${1}$real"); if ($fixed -ne $lock) { [IO.File]::WriteAllText("$here\Cargo.lock", $fixed) }
if (-not $Version) { $Version = $real }; $env:SIMPLE_CLIPS_VERSION = $Version
$head = "#define VERSION_N $($Version.Replace('.', ',')),0`n#define VERSION_S `"$Version`"`n"; if (-not (Test-Path "$obj\version.h") -or [IO.File]::ReadAllText("$obj\version.h") -ne $head) { [IO.File]::WriteAllText("$obj\version.h", $head) }

$shaders = 'vs_full', 'vs_quad', 'ps_scale', 'ps_copy', 'ps_y', 'ps_uv'; $rn = "$here\third_party\rnnoise"
if ((Test-Older "$obj\ps_uv.cso" "$here\src\shaders.hlsl") -or (Test-Older "$obj\app.res" "$here\src\app.rc", "$here\src\app.manifest", "$obj\version.h", "$here\assets\on.ico") -or -not (Test-Path "$obj\rnnoise.lib")) {
    cmd /c "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" >nul 2>nul && set" | ForEach-Object { if ($_ -match '^([^=]+)=(.*)$') { Set-Item "env:$($matches[1])" $matches[2] } }
    foreach ($e in $shaders) { Invoke-Tool fxc /nologo /O3 /T "$($e.Substring(0,2))_5_0" /E $e /Fo "$obj\$e.cso" "$here\src\shaders.hlsl" | Out-Null }
    Invoke-Tool rc /nologo "/I$obj" /fo "$obj\app.res" "$here\src\app.rc"
    if (-not (Test-Path "$obj\rnnoise.lib")) {
        New-Item -ItemType Directory -Force "$obj\rn" | Out-Null
        $c = 'denoise', 'rnn', 'pitch', 'kiss_fft', 'celt_lpc', 'nnet', 'nnet_default', 'parse_lpcnet_weights', 'rnnoise_data', 'rnnoise_tables' | ForEach-Object { "$rn\src\$_.c" }
        Invoke-Tool cl /nologo /c /MT /O2 /fp:fast /arch:AVX2 /D__SSE2__ /D__SSE4_1__ /D__FMA__ /D_USE_MATH_DEFINES /DRNNOISE_BUILD /w "/I$rn\include" "/I$rn\src" "/Fo$obj/rn/" @c
        Invoke-Tool lib /nologo "/out:$obj\rnnoise.lib" (Get-ChildItem "$obj\rn\*.obj" | ForEach-Object FullName)
    }
}
# Rust puts source paths in the exe, with your user name in them. Shorten those.
$private = "build.rustflags=['--remap-path-prefix=$env:USERPROFILE\.cargo=cargo','--remap-path-prefix=$env:USERPROFILE\.rustup=rustup','--remap-path-prefix=$here=.']"
Push-Location $here
try { $ErrorActionPreference = 'Continue'; & $cargo build --release --locked --config $private; if ($LASTEXITCODE) { throw 'cargo build failed' } } finally { Pop-Location; $ErrorActionPreference = 'Stop' }

# Leave a running copy alone: move its exe aside. It keeps running, and the new one starts next time (and removes the old file).
if (Get-Process 'simple clips' -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }) {
    $old = "$here\simple clips.old.exe"; if (Test-Path $old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }
    if (-not (Test-Path $old)) { Move-Item $exe $old }
    Write-Host 'simple clips is running. Quit and reopen it to use the new version.'
}
Copy-Item "$obj\cargo\x86_64-pc-windows-msvc\release\simple-clips.exe" $exe -Force
Write-Host ("Built {0} ({1:n1} MB)" -f $exe, ((Get-Item $exe).Length / 1MB))
# The setup file is the same program with a mark at the end; see src\setup.rs.
$setup = if ($Out) { $Out -replace '\.exe$', '-setup.exe' } else { New-Item -ItemType Directory -Force "$here\dist" | Out-Null; "$here\dist\simple-clips-setup.exe" }
[IO.File]::WriteAllBytes($setup, [IO.File]::ReadAllBytes($exe) + [Text.Encoding]::ASCII.GetBytes("`0simple clips setup"))
Write-Host "Built $setup, version $Version"
