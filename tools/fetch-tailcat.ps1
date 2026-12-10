# Puts the official TailCat Windows binary in vendor\, where build.rs embeds it
# into KittyConnect.exe. Used by build.ps1 and the release workflow.
#
#   tools\fetch-tailcat.ps1
#
# The download is checked against a pinned SHA-256 before anything is kept,
# and so is the tailcat.exe inside it (build.rs checks that one again, so a
# build can only ever embed the official program). TailCat's Windows builds
# aren't Authenticode-signed; these hashes are what make it the official one.
#
# To move to a newer TailCat, change the version and the zip's hash below
# (the hash is in that release's checksums.txt), VERSION and OFFICIAL_SHA256
# in src\tailcat.rs (the SHA-256 of the tailcat.exe in that zip), and run
# `go get github.com/tailscale/tailcat@v<version>` then `go mod tidy` in
# voip-helper\ (kc-voip, the UDP TailCat, is built on that version, and the
# macOS build compiles TailCat's source at it).

$ErrorActionPreference = 'Stop'

$version = '0.8.0'
$sha256  = '55d8c33f474fb2ecac31bc433ab9d713844e2bf80605737b1de9448ada747243'
$zipName = "tailcat_${version}_windows_amd64.zip"

$root   = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$vendor = Join-Path $root 'vendor'
$exe    = Join-Path $vendor 'tailcat.exe'
$stamp  = Join-Path $vendor 'tailcat.version'

# One TailCat version everywhere: here, src\tailcat.rs and voip-helper\go.mod.
$rs      = Get-Content (Join-Path $root 'src\tailcat.rs') -Raw
$app     = [regex]::Match($rs, 'pub const VERSION: &str = "([^"]+)"').Groups[1].Value
$exeHash = [regex]::Match($rs, 'pub const OFFICIAL_SHA256: &str = "([0-9a-f]{64})"').Groups[1].Value
$library = (Select-String -Path (Join-Path $root 'voip-helper\go.mod') -Pattern '^\s*(?:require\s+)?github\.com/tailscale/tailcat\s+v(\S+)').Matches[0].Groups[1].Value
if ($version -ne $app -or $version -ne $library) {
    throw "TailCat versions differ: fetch-tailcat.ps1 has $version, src\tailcat.rs has $app, voip-helper\go.mod has $library. Update them together."
}
if (-not $exeHash) { throw 'OFFICIAL_SHA256 not found in src\tailcat.rs.' }

function Test-Official([string]$path) {
    (Test-Path $path) -and ((Get-FileHash $path -Algorithm SHA256).Hash.ToLower() -eq $exeHash)
}

if ((Test-Path $stamp) -and ((Get-Content $stamp -Raw).Trim() -eq $version) -and (Test-Official $exe)) {
    Write-Output "TailCat $version already in vendor\"
    return
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("kc-tailcat-" + [guid]::NewGuid())
New-Item -ItemType Directory $tmp | Out-Null
try {
    $zip = Join-Path $tmp $zipName
    Invoke-WebRequest "https://github.com/tailscale/tailcat/releases/download/v$version/$zipName" -OutFile $zip -UseBasicParsing
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    if ($hash -ne $sha256) { throw "TailCat download hash mismatch ($hash). Not using it." }
    Expand-Archive $zip (Join-Path $tmp 'x')
    $got = Join-Path $tmp 'x\tailcat.exe'
    if (-not (Test-Official $got)) { throw "The tailcat.exe in the official zip isn't the one src\tailcat.rs pins. Not using it." }
    New-Item -ItemType Directory -Force $vendor | Out-Null
    Copy-Item $got $exe -Force
    Copy-Item (Join-Path $tmp 'x\LICENSE') (Join-Path $vendor 'TAILCAT-LICENSE') -Force
    Set-Content $stamp $version -NoNewline
    Write-Output "Fetched TailCat $version (sha256 verified)"
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
