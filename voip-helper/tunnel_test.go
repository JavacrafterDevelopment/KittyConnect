package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"fmt"
	"io"
	"net"
	"net/http/httptest"
	"net/netip"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/tailscale/tailcat"
	"tailscale.com/derp/derpserver"
	"tailscale.com/net/stun"
	"tailscale.com/tailcfg"
	"tailscale.com/types/key"
	"tailscale.com/types/logger"
)

// localRelay runs a TailCat relay (DERP and STUN) on 127.0.0.1, as the
// official CLI's own tests do, so the tunnel can be tested without the
// internet.
func localRelay(t *testing.T) *tailcfg.DERPRegion {
	t.Helper()
	d := derpserver.New(key.NewNode(), logger.Discard)
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })

	uln, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { uln.Close() })
	go func() {
		var buf [1500]byte
		for {
			n, src, err := uln.ReadFromUDPAddrPort(buf[:])
			if err != nil {
				return
			}
			if txid, err := stun.ParseBindingRequest(buf[:n]); err == nil {
				uln.WriteToUDPAddrPort(stun.Response(txid, src), src)
			}
		}
	}()

	hs := httptest.NewUnstartedServer(derpserver.Handler(d))
	hs.Listener = ln
	hs.TLS = &tls.Config{NextProtos: []string{"http/1.1"}}
	hs.StartTLS()
	t.Cleanup(hs.Close)

	return &tailcfg.DERPRegion{
		RegionID:   1,
		RegionCode: "D",
		Nodes: []*tailcfg.DERPNode{{
			Name:             "t1",
			RegionID:         1,
			HostName:         "127.0.0.1",
			IPv4:             "127.0.0.1",
			IPv6:             "none",
			STUNPort:         uln.LocalAddr().(*net.UDPAddr).Port,
			DERPPort:         ln.Addr().(*net.TCPAddr).Port,
			InsecureForTests: true,
		}},
	}
}

// echoRoom stands in for a KittyConnect room: TCP and UDP echo on the same
// 127.0.0.1 port. It records where each UDP datagram came from.
type echoRoom struct {
	port uint16
	mu   sync.Mutex
	srcs map[netip.AddrPort]bool
}

func newEchoRoom(t *testing.T) *echoRoom {
	t.Helper()
	for range 20 {
		tl, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			t.Fatal(err)
		}
		port := uint16(tl.Addr().(*net.TCPAddr).Port)
		ul, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(port)})
		if err != nil {
			tl.Close()
			continue
		}
		t.Cleanup(func() { tl.Close(); ul.Close() })
		r := &echoRoom{port: port, srcs: map[netip.AddrPort]bool{}}
		go func() {
			for {
				c, err := tl.Accept()
				if err != nil {
					return
				}
				go func() { io.Copy(c, c); c.Close() }()
			}
		}()
		go func() {
			buf := make([]byte, 65535)
			for {
				n, src, err := ul.ReadFromUDPAddrPort(buf)
				if err != nil {
					return
				}
				r.mu.Lock()
				r.srcs[src] = true
				r.mu.Unlock()
				ul.WriteToUDPAddrPort(buf[:n], src)
			}
		}()
		return r
	}
	t.Fatal("no free port for TCP and UDP")
	return nil
}

func (r *echoRoom) sources() int {
	r.mu.Lock()
	defer r.mu.Unlock()
	return len(r.srcs)
}

func freePort(t *testing.T) uint16 {
	t.Helper()
	for range 20 {
		tl, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
		if err != nil {
			t.Fatal(err)
		}
		port := tl.Addr().(*net.TCPAddr).Port
		ul, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: port})
		tl.Close()
		if err == nil {
			ul.Close()
			return uint16(port)
		}
	}
	t.Fatal("no free port")
	return 0
}

// udpEcho sends msg from c until it comes back.
func udpEcho(t *testing.T, c *net.UDPConn, msg []byte) {
	t.Helper()
	deadline := time.Now().Add(45 * time.Second)
	buf := make([]byte, 65535)
	for time.Now().Before(deadline) {
		c.Write(msg)
		c.SetReadDeadline(time.Now().Add(300 * time.Millisecond))
		n, err := c.Read(buf)
		if err == nil {
			if !bytes.Equal(buf[:n], msg) {
				t.Fatalf("UDP echo: got %d bytes, want %d (boundaries must be kept)", n, len(msg))
			}
			return
		}
	}
	t.Fatalf("no UDP echo of %d bytes through the tunnel", len(msg))
}

func tcpEcho(t *testing.T, local uint16, msg string) {
	t.Helper()
	var tc net.Conn
	var err error
	deadline := time.Now().Add(45 * time.Second)
	for {
		tc, err = net.Dial("tcp4", net.JoinHostPort("127.0.0.1", itoa(local)))
		if err == nil {
			tc.SetDeadline(time.Now().Add(5 * time.Second))
			if _, err = tc.Write([]byte(msg)); err == nil {
				got := make([]byte, len(msg))
				if _, err = io.ReadFull(tc, got); err == nil && string(got) == msg {
					tc.Close()
					return
				}
			}
			tc.Close()
		}
		if time.Now().After(deadline) {
			t.Fatalf("no TCP echo through the tunnel: %v", err)
		}
		time.Sleep(200 * time.Millisecond)
	}
}

// TCP and UDP both cross the tunnel, datagram boundaries survive, and two
// members' UDP sockets reach the room as two different sources.
func TestTunnelCarriesTCPAndUDP(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	region := localRelay(t)
	room := newEchoRoom(t)

	s, addr, err := serveTunnels(ctx, t.Logf, nil, serveOpts{
		Key:      "new",
		TCPPorts: []uint16{room.port},
		UDPPorts: []uint16{room.port},
		Region:   region,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	ci, err := tailcat.ParseAddr(addr)
	if err != nil {
		t.Fatal(err)
	}
	if ci.PresharedKey.IsZero() {
		t.Fatal("the address must carry a WireGuard pre-shared key")
	}
	if !ci.Hybrid {
		t.Fatal("the address must use the hybrid post-quantum handshake")
	}

	local := freePort(t)
	f, err := forwardTunnels(ctx, t.Logf, nil, forwardOpts{
		Addr: addr,
		TCP:  []portMap{{Local: local, Remote: room.port}},
		UDP:  []portMap{{Local: local, Remote: room.port}},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if ip := f.tcps[0].Addr().(*net.TCPAddr).IP; !ip.Equal(net.IPv4(127, 0, 0, 1)) {
		t.Fatalf("TCP listens on %v, want 127.0.0.1 only", ip)
	}
	if ip := f.udps[0].LocalAddr().(*net.UDPAddr).IP; !ip.Equal(net.IPv4(127, 0, 0, 1)) {
		t.Fatalf("UDP listens on %v, want 127.0.0.1 only", ip)
	}

	tcpEcho(t, local, "hello room")

	dst := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(local)}
	a, err := net.DialUDP("udp4", nil, dst)
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	udpEcho(t, a, bytes.Repeat([]byte{0x20}, 170))
	udpEcho(t, a, bytes.Repeat([]byte{0x30}, tailcat.MaxUDPPayload))
	udpEcho(t, a, []byte{0x10})

	b, err := net.DialUDP("udp4", nil, dst)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	udpEcho(t, b, []byte("second member"))
	if n := room.sources(); n != 2 {
		t.Fatalf("room saw %d UDP sources, want 2 (one per member)", n)
	}
}

// forwardTunnels refuses an address without a pre-shared key (hybrid or not),
// and a classic address that has one: all tunnels are hybrid only.
func TestForwardNeedsHybridWithAPresharedKey(t *testing.T) {
	priv := key.NewNode()
	for _, tc := range []struct {
		name   string
		psk    tailcat.PresharedKey
		hybrid bool
	}{
		{"no pre-shared key", tailcat.PresharedKey{}, false},
		{"hybrid, no pre-shared key", tailcat.PresharedKey{}, true},
		{"classic handshake", tailcat.NewPresharedKey(), false},
	} {
		ci := tailcat.ConnInfo{
			ServerPublic:      tailcat.NodePublic{NodePublic: priv.Public()},
			ServerDiscoPublic: tailcat.DiscoPublicForNode(priv),
			PresharedKey:      tc.psk,
			Hybrid:            tc.hybrid,
			RegionID:          1,
		}
		local := freePort(t)
		if f, err := forwardTunnels(context.Background(), t.Logf, nil, forwardOpts{
			Addr: ci.Addr(),
			TCP:  []portMap{{Local: local, Remote: 5000}},
			UDP:  []portMap{{Local: local, Remote: 5000}},
		}); err == nil {
			f.Close()
			t.Fatalf("%s: forward took the address", tc.name)
		}
		if l, err := net.Listen("tcp4", net.JoinHostPort("127.0.0.1", itoa(local))); err != nil {
			t.Fatalf("%s: the local port is still taken: %v", tc.name, err)
		} else {
			l.Close()
		}
	}
}

// UDP-only mode carries voice/video datagrams without opening any TCP listener.
func TestUDPOnlyTunnel(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	region := localRelay(t)
	room := newEchoRoom(t)

	s, addr, err := serveTunnels(ctx, t.Logf, nil, serveOpts{
		Key:      "new",
		UDPPorts: []uint16{room.port},
		Region:   region,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if len(s.ServedTCPPorts) != 0 {
		t.Fatalf("UDP-only server admitted TCP ports: %v", s.ServedTCPPorts)
	}

	local := freePort(t)
	f, err := forwardTunnels(ctx, t.Logf, nil, forwardOpts{
		Addr: addr,
		UDP:  []portMap{{Local: local, Remote: room.port}},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if len(f.tcps) != 0 {
		t.Fatal("UDP-only forwarder must not open a TCP listener")
	}

	dst := &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(local)}
	c, err := net.DialUDP("udp4", nil, dst)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	udpEcho(t, c, []byte("voice packet"))
}

// Multi-port TCP serve + multi-mapping TCP forward, and Close frees the local
// port synchronously for immediate re-bind (retry_join invariant).
func TestMultiPortTCPAndImmediateCloseRebind(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	region := localRelay(t)
	roomA := newEchoRoom(t)
	roomB := newEchoRoom(t)

	s, addr, err := serveTunnels(ctx, t.Logf, nil, serveOpts{
		Key:      "new",
		TCPPorts: []uint16{roomA.port, roomB.port},
		Region:   region,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()

	localA := freePort(t)
	localB := freePort(t)
	f, err := forwardTunnels(ctx, t.Logf, nil, forwardOpts{
		Addr: addr,
		TCP:  []portMap{{Local: localA, Remote: roomA.port}, {Local: localB, Remote: roomB.port}},
	})
	if err != nil {
		t.Fatal(err)
	}
	tcpEcho(t, localA, "portA")
	tcpEcho(t, localB, "portB")

	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	f2, err := forwardTunnels(ctx, t.Logf, nil, forwardOpts{
		Addr: addr,
		TCP:  []portMap{{Local: localA, Remote: roomA.port}},
	})
	if err != nil {
		t.Fatalf("couldn't immediately re-bind after Close: %v", err)
	}
	f2.Close()
}

// genKeyFile writes a saved hub key and serves the same identity with hybrid + PSK.
func TestGenKeyFileAndServeSavedKey(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	region := localRelay(t)
	room := newEchoRoom(t)
	keyPath := filepath.Join(t.TempDir(), "hub.key.json")

	savedAddr, err := genKeyFile(ctx, keyPath, "", region)
	if err != nil {
		t.Fatal(err)
	}
	savedCI, err := tailcat.ParseAddr(savedAddr)
	if err != nil {
		t.Fatal(err)
	}
	if savedCI.PresharedKey.IsZero() {
		t.Fatal("generated key missing PSK")
	}

	s, servedAddr, err := serveTunnels(ctx, t.Logf, nil, serveOpts{
		Key:      keyPath,
		TCPPorts: []uint16{room.port},
		Region:   region,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()

	servedCI, err := tailcat.ParseAddr(servedAddr)
	if err != nil {
		t.Fatal(err)
	}
	if !servedCI.Hybrid || !servedCI.PresharedKey.Equal(savedCI.PresharedKey.ForHybrid()) {
		t.Fatalf("served address doesn't match saved key's hybrid form")
	}

	// Refuse a saved key that has an all-zero PSK.
	noPskPath := filepath.Join(t.TempDir(), "nopsk.key.json")
	if err := os.WriteFile(noPskPath, []byte(`{"Private":"`+"nodekey:0000000000000000000000000000000000000000000000000000000000000001"+`","Public":{}}`), 0600); err != nil {
		t.Fatal(err)
	}
	if s2, _, err := serveTunnels(ctx, t.Logf, nil, serveOpts{
		Key:      noPskPath,
		TCPPorts: []uint16{room.port},
		Region:   region,
	}); err == nil {
		s2.Close()
		t.Fatal("refused expected for key file without pre-shared key")
	}
}

// Port Forward carries other programs' UDP (a game's), which may send
// datagrams bigger than the tunnel carries (tailcat.MaxUDPPayload). Those are
// lost, but one of them must never end the flow, whichever side sent it.
func TestUDPFlowSurvivesBigDatagrams(t *testing.T) {
	region := localRelay(t)
	// Echoes, and answers "big N" with N bytes.
	server, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	port := uint16(server.LocalAddr().(*net.UDPAddr).Port)
	go func() {
		buf := make([]byte, 65535)
		for {
			n, src, err := server.ReadFromUDPAddrPort(buf)
			if err != nil {
				return
			}
			out := buf[:n]
			if size, ok := strings.CutPrefix(string(out), "big "); ok {
				n, _ := strconv.Atoi(size)
				out = make([]byte, n)
			}
			server.WriteToUDPAddrPort(out, src)
		}
	}()

	srv, addr, err := serveTunnels(t.Context(), logger.Discard, nil, serveOpts{Key: "new", UDPPorts: []uint16{port}, Region: region})
	if err != nil {
		t.Fatal(err)
	}
	defer srv.Close()
	local := freePort(t)
	f, err := forwardTunnels(t.Context(), logger.Discard, nil, forwardOpts{Addr: addr, UDP: []portMap{{Local: local, Remote: port}}})
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	c, err := net.DialUDP("udp4", nil, &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: int(local)})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	udpEcho(t, c, []byte("first"))
	drain := func() {
		buf := make([]byte, 65535)
		for {
			c.SetReadDeadline(time.Now().Add(500 * time.Millisecond))
			if _, err := c.Read(buf); err != nil {
				return
			}
		}
	}
	for _, size := range []int{1400, 8000, 60000} {
		c.Write(make([]byte, size))
		drain()
		udpEcho(t, c, []byte("after a big one sent"))
		fmt.Fprintf(c, "big %d", size)
		drain()
		start := time.Now()
		udpEcho(t, c, []byte("after a big one received"))
		if d := time.Since(start); d > 5*time.Second {
			t.Errorf("%d bytes from the server stalled the flow for %v", size, d)
		}
	}
}
