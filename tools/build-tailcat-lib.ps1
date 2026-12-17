# Builds vendor\portside_net.dll, Portside's unified in-process TailCat library
# from voip-helper\ (on github.com/tailscale/tailcat), used by build.ps1 and
# the CI/release workflows. Needs Go (https://go.dev/dl/) and MinGW-w64 gcc
# (MSYS2 / Chocolatey mingw / Strawberry / GitHub Actions runner MinGW).
#
#   tools\build-tailcat-lib.ps1

$ErrorActionPreference = 'Stop'

$root   = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$src    = Join-Path $root 'voip-helper'
$vendor = Join-Path $root 'vendor'
$dll    = Join-Path $vendor 'portside_net.dll'
$hdr    = Join-Path $vendor 'portside_net.h'
$lic    = Join-Path $vendor 'portside-net-licenses'

if (-not (Get-Command go -ErrorAction SilentlyContinue)) {
    throw 'Go is not installed. Get it from https://go.dev/dl/ and run this again.'
}

# Locate MinGW gcc for Go c-shared CGO builds on Windows.
$gccCmd = $null
foreach ($candidateDir in @('C:\msys64\mingw64\bin', 'C:\msys64\ucrt64\bin', 'C:\mingw64\bin')) {
    $p = Join-Path $candidateDir 'gcc.exe'
    if (Test-Path $p) {
        $env:PATH = "$candidateDir;$env:PATH"
        $gccCmd = $p
        break
    }
}
if (-not $gccCmd) {
    $g = Get-Command gcc -ErrorAction SilentlyContinue
    if ($g) { $gccCmd = $g.Source }
}
if (-not $gccCmd) {
    throw 'MinGW gcc is required to build portside_net.dll with CGO (-buildmode=c-shared). Install MSYS2 MinGW-w64 or LLVM/MinGW gcc on PATH.'
}

# Verify src\tailcat.rs VERSION and voip-helper\go.mod TailCat version match.
$app = (Select-String -Path (Join-Path $root 'src\tailcat.rs') -Pattern 'pub const VERSION: &str = "([^"]+)"').Matches[0].Groups[1].Value
$library = (Select-String -Path (Join-Path $src 'go.mod') -Pattern '^\s*(?:require\s+)?github\.com/tailscale/tailcat\s+v(\S+)').Matches[0].Groups[1].Value
if ($app -ne $library) {
    throw "TailCat versions differ: src\tailcat.rs has $app, voip-helper\go.mod has $library. Update them together."
}

New-Item -ItemType Directory -Force $vendor | Out-Null
$saved = @{
    GOOS        = $env:GOOS
    GOARCH      = $env:GOARCH
    CGO_ENABLED = $env:CGO_ENABLED
    CC          = $env:CC
}
Push-Location $src
try {
    $env:GOOS = 'windows'
    $env:GOARCH = 'amd64'
    $env:CGO_ENABLED = '1'
    $env:CC = $gccCmd

    & go mod download
    if ($LASTEXITCODE -ne 0) { throw 'go mod download failed' }
    $tcDir = (& go list -m -f '{{.Dir}}' github.com/tailscale/tailcat).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'go list failed' }
    $tags = (Get-Content (Join-Path $tcDir 'build-tags.txt') -Raw).Trim()

    # Run Go tests & static checks with CGO enabled.
    & go vet ./...
    if ($LASTEXITCODE -ne 0) { throw 'go vet failed' }
    & go test ./...
    if ($LASTEXITCODE -ne 0) { throw 'go test failed' }

    # Statically link libgcc and winpthread so portside_net.dll runs cleanly on
    # vanilla Windows PCs without shipping MinGW runtime DLLs (omit -s -w to
    # preserve c-shared export relocation/symbol integrity).
    if (Test-Path $dll) { Remove-Item -Force $dll }
    if (Test-Path $hdr) { Remove-Item -Force $hdr }
    & go build -buildmode=c-shared -trimpath -tags $tags -ldflags "-extldflags '-static-libgcc -Wl,-Bstatic -lpthread -Wl,-Bdynamic'" -o $dll .
    if ($LASTEXITCODE -ne 0) { throw 'go build -buildmode=c-shared failed' }
    if (Test-Path $hdr) { Remove-Item -Force $hdr }

    # Ensure zero MinGW/MSYS runtime DLL imports leaked into the DLL import table.
    $objdump = Get-Command objdump -ErrorAction SilentlyContinue
    if ($objdump) {
        $imports = (& $objdump.Source -p $dll | Select-String 'DLL Name:') -join "`n"
        if ($imports -match '(?i)(libgcc|libwinpthread|libstdc|msys-|cygwin)') {
            throw "portside_net.dll unexpectedly imports a MinGW/MSYS runtime DLL:`n$imports"
        }
    }

    # Export licenses for every Go module compiled into portside_net.dll, and Go's own.
    if (Test-Path $lic) { Remove-Item -Recurse -Force $lic }
    New-Item -ItemType Directory -Force $lic | Out-Null
    $mods = & go list -tags $tags -deps -f '{{with .Module}}{{if not .Main}}{{.Path}}|{{.Version}}|{{.Dir}}{{end}}{{end}}' .
    if ($LASTEXITCODE -ne 0) { throw 'go list of portside_net dependencies failed' }
    $goroot = (& go env GOROOT).Trim()
    $entries = @($mods | Where-Object { $_ } | Sort-Object -Unique) + @("go|$((& go env GOVERSION).Trim())|$goroot")
    $pattern = '^(LICEN[CS]E|COPYING|NOTICE|PATENTS)(\.(txt|md))?$'
    foreach ($m in $entries) {
        $path, $ver, $dir = $m -split '\|', 3
        $files = Get-ChildItem -LiteralPath $dir -File | Where-Object { $_.Name -match $pattern }
        if (-not $files) { throw "No license file found for $path $ver in $dir" }
        $to = Join-Path $lic ($path -replace '[/\\:]', '_')
        New-Item -ItemType Directory -Force $to | Out-Null
        foreach ($f in $files) { Copy-Item $f.FullName (Join-Path $to $f.Name) }
        Set-Content -Path (Join-Path $to 'VERSION.txt') -Value "$path $ver"
    }
} finally {
    foreach ($k in $saved.Keys) {
        if ($null -ne $saved[$k] -and $saved[$k] -ne '') {
            Set-Item "Env:$k" $saved[$k]
        } else {
            Remove-Item "Env:$k" -ErrorAction SilentlyContinue
        }
    }
    Pop-Location
}

$mb = [Math]::Round((Get-Item $dll).Length / 1MB, 1)
Write-Output "Built portside_net (TailCat $library) -> vendor\portside_net.dll ($mb MB)"
