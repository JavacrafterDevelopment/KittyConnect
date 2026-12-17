package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/netip"
	neturl "net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
	"tailscale.com/wgengine/filter"
)

// loopback is the only IPv4 address this library ever listens on or connects
// to outside the WireGuard tunnel.
var loopback = netip.MustParseAddr("127.0.0.1")
var loopbackV6 = netip.MustParseAddr("::1")

// udpBuffer is the socket buffer size asked for on the local UDP sockets, so a
// burst of screen-video pieces isn't dropped before it's read.
const udpBuffer = 4 << 20

// flowIdle is how long a forwarded UDP flow lives without traffic. KittyConnect
// sends a keepalive every few seconds, so only a gone member reaches it.
const flowIdle = 3 * time.Minute

type portMap struct {
	Local  uint16 `json:"local"`
	Remote uint16 `json:"remote"`
}

type serveOpts struct {
	Key      string
	TCPPorts []uint16
	UDPPorts []uint16
	Region   *tailcfg.DERPRegion
	CacheDir string
}

type forwardOpts struct {
	Addr     tailcat.Addr
	TCP      []portMap
	UDP      []portMap
	CacheDir string
}

type derpMapCache struct {
	dir string
}

func (c derpMapCache) paths(rawURL string) (dataPath, etagPath string, err error) {
	dir := c.dir
	if dir == "" {
		dir, err = os.UserCacheDir()
		if err != nil {
			return "", "", err
		}
	}
	base := filepath.Join(dir, "tailcat", "derpmap-"+neturl.QueryEscape(rawURL))
	return base + ".json", base + ".etag", nil
}

func (c derpMapCache) Get(rawURL string) (data []byte, etag string, storedAt time.Time, ok bool) {
	dataPath, etagPath, err := c.paths(rawURL)
	if err != nil {
		return
	}
	fi, err := os.Stat(dataPath)
	if err != nil {
		return
	}
	data, err = os.ReadFile(dataPath)
	if err != nil {
		return
	}
	if v, err := os.ReadFile(etagPath); err == nil {
		etag = strings.TrimSpace(string(v))
	}
	return data, etag, fi.ModTime(), true
}

func (c derpMapCache) Put(rawURL string, data []byte, etag string) error {
	dataPath, etagPath, err := c.paths(rawURL)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(dataPath), 0700); err != nil {
		return err
	}
	if err := os.WriteFile(dataPath, data, 0644); err != nil {
		return err
	}
	if etag == "" {
		_ = os.Remove(etagPath)
		return nil
	}
	return os.WriteFile(etagPath, []byte(etag), 0644)
}

// allowDERPMapOverride lets TAILCAT_DERPMAP_URL replace Tailscale's relay
// map. Shipped builds leave it off, so nothing in the environment can steer
// Portside's tunnels to other relays; only the encryption check's test build
// (tools/encryption-check/testregion.go.txt) turns it on for its local relay.
var allowDERPMapOverride = false

func derpMapURL() string {
	if allowDERPMapOverride {
		if u := strings.TrimSpace(os.Getenv("TAILCAT_DERPMAP_URL")); u != "" {
			return u
		}
	}
	return tailcat.DefaultDERPMapURL
}

func verboseLogf(emit func(string)) logger.Logf {
	if emit == nil {
		return logger.Discard
	}
	return func(format string, args ...any) {
		msg := strings.TrimRight(fmt.Sprintf(format, args...), "\r\n")
		if msg == "" {
			return
		}
		prefix := time.Now().Format("2006/01/02 15:04:05 ")
		for line := range strings.SplitSeq(msg, "\n") {
			if line != "" {
				emit(prefix + line)
			}
		}
	}
}

func normalizePorts(ports []uint16) ([]uint16, map[uint16]bool, error) {
	seen := make(map[uint16]bool, len(ports))
	out := make([]uint16, 0, len(ports))
	for _, p := range ports {
		if p == 0 {
			return nil, nil, errors.New("refusing invalid port 0")
		}
		if !seen[p] {
			seen[p] = true
			out = append(out, p)
		}
	}
	slices.Sort(out)
	return out, seen, nil
}

func portRanges(ports []uint16) []filter.PortRange {
	if len(ports) == 0 {
		return nil
	}
	out := make([]filter.PortRange, 0, len(ports))
	for _, p := range ports {
		if len(out) > 0 && out[len(out)-1].Last+1 == p {
			out[len(out)-1].Last = p
		} else {
			out = append(out, filter.PortRange{First: p, Last: p})
		}
	}
	return out
}

func dialLoopbackTCP(port uint16) (net.Conn, error) {
	v4 := netip.AddrPortFrom(loopback, port)
	c, err := net.DialTCP("tcp4", nil, net.TCPAddrFromAddrPort(v4))
	if err == nil {
		return c, nil
	}
	v6 := netip.AddrPortFrom(loopbackV6, port)
	return net.DialTCP("tcp6", nil, net.TCPAddrFromAddrPort(v6))
}

// serveTunnels starts a hybrid post-quantum TailCat server for the requested
// local loopback TCP and/or UDP ports with a mandatory pre-shared key.
func serveTunnels(ctx context.Context, logf logger.Logf, emit func(string), opts serveOpts) (*tailcat.Server, tailcat.Addr, error) {
	if emit == nil {
		emit = func(string) {}
	}
	tcpPorts, tcpSet, err := normalizePorts(opts.TCPPorts)
	if err != nil {
		return nil, "", err
	}
	udpPorts, udpSet, err := normalizePorts(opts.UDPPorts)
	if err != nil {
		return nil, "", err
	}
	if len(tcpPorts) == 0 && len(udpPorts) == 0 {
		return nil, "", errors.New("serve requires at least one TCP or UDP port")
	}

	var (
		priv     key.NodePrivate
		ci       *tailcat.ConnInfo
		keyLabel string
	)
	if opts.Key == "" || opts.Key == "new" {
		priv = key.NewNode()
		ci = &tailcat.ConnInfo{
			PresharedKey: tailcat.NewPresharedKey(),
			RegionID:     -1, // pick by latency
		}
		keyLabel = "new address"
	} else {
		raw, err := os.ReadFile(opts.Key)
		if err != nil {
			return nil, "", fmt.Errorf("couldn't read key file: %w", err)
		}
		var conf tailcat.PrivateKey
		if err := json.Unmarshal(raw, &conf); err != nil {
			return nil, "", fmt.Errorf("couldn't parse key file: %w", err)
		}
		if conf.Private.IsZero() {
			return nil, "", errors.New("key file has no private key")
		}
		if conf.Public.PresharedKey.IsZero() {
			return nil, "", errors.New("key file has no WireGuard pre-shared key")
		}
		priv = conf.Private
		ci = &conf.Public
		keyLabel = fmt.Sprintf("saved key %q", filepath.Base(opts.Key))
	}

	psk := ci.PresharedKey.ForHybrid()
	if psk.IsZero() {
		return nil, "", errors.New("refusing to serve without a WireGuard pre-shared key")
	}

	region := opts.Region
	embed := region != nil || len(ci.Region) > 0
	if region == nil {
		ectx, cancel := context.WithTimeout(ctx, 30*time.Second)
		err := ci.Expand(ectx, tailcat.ExpandForServer, tailcat.DERPMapURL(derpMapURL()), derpMapCache{dir: opts.CacheDir})
		cancel()
		if err != nil {
			return nil, "", fmt.Errorf("couldn't pick a TailCat relay: %w", err)
		}
		region = ci.Region[0]
		clearUnnecessaryRegionFields(region)
		emit(fmt.Sprintf("# Selected bootstrap relay region %v, %v", region.RegionID, region.RegionName))
	}

	s := &tailcat.Server{
		Key:            priv,
		PresharedKey:   psk,
		Hybrid:         true,
		Logf:           logf,
		Region:         region,
		ServedTCPPorts: portRanges(tcpPorts),
		ServedUDPPorts: portRanges(udpPorts),
	}
	if len(tcpPorts) > 0 {
		s.OnTCP = func(p uint16) func(net.Conn) {
			if !tcpSet[p] {
				return nil
			}
			return func(c net.Conn) {
				lc, err := dialLoopbackTCP(p)
				if err != nil {
					if logf != nil {
						logf("error proxying TCP to localhost:%d: %v", p, err)
					}
					c.Close()
					return
				}
				tailcat.ProxyConns(c, lc)
			}
		}
	}
	if len(udpPorts) > 0 {
		s.UDPIdleTimeout = flowIdle
		s.OnUDP = func(p uint16) func(tailcat.ConnPacketConn) {
			if !udpSet[p] {
				return nil
			}
			local := netip.AddrPortFrom(loopback, p)
			return func(c tailcat.ConnPacketConn) {
				// One local socket per member's flow, so the target tells
				// members apart by the address their packets come from.
				lc, err := net.DialUDP("udp4", nil, net.UDPAddrFromAddrPort(local))
				if err != nil {
					if logf != nil {
						logf("error proxying UDP to %v: %v", local, err)
					}
					c.Close()
					return
				}
				lc.SetReadBuffer(udpBuffer)
				lc.SetWriteBuffer(udpBuffer)
				proxyFlow(c, lc)
			}
		}
	}

	if err := s.StartContext(ctx); err != nil {
		return nil, "", fmt.Errorf("couldn't start the TailCat server: %w", err)
	}

	outCI := tailcat.ConnInfo{
		ServerPublic:      tailcat.NodePublic{NodePublic: priv.Public()},
		ServerDiscoPublic: tailcat.DiscoPublicForNode(priv),
		PresharedKey:      psk,
		Hybrid:            true,
	}
	if embed {
		outCI.Region = []*tailcfg.DERPRegion{region}
	} else {
		outCI.RegionID = region.RegionID
	}
	addr := outCI.Addr()
	emit(fmt.Sprintf("# 🐈 Server listening with %s: %v", keyLabel, addr))
	return s, addr, nil
}

// proxyFlow copies datagrams between one tunnel flow and the local socket
// connected to the server, until the flow ends.
func proxyFlow(tunnel tailcat.ConnPacketConn, local *net.UDPConn) {
	done := make(chan struct{})
	go func() {
		defer close(done)
		buf := make([]byte, 65535)
		for {
			n, err := local.Read(buf)
			if err != nil {
				if errors.Is(err, net.ErrClosed) {
					return
				}
				// On Windows a connected UDP socket reports an
				// earlier ICMP "port unreachable" as a read error.
				// The socket is still fine.
				continue
			}
			if _, err := tunnel.Write(buf[:n]); err != nil {
				return
			}
		}
	}()
	buf := make([]byte, 65535)
	for {
		n, err := tunnel.Read(buf)
		if err != nil {
			break
		}
		_, _ = local.Write(buf[:n])
	}
	tunnel.Close()
	local.Close()
	<-done
}

// forwarder listens on 127.0.0.1:<local> for TCP and/or UDP mappings and
// carries them through the TailCat client tunnel.
type forwarder struct {
	cl     *tailcat.Client
	logf   logger.Logf
	tcps   []*net.TCPListener
	udps   []*net.UDPConn
	ctx    context.Context
	cancel context.CancelFunc

	closeListenersOnce sync.Once
	closeOnce          sync.Once
	mu                 sync.Mutex
	flows              map[*net.UDPConn]map[netip.AddrPort]*udpFlow
	conns              map[net.Conn]struct{}
}

// udpFlow is one local UDP socket's traffic, carried as one tunnel flow.
type udpFlow struct {
	sock  *net.UDPConn
	ready chan struct{} // closed once conn is set, or the dial failed
	conn  tailcat.ConnPacketConn
	last  atomic.Int64 // unix nanos of the last packet either way
	dead  atomic.Bool
}

func forwardTunnels(ctx context.Context, logf logger.Logf, emit func(string), opts forwardOpts) (*forwarder, error) {
	if emit == nil {
		emit = func(string) {}
	}
	// Only join hybrid addresses with a non-zero pre-shared key.
	ci, err := tailcat.ParseAddr(opts.Addr)
	if err != nil {
		return nil, err
	}
	if ci.PresharedKey.IsZero() {
		return nil, errors.New("refusing an address without a WireGuard pre-shared key")
	}
	if !ci.Hybrid {
		return nil, errors.New("refusing an address without the hybrid post-quantum handshake (update the host's KittyConnect)")
	}
	if len(opts.TCP) == 0 && len(opts.UDP) == 0 {
		return nil, errors.New("forward requires at least one TCP or UDP mapping")
	}

	var tcps []*net.TCPListener
	var udps []*net.UDPConn
	cleanupBinds := func() {
		for _, tl := range tcps {
			_ = tl.Close()
		}
		for _, ul := range udps {
			_ = ul.Close()
		}
	}

	for _, m := range opts.TCP {
		if m.Local == 0 || m.Remote == 0 {
			cleanupBinds()
			return nil, errors.New("invalid TCP port mapping")
		}
		at := netip.AddrPortFrom(loopback, m.Local)
		tl, err := net.ListenTCP("tcp4", net.TCPAddrFromAddrPort(at))
		if err != nil {
			cleanupBinds()
			return nil, fmt.Errorf("listen on %v: %w", at, err)
		}
		tcps = append(tcps, tl)
	}
	for _, m := range opts.UDP {
		if m.Local == 0 || m.Remote == 0 {
			cleanupBinds()
			return nil, errors.New("invalid UDP port mapping")
		}
		at := netip.AddrPortFrom(loopback, m.Local)
		ul, err := net.ListenUDP("udp4", net.UDPAddrFromAddrPort(at))
		if err != nil {
			cleanupBinds()
			return nil, fmt.Errorf("listen on udp %v: %w", at, err)
		}
		ul.SetReadBuffer(udpBuffer)
		ul.SetWriteBuffer(udpBuffer)
		udps = append(udps, ul)
	}

	ctx, cancel := context.WithCancel(ctx)
	f := &forwarder{
		cl: &tailcat.Client{
			Server:       opts.Addr,
			Logf:         logf,
			DERPMapURL:   derpMapURL(),
			DERPMapCache: derpMapCache{dir: opts.CacheDir},
		},
		logf:   logf,
		tcps:   tcps,
		udps:   udps,
		ctx:    ctx,
		cancel: cancel,
		flows:  map[*net.UDPConn]map[netip.AddrPort]*udpFlow{},
		conns:  map[net.Conn]struct{}{},
	}

	for i, tl := range tcps {
		remote := opts.TCP[i].Remote
		emit(fmt.Sprintf("# forwarding %s -> remote localhost:%d", tl.Addr(), remote))
		go f.acceptTCP(tl, remote)
	}
	for i, ul := range udps {
		remote := opts.UDP[i].Remote
		emit(fmt.Sprintf("# forwarding udp %s -> remote localhost:%d", ul.LocalAddr(), remote))
		go f.readUDP(ul, remote)
	}
	if len(udps) > 0 {
		go f.reapUDP()
	}
	return f, nil
}

// closeListeners closes all bound loopback sockets immediately so callers
// such as retry_join can re-bind the same local ports right away.
func (f *forwarder) closeListeners() {
	f.closeListenersOnce.Do(func() {
		f.cancel()
		for _, tl := range f.tcps {
			_ = tl.Close()
		}
		for _, ul := range f.udps {
			_ = ul.Close()
		}
	})
}

func (f *forwarder) Close() error {
	var closeErr error
	f.closeOnce.Do(func() {
		f.closeListeners()
		f.mu.Lock()
		for _, bySrc := range f.flows {
			for _, fl := range bySrc {
				fl.close()
			}
		}
		for c := range f.conns {
			_ = c.Close()
		}
		f.mu.Unlock()
		closeErr = f.cl.Close()
	})
	return closeErr
}

func (f *forwarder) acceptTCP(tl *net.TCPListener, remote uint16) {
	for {
		c, err := tl.Accept()
		if err != nil {
			return
		}
		f.mu.Lock()
		f.conns[c] = struct{}{}
		f.mu.Unlock()
		go func() {
			defer func() {
				f.mu.Lock()
				delete(f.conns, c)
				f.mu.Unlock()
				c.Close()
			}()
			rc, err := f.cl.DialTCPPort(f.ctx, remote)
			if err != nil {
				if f.ctx.Err() == nil && f.logf != nil {
					f.logf("dial remote target localhost:%d: %v", remote, err)
				}
				return
			}
			tailcat.ProxyConns(c, rc)
		}()
	}
}

func (f *forwarder) readUDP(ul *net.UDPConn, remote uint16) {
	buf := make([]byte, 65535)
	for {
		n, src, err := ul.ReadFromUDPAddrPort(buf)
		if err != nil {
			if errors.Is(err, net.ErrClosed) || f.ctx.Err() != nil {
				return
			}
			// Windows reports an ICMP "port unreachable" from an earlier
			// send (to a local socket that has closed) as a read error.
			continue
		}
		if src.Addr().Unmap() != loopback {
			continue // only this PC
		}
		fl := f.flowFor(ul, src, remote)
		select {
		case <-fl.ready:
			if fl.conn != nil && !fl.dead.Load() {
				fl.last.Store(time.Now().UnixNano())
				_, _ = fl.conn.Write(buf[:n])
			}
		default:
			// Still connecting: the packet is dropped, as the network
			// would. KittyConnect retries what matters.
		}
	}
}

// flowFor returns the tunnel flow for packets from src on sock, starting one
// if there's none (or the last one ended).
func (f *forwarder) flowFor(sock *net.UDPConn, src netip.AddrPort, remote uint16) *udpFlow {
	f.mu.Lock()
	defer f.mu.Unlock()
	bySrc := f.flows[sock]
	if bySrc == nil {
		bySrc = map[netip.AddrPort]*udpFlow{}
		f.flows[sock] = bySrc
	}
	if fl := bySrc[src]; fl != nil && !fl.dead.Load() {
		return fl
	}
	fl := &udpFlow{sock: sock, ready: make(chan struct{})}
	fl.last.Store(time.Now().UnixNano())
	bySrc[src] = fl
	go func() {
		dctx, cancel := context.WithTimeout(f.ctx, 60*time.Second)
		c, err := f.cl.DialUDPPort(dctx, remote)
		cancel()
		if err != nil {
			if f.ctx.Err() == nil && f.logf != nil {
				f.logf("dial remote UDP localhost:%d: %v", remote, err)
			}
			fl.dead.Store(true)
			close(fl.ready)
			return
		}
		fl.conn = c
		close(fl.ready)
		buf := make([]byte, 65535)
		for {
			n, err := c.Read(buf)
			if err != nil {
				break
			}
			fl.last.Store(time.Now().UnixNano())
			_, _ = fl.sock.WriteToUDPAddrPort(buf[:n], src)
		}
		fl.close()
	}()
	return fl
}

func (fl *udpFlow) close() {
	fl.dead.Store(true)
	select {
	case <-fl.ready:
		if fl.conn != nil {
			fl.conn.Close()
		}
	default:
	}
}

// reapUDP ends flows nothing has used for flowIdle.
func (f *forwarder) reapUDP() {
	t := time.NewTicker(30 * time.Second)
	defer t.Stop()
	for {
		select {
		case <-f.ctx.Done():
			return
		case <-t.C:
		}
		cutoff := time.Now().Add(-flowIdle).UnixNano()
		f.mu.Lock()
		for sock, bySrc := range f.flows {
			for src, fl := range bySrc {
				if fl.dead.Load() || fl.last.Load() < cutoff {
					fl.close()
					delete(bySrc, src)
				}
			}
			if len(bySrc) == 0 {
				delete(f.flows, sock)
			}
		}
		f.mu.Unlock()
	}
}

// genKeyFile creates a saved hub key at path with a WireGuard pre-shared key
// and fixed bootstrap relay region, returning its TailCat address.
func genKeyFile(ctx context.Context, path, cacheDir string, region *tailcfg.DERPRegion) (tailcat.Addr, error) {
	if strings.TrimSpace(path) == "" {
		return "", errors.New("key path is required")
	}
	if _, err := os.Stat(path); err == nil {
		return "", fmt.Errorf("%s already exists", path)
	}
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		return "", err
	}

	priv := tailcat.NewPrivateKey()
	if priv.Public.PresharedKey.IsZero() {
		return "", errors.New("refusing to generate a key without a WireGuard pre-shared key")
	}

	if region != nil {
		priv.Public.Region = []*tailcfg.DERPRegion{region}
	} else {
		fctx, cancel := context.WithTimeout(ctx, 15*time.Second)
		dm, err := tailcat.FetchDERPMap(fctx, tailcat.DERPMapURL(derpMapURL()), tailcat.ExpandForServer, derpMapCache{dir: cacheDir})
		if err != nil {
			cancel()
			return "", fmt.Errorf("derpmap fetch: %w", err)
		}
		id, err := tailcat.PickBestRegion(fctx, dm)
		cancel()
		if err != nil {
			return "", err
		}
		if id == 0 {
			return "", errors.New("couldn't determine the closest DERP region")
		}
		priv.Public.RegionID = id
	}

	raw, err := json.MarshalIndent(priv, "", "\t")
	if err != nil {
		return "", err
	}
	if err := os.WriteFile(path, raw, 0600); err != nil {
		return "", err
	}
	return priv.Public.Addr(), nil
}

// clearUnnecessaryRegionFields shortens the relay details, as the official
// CLI does before it prints an address.
func clearUnnecessaryRegionFields(r *tailcfg.DERPRegion) {
	r.Latitude = 0
	r.Longitude = 0
	r.RegionCode = ""
	if len(r.Nodes) > 1 {
		r.Nodes = r.Nodes[:1]
	}
	for _, n := range r.Nodes {
		n.CanPort80 = false
		n.RegionID = 0
	}
}

func itoa(p uint16) string { return strconv.Itoa(int(p)) }
