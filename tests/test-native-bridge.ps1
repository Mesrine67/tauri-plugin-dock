# Compile and run the synthetic bridge worker, not the real Dock renderer.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC not found' }
$dev = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$temp = Join-Path ([IO.Path]::GetTempPath()) ('dock-native-test-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $temp
try {
    Push-Location $temp
    try {
        $command = '""{0}" >nul && cl /nologo /std:c++17 /EHsc /utf-8 /DUNICODE /D_UNICODE /DWIN32_LEAN_AND_MEAN /DNOMINMAX /I"{1}\native\dock\src" "{1}\src\native_bridge.cpp" "{1}\tests\native_bridge_lifecycle.cpp" /Fe:bridge-test.exe /link user32.lib"' -f $dev,$root
        & cmd.exe /d /s /c $command
        if ($LASTEXITCODE -ne 0) { throw 'Native bridge test compilation failed' }
        $test = Start-Process -FilePath (Join-Path $temp 'bridge-test.exe') -NoNewWindow -PassThru
        # Retain the process handle before waiting so ExitCode stays available.
        $null = $test.Handle
        if (!$test.WaitForExit(30000)) {
            $test.Kill()
            throw 'Synthetic bridge test exceeded 30 seconds'
        }
        if ($test.ExitCode -ne 0) { throw "Native bridge test failed: $($test.ExitCode)" }
    } finally { Pop-Location }
} finally {
    # Only the unique test directory created by this invocation is removed.
    Remove-Item -LiteralPath $temp -Recurse -Force
}
