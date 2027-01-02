# Build an unpacked MV3 extension plus a current-user native messaging host.
# This only writes into a new staging folder. It never configures Chrome.
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Destination,
    [switch] $Fixture
)
$ErrorActionPreference='Stop'
if($env:OS -ne 'Windows_NT'){throw 'Daily Chrome requires Windows'}
$src=$PSScriptRoot
$dom=Join-Path (Split-Path $src) 'dist\dom.js'
if(!(Test-Path -LiteralPath $dom)){throw 'Build the browser MCP first'}
if(Test-Path -LiteralPath $Destination){throw 'Destination must be new'}
$base=(New-Item -ItemType Directory -Path $Destination).FullName
$folder=Join-Path $base 'extension'
New-Item -ItemType Directory -Path $folder|Out-Null
$manifest=Get-Content -LiteralPath "$src\manifest.json" -Raw|ConvertFrom-Json
if($Fixture){
    # Separate extension ID and native host mutex even with the real
    # extension connected. Never use or displace the owner's relay.
    $manifest.key=(& node.exe -e "const c=require('node:crypto');console.log(c.generateKeyPairSync('rsa',{modulusLength:2048}).publicKey.export({type:'spki',format:'der'}).toString('base64'))")
    if($LASTEXITCODE -or !$manifest.key){throw 'Test identity generation failed'}
}
$sha=[Security.Cryptography.SHA256]::Create()
try {
    $hash=$sha.ComputeHash([Convert]::FromBase64String($manifest.key))
} finally { $sha.Dispose() }
$extensionId=-join $hash[0..15].ForEach({[char](97+($_ -shr 4));[char](97+($_ -band 15))})
if($extensionId -notmatch '^[a-p]{32}$'){throw 'Invalid extension ID'}
$name=if($Fixture){'local.cortana.browser.test'}else{'local.cortana.browser'}
$protect=Join-Path (Split-Path $src) 'dist\protect.js'
Copy-Item -LiteralPath "$src\manifest.json",$protect,"$src\popup.js","$src\popup.html",$dom -Destination $folder
if($Fixture){
    [IO.File]::WriteAllText("$folder\manifest.json",($manifest|ConvertTo-Json -Depth 8),[Text.UTF8Encoding]::new($false))
}
$worker=Get-Content -LiteralPath "$src\worker.js" -Raw
if(!$worker.Contains("const HOST = 'local.cortana.browser'")){throw 'Unexpected native host declaration'}
$worker=$worker.Replace("const HOST = 'local.cortana.browser'","const HOST = '$name'")
[IO.File]::WriteAllText("$folder\worker.js",$worker,[Text.UTF8Encoding]::new($false))
$temp=Join-Path $base 'Relay.cs'
$code=(Get-Content -LiteralPath "$src\Relay.cs" -Raw).Replace('EXTENSION_ID',$extensionId)
[IO.File]::WriteAllText($temp,$code,[Text.UTF8Encoding]::new($true))
try {
    & "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:exe /optimize+ "/out:$base\Relay.exe" $temp
    if($LASTEXITCODE){throw 'Native messaging host did not compile'}
} finally {Remove-Item -LiteralPath $temp}
$registration=@{name=$name;description='Cortana Chrome connection';type='stdio';path="$base\Relay.exe";allowed_origins=@("chrome-extension://$extensionId/")}
[IO.File]::WriteAllText("$base\host.json",($registration|ConvertTo-Json),[Text.UTF8Encoding]::new($false))
$extensionId
