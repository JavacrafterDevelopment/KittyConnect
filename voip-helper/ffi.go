// portside_net is Portside's in-process TailCat shared library built from
// github.com/tailscale/tailcat. Running TailCat inside the Portside process
// avoids unpacking or spawning separate .exe binaries at runtime while keeping
// the same security invariants:
//   - All local listeners and targets stay on loopback (127.0.0.1 / ::1).
//   - Every server and client enforces a non-zero WireGuard pre-shared key.
//   - Every server and client enforces TailCat's hybrid post-quantum
//     (ML-KEM-768) handshake.
package main

/*
#include <stdint.h>
#include <stdlib.h>

typedef void (*portside_log_fn)(uint64_t handle, const char *line, int exited);

static inline void portside_invoke_log(portside_log_fn cb, uint64_t handle, const char *line, int exited) {
	if (cb) {
		cb(handle, line, exited);
	}
}
*/
import "C"

import (
	"context"
	"encoding/json"
	"errors"
	"runtime/debug"
	"sync"
	"sync/atomic"
	"unsafe"

	"github.com/tailscale/tailcat"
)

type runningHandle struct {
	cancel         context.CancelFunc
	closeListeners func()
	closeFull      func()
	stopped        atomic.Bool
}

type startRequest struct {
	Op       string    `json:"op"`
	Key      string    `json:"key"`
	Addr     string    `json:"addr"`
	TCPPorts []uint16  `json:"tcpPorts"`
	UDPPorts []uint16  `json:"udpPorts"`
	TCP      []portMap `json:"tcp"`
	UDP      []portMap `json:"udp"`
	Verbose  bool      `json:"verbose"`
}

var (
	ffiMu       sync.Mutex
	ffiCacheDir string
	ffiLogCB    C.portside_log_fn
	handles     = map[uint64]*runningHandle{}
)

func getLogCB() C.portside_log_fn {
	ffiMu.Lock()
	defer ffiMu.Unlock()
	return ffiLogCB
}

func getCacheDir() string {
	ffiMu.Lock()
	defer ffiMu.Unlock()
	return ffiCacheDir
}

func emitEvent(handle uint64, line string, exited int) {
	cb := getLogCB()
	if cb == nil {
		return
	}
	var cLine *C.char
	if line != "" {
		cLine = C.CString(line)
		defer C.free(unsafe.Pointer(cLine))
	}
	C.portside_invoke_log(cb, C.uint64_t(handle), cLine, C.int(exited))
}

func makeLineEmitter(handle uint64, rh *runningHandle) func(string) {
	return func(line string) {
		if rh.stopped.Load() || line == "" {
			return
		}
		emitEvent(handle, line, 0)
	}
}

func removeHandle(handle uint64, expected *runningHandle) bool {
	ffiMu.Lock()
	defer ffiMu.Unlock()
	cur := handles[handle]
	if cur != expected {
		return false
	}
	delete(handles, handle)
	return true
}

func validateStartRequest(req *startRequest) error {
	switch req.Op {
	case "serve":
		tcpPorts, _, err := normalizePorts(req.TCPPorts)
		if err != nil {
			return err
		}
		udpPorts, _, err := normalizePorts(req.UDPPorts)
		if err != nil {
			return err
		}
		if len(tcpPorts) == 0 && len(udpPorts) == 0 {
			return errors.New("serve requires at least one TCP or UDP port")
		}
		return nil
	case "forward":
		if len(req.TCP) == 0 && len(req.UDP) == 0 {
			return errors.New("forward requires at least one TCP or UDP mapping")
		}
		return nil
	default:
		return errors.New("unknown TailCat operation")
	}
}

//export portside_net_init
func portside_net_init(cacheDir *C.char, cb C.portside_log_fn) {
	ffiMu.Lock()
	if cacheDir != nil {
		ffiCacheDir = C.GoString(cacheDir)
	}
	ffiLogCB = cb
	tailcat.Verbose = true
	ffiMu.Unlock()
}

//export portside_net_version
func portside_net_version() *C.char {
	return C.CString(versionString())
}

//export portside_net_start
func portside_net_start(handle C.uint64_t, reqJSON *C.char, errOut **C.char) C.int {
	setErr := func(err error) C.int {
		if errOut != nil && err != nil {
			*errOut = C.CString(err.Error())
		}
		return 1
	}
	if reqJSON == nil {
		return setErr(errors.New("missing request"))
	}
	var req startRequest
	if err := json.Unmarshal([]byte(C.GoString(reqJSON)), &req); err != nil {
		return setErr(err)
	}
	if err := validateStartRequest(&req); err != nil {
		return setErr(err)
	}

	h := uint64(handle)
	ctx, cancel := context.WithCancel(context.Background())
	rh := &runningHandle{cancel: cancel}
	cacheDir := getCacheDir()
	emit := makeLineEmitter(h, rh)
	logf := verboseLogf(emit)

	ffiMu.Lock()
	if _, exists := handles[h]; exists {
		ffiMu.Unlock()
		cancel()
		return setErr(errors.New("duplicate tunnel handle"))
	}
	handles[h] = rh
	ffiMu.Unlock()

	switch req.Op {
	case "serve":
		opts := serveOpts{
			Key:      req.Key,
			TCPPorts: req.TCPPorts,
			UDPPorts: req.UDPPorts,
			CacheDir: cacheDir,
		}
		go func() {
			s, _, err := serveTunnels(ctx, logf, emit, opts)
			if err != nil {
				if removeHandle(h, rh) && !rh.stopped.Load() {
					emitEvent(h, "tailcat: "+err.Error(), 2) // exited=2 encodes exit code 1
				}
				return
			}
			ffiMu.Lock()
			if handles[h] == rh && !rh.stopped.Load() {
				rh.closeFull = func() { _ = s.Close() }
				ffiMu.Unlock()
			} else {
				ffiMu.Unlock()
				_ = s.Close()
				return
			}
			<-ctx.Done()
			_ = s.Close()
			if removeHandle(h, rh) && !rh.stopped.Load() {
				emitEvent(h, "", 1) // exited=1 encodes exit code 0
			}
		}()
		return 0

	case "forward":
		fwd, err := forwardTunnels(ctx, logf, emit, forwardOpts{
			Addr:     tailcat.Addr(req.Addr),
			TCP:      req.TCP,
			UDP:      req.UDP,
			CacheDir: cacheDir,
		})
		if err != nil {
			removeHandle(h, rh)
			cancel()
			return setErr(err)
		}
		ffiMu.Lock()
		if handles[h] == rh && !rh.stopped.Load() {
			rh.closeListeners = fwd.closeListeners
			rh.closeFull = func() { _ = fwd.Close() }
			ffiMu.Unlock()
		} else {
			ffiMu.Unlock()
			_ = fwd.Close()
		}
		return 0
	}

	cancel()
	return setErr(errors.New("unknown operation"))
}

//export portside_net_stop
func portside_net_stop(handle C.uint64_t) {
	h := uint64(handle)
	ffiMu.Lock()
	rh := handles[h]
	var closeListeners func()
	var closeFull func()
	if rh != nil {
		rh.stopped.Store(true)
		closeListeners = rh.closeListeners
		closeFull = rh.closeFull
		delete(handles, h)
	}
	ffiMu.Unlock()
	if rh == nil {
		return
	}
	rh.cancel()
	if closeListeners != nil {
		closeListeners()
	}
	if closeFull != nil {
		go closeFull()
	}
}

//export portside_net_genkey
func portside_net_genkey(path *C.char, addrOut **C.char, errOut **C.char) C.int {
	if path == nil {
		if errOut != nil {
			*errOut = C.CString("missing key path")
		}
		return 1
	}
	addr, err := genKeyFile(context.Background(), C.GoString(path), getCacheDir(), nil)
	if err != nil {
		if errOut != nil {
			*errOut = C.CString(err.Error())
		}
		return 1
	}
	if addrOut != nil {
		*addrOut = C.CString(string(addr))
	}
	return 0
}

//export portside_net_free
func portside_net_free(ptr *C.char) {
	if ptr != nil {
		C.free(unsafe.Pointer(ptr))
	}
}

// versionString names this library and the TailCat library it was built from.
func versionString() string {
	tc := "unknown"
	if bi, ok := debug.ReadBuildInfo(); ok {
		for _, d := range bi.Deps {
			if d.Path == "github.com/tailscale/tailcat" {
				tc = d.Version
			}
		}
	}
	return "portside_net (TailCat library " + tc + ")"
}

func main() {}
