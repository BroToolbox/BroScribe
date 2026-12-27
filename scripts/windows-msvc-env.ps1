# Load Visual Studio's x64 build environment into the next steps of a GitHub
# Actions job on Windows (ci.yml and release.yml).
$ErrorActionPreference = 'Stop'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'Visual Studio C++ tools are required.' }
$env:BROSCRIBE_VSDEVCMD = Join-Path $vs 'Common7/Tools/VsDevCmd.bat'
Push-Location $env:RUNNER_TEMP
try {
  @('call "%BROSCRIBE_VSDEVCMD%" -no_logo -host_arch=x64 -arch=x64 >nul',
    'if errorlevel 1 exit /b 1', 'set') | Set-Content -Encoding ascii broscribe-msvc.cmd
  $variables = & cmd.exe /d /c broscribe-msvc.cmd
  if ($LASTEXITCODE -ne 0) { throw 'Visual Studio environment setup failed.' }
} finally {
  Remove-Item -Force broscribe-msvc.cmd -ErrorAction SilentlyContinue
  Pop-Location
}
$allowed = '^(INCLUDE|LIB|LIBPATH|VCToolsInstallDir|VCINSTALLDIR|VSINSTALLDIR|WindowsSdkDir|WindowsSDKVersion|WindowsSdkBinPath|WindowsSdkVerBinPath|UniversalCRTSdkDir|UCRTVersion)='
$variables | Where-Object { $_ -match $allowed } | Add-Content $env:GITHUB_ENV
$vc = ($variables | Where-Object { $_ -match '^VCToolsInstallDir=' }) -replace '^VCToolsInstallDir=', ''
if (!$vc) { throw 'MSVC tool path is missing.' }
Join-Path $vc 'bin/Hostx64/x64' | Add-Content $env:GITHUB_PATH
"BROSCRIBE_MSVC_BIN=$(Join-Path $vc 'bin/Hostx64/x64')" | Add-Content $env:GITHUB_ENV
# Expose Windows SDK x64 tools (rc.exe, mt.exe) on PATH for CMake+Ninja.
$sdkBin = ($variables | Where-Object { $_ -match '^WindowsSdkVerBinPath=' }) -replace '^WindowsSdkVerBinPath=', ''
if ($sdkBin -and (Test-Path (Join-Path $sdkBin 'x64/rc.exe'))) {
  Join-Path $sdkBin 'x64' | Add-Content $env:GITHUB_PATH
}
# Use Visual Studio's bundled Ninja for whisper.cpp instead of MSBuild
# (faster parallel C++ compilation and avoids orphan vctip processes).
$ninjaDir = Join-Path $vs 'Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja'
if (Test-Path (Join-Path $ninjaDir 'ninja.exe')) {
  $ninjaDir | Add-Content $env:GITHUB_PATH
  'CMAKE_GENERATOR=Ninja' | Add-Content $env:GITHUB_ENV
} elseif (Get-Command ninja.exe -ErrorAction SilentlyContinue) {
  'CMAKE_GENERATOR=Ninja' | Add-Content $env:GITHUB_ENV
}
"CARGO_TARGET_DIR=$(Join-Path $env:RUNNER_TEMP 'bs')" | Add-Content $env:GITHUB_ENV
# Default dev/test builds to line tables when the workflow did not specify
# CARGO_PROFILE_DEV_DEBUG (release.yml keeps line tables; ci.yml sets 0).
# The release profile is unchanged and keeps line-table PDBs for packaging.
if ([string]::IsNullOrEmpty($env:CARGO_PROFILE_DEV_DEBUG)) {
  'CARGO_PROFILE_DEV_DEBUG=line-tables-only' | Add-Content $env:GITHUB_ENV
}
