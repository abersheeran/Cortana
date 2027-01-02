# Creates an isolated, offline Chrome for Testing profile and a test-only
# native messaging registration. Never attaches to the default Chrome.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$ChromeForTesting,
    [Parameter(Mandatory)][string]$Cortana,
    [Parameter(Mandatory)][string]$Results
)
$ErrorActionPreference='Stop'
$project=Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if ((Get-Item -LiteralPath $ChromeForTesting).VersionInfo.ProductName -ne 'Google Chrome for Testing') {
    throw 'Use Chrome for Testing for this isolated fixture'
}
if (!(Test-Path -LiteralPath "$project\dist\cli.js" -PathType Leaf)) {
    throw 'Run npm ci and npm run build in tools/browser-mcp first'
}
$hostKey='HKCU:\Software\Google\Chrome\NativeMessagingHosts\local.cortana.browser.test'
if(Test-Path -LiteralPath $hostKey){throw 'Another daily Chrome test has registered its host'}
if(Test-Path -LiteralPath $Results){throw 'Results path must be new'}
$root=(New-Item -ItemType Directory -Path $Results).FullName
$env:TEST_CHROME=(Get-Item -LiteralPath $ChromeForTesting).FullName
$env:TEST_RELEASE=(Get-Item -LiteralPath $Cortana).FullName
$env:DAILY_TEST_ROOT=$root
$env:TEST_MCP="$root\browser-mcp"
$env:TEMP="$root\temp"
$env:TMP=$env:TEMP
foreach($dir in $env:TEST_MCP,$env:TEMP){New-Item -ItemType Directory -Path $dir|Out-Null}
Copy-Item -LiteralPath "$project\dist","$project\node_modules","$project\package.json" -Destination $env:TEST_MCP -Recurse
$bridge="$root\chrome-bridge"
$id=& "$project\chrome\Build-DailyChrome.ps1" -Destination $bridge -Fixture
Set-Content -LiteralPath "$root\extension-id" -Value $id -Encoding utf8NoBOM
$worker="$bridge\extension\worker.js"
$originalWorker=[IO.File]::ReadAllBytes($worker)
$registration="$bridge\host.json"
try {
    & node.exe --test "$PSScriptRoot\lifecycle.mjs" *> "$root\lifecycle.log"
    $code=$LASTEXITCODE
    Get-Content "$root\lifecycle.log"
    if($code){throw 'Failed Chrome lifecycle tests'}
    New-Item -Path $hostKey -Value $registration |Out-Null
    foreach($test in @('chat','existing','handoff','restart','titles','routing','backend','watch','mixed','cancel')){
        if($test -eq 'cancel'){
            # Only the disposable extension exposes the callback during this last test.
            Add-Content -LiteralPath "$bridge\extension\worker.js" -Value 'globalThis.fixtureDetach = onDebuggerDetach;' -Encoding utf8NoBOM
        }
        [string[]]$arguments=if($test -in 'mixed','cancel','titles'){@("$PSScriptRoot\routing.mjs","--$test")}elseif($test -in 'watch','restart','handoff'){@("$PSScriptRoot\backend.mjs","--$test")}else{@("$PSScriptRoot\$test.mjs")}
        & node.exe @arguments *> "$root\$test.log"
        $code=$LASTEXITCODE
        Get-Content "$root\$test.log"
        if($code){throw "Failed $test"}
    }
} finally {
    [IO.File]::WriteAllBytes($worker,$originalWorker)
    if((Test-Path -LiteralPath $hostKey) -and (Get-Item -LiteralPath $hostKey).GetValue('') -eq $registration){
        $tempKey=Get-Item -LiteralPath $hostKey
        if($tempKey.ValueCount -eq 1 -and $tempKey.SubKeyCount -eq 0){
            Remove-Item -LiteralPath 'HKCU:\Software\Google\Chrome\NativeMessagingHosts\local.cortana.browser.test'
        }
    }
}
