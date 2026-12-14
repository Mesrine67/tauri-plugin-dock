# Compile and run the synthetic bridge worker, not the real Dock renderer.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC not found' }
$dev = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$temp = Join-Path ([IO.Path]::GetTempPath()) ('dock-native-test-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $temp
$oldDev = $env:DOCK_TEST_VCVARS
$oldRoot = $env:DOCK_TEST_ROOT
try {
    $env:DOCK_TEST_VCVARS = $dev
    $env:DOCK_TEST_ROOT = $root
    # Avoid nested cmd.exe quoting differences between Windows PowerShell and pwsh.
    $batch = @'
@echo off
setlocal
call "%DOCK_TEST_VCVARS%" >nul
if errorlevel 1 exit /b 1
cl /nologo /std:c++17 /EHsc /utf-8 /DUNICODE /D_UNICODE /DWIN32_LEAN_AND_MEAN /DNOMINMAX /I"%DOCK_TEST_ROOT%\native\dock\src" "%DOCK_TEST_ROOT%\src\native_bridge.cpp" "%DOCK_TEST_ROOT%\tests\native_bridge_lifecycle.cpp" /Fe:bridge-test.exe /link /SUBSYSTEM:CONSOLE user32.lib
exit /b %errorlevel%
'@
    [IO.File]::WriteAllText((Join-Path $temp 'build.cmd'), $batch, [Text.Encoding]::ASCII)
    Push-Location $temp
    try {
        & cmd.exe /d /c build.cmd
        if ($LASTEXITCODE -ne 0) { throw 'Native bridge test compilation failed' }
        $test = Start-Process -FilePath (Join-Path $temp 'bridge-test.exe') -NoNewWindow -PassThru
        try {
            # Retain the process handle before waiting so ExitCode stays available.
            $null = $test.Handle
            if (!$test.WaitForExit(30000)) {
                $test.Kill()
                $test.WaitForExit()
                throw 'Synthetic bridge test exceeded 30 seconds'
            }
            if ($test.ExitCode -ne 0) { throw "Native bridge test failed: $($test.ExitCode)" }
        } finally { $test.Dispose() }
    } finally { Pop-Location }
} finally {
    $env:DOCK_TEST_VCVARS = $oldDev
    $env:DOCK_TEST_ROOT = $oldRoot
    # Only the unique test directory created by this invocation is removed.
    Remove-Item -LiteralPath $temp -Recurse -Force
}
