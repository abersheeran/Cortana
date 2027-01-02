# Run after building tools/browser-mcp. No browser address or user profile is accepted.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$tree = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
if (!(Test-Path -LiteralPath (Join-Path $PSScriptRoot '../dist/cli.js') -PathType Leaf)) {
    throw 'Run npm ci and npm run build in tools/browser-mcp first'
}
if (!$env:TEST_CHROME -or !(Test-Path -LiteralPath $env:TEST_CHROME -PathType Leaf)) {
    throw 'Set TEST_CHROME to the absolute path of Chrome for Testing'
}
Push-Location -LiteralPath $tree
try {
    $build = cargo test --offline --locked -p cortana-mcp --lib --no-run --message-format=json
    if ($LASTEXITCODE) { throw 'Gateway test compilation failed' }
    $bin = @($build | ForEach-Object { ConvertFrom-Json -InputObject $_ } |
        Where-Object { $_.target.name -eq 'cortana_mcp' -and $_.executable })
    if ($bin.Count -ne 1) { throw 'Expected one gateway test executable' }
    node "$PSScriptRoot/shared-smoke.mjs" --rust $bin[0].executable
    if ($LASTEXITCODE) { throw 'Shared gateway smoke failed' }
} finally { Pop-Location }
