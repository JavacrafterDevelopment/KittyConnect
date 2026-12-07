// Package pin holds the TailCat version Portside runs, and Go's checksum of
// its source (go.sum), for the builds that compile the official tailcat from
// source: the macOS build (tools/build-tailcat-macos.sh), since TailCat
// publishes no macOS download, and the end-to-end encryption check on Linux
// (tools/encryption-check). Windows ships TailCat's own tailcat.exe
// (tools/fetch-tailcat.ps1). Nothing here is compiled into Portside.
//
// The version must match VERSION in src/tailcat.rs and $version in
// tools/fetch-tailcat.ps1; the build scripts check.
package pin

import _ "github.com/tailscale/tailcat"
