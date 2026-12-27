$ErrorActionPreference = 'Stop'

# Discover the compiled test executable through Cargo. Apply the smaller stack
# only to the test process: rustc itself needs its normal compiler thread stack.
$messages = & cargo test --locked --manifest-path src-tauri/Cargo.toml -p rillsql --lib --no-run --message-format=json-render-diagnostics
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$testExecutables = @($messages | Where-Object { $_ -match '"reason":"compiler-artifact"' -and $_ -match '"executable":"' } |
    ForEach-Object { ConvertFrom-Json -InputObject $_ } | Where-Object {
    $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'rillsql_lib' -and $_.profile.test -and $_.executable
} | ForEach-Object { $_.executable })
if ($testExecutables.Count -ne 1) {
    throw "Expected one library test executable, found $($testExecutables.Count)"
}

$previousStack = $env:RUST_MIN_STACK
try {
    $env:RUST_MIN_STACK = '786432'
    $case = 'app::views::diagram::tests::diagram_four_states_and_keyboard_hold_at_1360'
    $output = & $testExecutables[0] $case --exact --nocapture
    $testExitCode = $LASTEXITCODE
    $output
    if ($testExitCode -eq 0 -and !($output -match '^test result: ok\. 1 passed;')) {
        throw "Expected exactly one passing render stack test for $case"
    }
} finally {
    $env:RUST_MIN_STACK = $previousStack
}
exit $testExitCode
