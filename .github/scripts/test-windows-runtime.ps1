param([Parameter(Mandatory)][string]$Binary)

$ErrorActionPreference = 'Stop'
# The runner has the Visual C++ Redistributable installed. A launch test
# there would miss a dependency that prevents startup on a clean Windows PC.
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$dumpbin = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
    -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' | Select-Object -First 1
if (!$dumpbin) { throw 'Cannot find dumpbin.exe in the MSVC toolchain' }

$imports = & $dumpbin /nologo /dependents $Binary
if ($LASTEXITCODE -ne 0) { throw "Cannot inspect $Binary" }
$runtime = $imports -match '^\s*(vcruntime|msvcp|concrt)\d+.*\.dll\s*$'
if ($runtime) { throw "$Binary requires the Visual C++ Redistributable: $($runtime -join ', ')" }
Write-Output "$Binary has no Visual C++ Redistributable imports"
