# Run one library's tests without keeping Cargo's output executable open on Windows.
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('desktop', 'engine', 'transaction', 'formats', 'i18n')]
    [string]$Scope,
    [string[]]$Filter = @(),
    [ValidateRange(1, 64)]
    [int]$Threads = 2,
    [ValidateRange(1, 64)]
    [int]$Jobs,
    [switch]$OptimizeUi,
    [switch]$Ignored,
    [switch]$NoCapture
)

$ErrorActionPreference = 'Stop'
$package = if ($Scope -eq 'desktop') { 'rillsql' } else { "rillsql-$Scope" }
$manifest = Join-Path $PSScriptRoot '../src-tauri/Cargo.toml'
# These overrides are scoped to this invocation. The first run builds a separate
# copy of the renderer dependencies. Keep the workbench itself incremental.
$cargoArgs = @()
if ($PSBoundParameters.ContainsKey('Jobs')) { $cargoArgs += @('--jobs', "$Jobs") }
if ($OptimizeUi) {
    if ($Scope -ne 'desktop') { throw '-OptimizeUi applies only to -Scope desktop.' }
    foreach ($dependency in 'gpui-pre', 'gpui-base', 'gpui-component', 'gpui-kit', 'taffy', 'gpui-pre-windows') {
        $cargoArgs += @('--config', "profile.test.package.$dependency.opt-level=2")
    }
}
$timer = [Diagnostics.Stopwatch]::StartNew()
$artifacts = @(& cargo test --manifest-path $manifest --locked -p $package --lib --no-run @cargoArgs --message-format=json-render-diagnostics |
    Where-Object { $_ -match '"reason":"compiler-artifact"' -and $_ -match '"executable":"' } |
    ForEach-Object { ConvertFrom-Json -InputObject $_ } |
    Where-Object { $_.profile.test -and $_.target.kind[0] -in @('lib', 'rlib') })
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ($artifacts.Count -ne 1) { throw "Expected one library test executable for $package." }
$artifact = $artifacts[0]
$buildSeconds = $timer.Elapsed.TotalSeconds
$parent = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).ProviderPath
$name = 'rillsql-test-' + [guid]::NewGuid().ToString('N')
$scratch = [IO.Path]::Combine($parent, $name)
$oldTemp, $oldTmp = $env:TEMP, $env:TMP
$exitCode = 1
$matched = $false
$null = New-Item -ItemType Directory -Path $scratch
try {
    $exe = Join-Path $scratch ([IO.Path]::GetFileName($artifact.executable))
    Copy-Item -LiteralPath $artifact.executable -Destination $exe
    $env:TEMP = $env:TMP = $scratch
    $testArgs = @("--test-threads=$Threads")
    if ($Ignored) { $testArgs += '--ignored' }
    if ($NoCapture) { $testArgs += '--nocapture' }
    $testArgs += '--'
    $testArgs += $Filter
    Push-Location -LiteralPath ([IO.Path]::GetDirectoryName($artifact.manifest_path))
    try {
        $timer.Restart()
        & $exe @testArgs | ForEach-Object {
            if ($_ -match '^running [1-9][0-9]* tests?$') { $matched = $true }
            $_
        }
        $exitCode = $LASTEXITCODE
        Write-Host ('Build {0:F2}s   Tests {1:F2}s' -f $buildSeconds, $timer.Elapsed.TotalSeconds)
        if (!$matched -and $exitCode -eq 0) { throw "No tests matched in $package." }
    } finally {
        Pop-Location
    }
} finally {
    $env:TEMP, $env:TMP = $oldTemp, $oldTmp
    $resolved = (Resolve-Path -LiteralPath $scratch).ProviderPath
    if ($resolved -eq $scratch -and [IO.Path]::GetFileName($resolved) -eq $name -and
        !([IO.File]::GetAttributes($resolved) -band [IO.FileAttributes]::ReparsePoint)) {
        try { [IO.Directory]::Delete($resolved, $true) }
        catch { Write-Warning "Some test files are still in use in $resolved" }
    }
}
exit $exitCode
