package main

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"flag"
	"fmt"
	"io"
	"net"
	"os"
	"os/signal"
	"regexp"
	"strings"
	"sync"
	"syscall"
	"time"

	"golang.org/x/crypto/ssh"
)

var ansiRe = regexp.MustCompile(`\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07`)

// Mutate net.DefaultResolver in-place on Android (where /etc/resolv.conf does not exist)
// so SSH tunnel providers resolve via EffectCraft's native Bionic DNS relay (EC_DNS_SERVERS)
// with public DNS fallback.
func init() {
	if _, err := os.Stat("/etc/resolv.conf"); err == nil && os.Getenv("EC_FORCE_DNS") != "1" {
		return
	}
	fallbackServers := []string{"1.1.1.1:53", "8.8.8.8:53", "9.9.9.9:53"}
	var udpServers []string
	if env := strings.TrimSpace(os.Getenv("EC_DNS_SERVERS")); env != "" {
		for _, s := range strings.Split(env, ",") {
			if s = strings.TrimSpace(s); s != "" {
				udpServers = append(udpServers, s)
			}
		}
	}
	udpServers = append(udpServers, fallbackServers...)

	net.DefaultResolver.PreferGo = true
	net.DefaultResolver.Dial = func(ctx context.Context, network, _ string) (net.Conn, error) {
		d := net.Dialer{Timeout: 4 * time.Second}
		list := fallbackServers
		if strings.HasPrefix(network, "udp") {
			list = udpServers
		}
		var lastErr error
		for _, srv := range list {
			conn, err := d.DialContext(ctx, network, srv)
			if err == nil {
				return conn, nil
			}
			lastErr = err
		}
		return nil, lastErr
	}
}

type targetSpec struct {
	addr       string
	user       string
	bindHost   string
	remotePort uint32
	wantPTY    bool
}

func makeSigner() (ssh.Signer, error) {
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		return nil, err
	}
	return ssh.NewSignerFromKey(priv)
}

func buildTargets(provider, token, subdomain, customHost, customUser string, remotePort int) ([]targetSpec, error) {
	switch strings.ToLower(strings.TrimSpace(provider)) {
	case "pinggy":
		user := "free"
		if t := strings.TrimSpace(token); t != "" {
			user = t
		}
		// Force clean JSON/API forwarding without browser interstitials on Pinggy free/pro.
		return []targetSpec{
			{addr: "a.pinggy.io:443", user: user, bindHost: "0.0.0.0", remotePort: 0, wantPTY: true},
			{addr: "free.pinggy.io:443", user: user, bindHost: "0.0.0.0", remotePort: 0, wantPTY: true},
		}, nil
	case "localhost-run", "localhostrun", "lhr":
		return []targetSpec{
			{addr: "localhost.run:22", user: "nokey", bindHost: "localhost", remotePort: 80, wantPTY: true},
			{addr: "ssh.localhost.run:443", user: "nokey", bindHost: "localhost", remotePort: 80, wantPTY: true},
		}, nil
	case "serveo":
		bind := strings.TrimSpace(subdomain)
		return []targetSpec{
			{addr: "serveo.net:443", user: "effectcraft", bindHost: bind, remotePort: 80, wantPTY: true},
			{addr: "serveo.net:22", user: "effectcraft", bindHost: bind, remotePort: 80, wantPTY: true},
		}, nil
	case "custom":
		host := strings.TrimSpace(customHost)
		if host == "" {
			return nil, fmt.Errorf("custom provider requires --host host:port")
		}
		if !strings.Contains(host, ":") {
			host += ":22"
		}
		user := strings.TrimSpace(customUser)
		if user == "" {
			user = "nokey"
		}
		rp := uint32(80)
		if remotePort >= 0 {
			rp = uint32(remotePort)
		}
		return []targetSpec{
			{addr: host, user: user, bindHost: strings.TrimSpace(subdomain), remotePort: rp, wantPTY: true},
		}, nil
	default:
		return nil, fmt.Errorf("unknown provider %q (use pinggy, localhost-run, serveo, or custom)", provider)
	}
}

func emitLines(prefix string, r io.Reader) {
	sc := bufio.NewScanner(r)
	// Handle CR-delimited progress/banner lines cleanly as well as LF.
	sc.Split(func(data []byte, atEOF bool) (advance int, token []byte, err error) {
		for i, b := range data {
			if b == '\n' || b == '\r' {
				return i + 1, data[:i], nil
			}
		}
		if atEOF && len(data) > 0 {
			return len(data), data, nil
		}
		return 0, nil, nil
	})
	sc.Buffer(make([]byte, 4096), 128*1024)
	for sc.Scan() {
		clean := strings.TrimSpace(ansiRe.ReplaceAllString(sc.Text(), ""))
		if clean != "" {
			fmt.Printf("%s%s\n", prefix, clean)
		}
	}
}

type closeWriter interface {
	CloseWrite() error
}

func bridge(remote net.Conn, localAddr string) {
	defer remote.Close()
	local, err := net.DialTimeout("tcp", localAddr, 5*time.Second)
	if err != nil {
		return
	}
	defer local.Close()

	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, _ = io.Copy(local, remote)
		if cw, ok := local.(closeWriter); ok {
			_ = cw.CloseWrite()
		}
	}()
	go func() {
		defer wg.Done()
		_, _ = io.Copy(remote, local)
		if cw, ok := remote.(closeWriter); ok {
			_ = cw.CloseWrite()
		}
	}()
	wg.Wait()
}

func dialAndServe(ctx context.Context, spec targetSpec, localAddr string, signer ssh.Signer) error {
	dialer := net.Dialer{Timeout: 10 * time.Second, KeepAlive: 20 * time.Second}
	rawConn, err := dialer.DialContext(ctx, "tcp", spec.addr)
	if err != nil {
		return fmt.Errorf("dial %s: %w", spec.addr, err)
	}

	authMethods := []ssh.AuthMethod{
		ssh.Password(""),
		ssh.KeyboardInteractive(func(_, _ string, questions []string, _ []bool) ([]string, error) {
			return make([]string, len(questions)), nil
		}),
	}
	if signer != nil {
		authMethods = append([]ssh.AuthMethod{ssh.PublicKeys(signer)}, authMethods...)
	}

	cfg := &ssh.ClientConfig{
		User:            spec.user,
		Auth:            authMethods,
		HostKeyCallback: ssh.InsecureIgnoreHostKey(),
		Timeout:         12 * time.Second,
	}

	sshConn, chans, reqs, err := ssh.NewClientConn(rawConn, spec.addr, cfg)
	if err != nil {
		_ = rawConn.Close()
		return fmt.Errorf("ssh handshake %s: %w", spec.addr, err)
	}
	client := ssh.NewClient(sshConn, chans, reqs)
	defer client.Close()

	listenAddr := fmt.Sprintf("%s:%d", spec.bindHost, spec.remotePort)
	ln, err := client.Listen("tcp", listenAddr)
	if err != nil {
		// Retry once with empty bind host (some servers disallow explicit 0.0.0.0 or localhost).
		ln, err = client.Listen("tcp", fmt.Sprintf(":%d", spec.remotePort))
		if err != nil {
			return fmt.Errorf("remote listen %s on %s: %w", listenAddr, spec.addr, err)
		}
	}
	defer ln.Close()

	fmt.Printf("ECTUNNEL_CONNECTED host=%s addr=%s\n", spec.addr, ln.Addr().String())

	// Open session with stdin kept open so Pinggy / localhost.run / Serveo immediately emit URL banners.
	session, err := client.NewSession()
	if err == nil {
		defer session.Close()
		_, _ = session.StdinPipe()
		if stdout, err := session.StdoutPipe(); err == nil {
			go emitLines("", stdout)
		}
		if stderr, err := session.StderrPipe(); err == nil {
			go emitLines("", stderr)
		}
		if spec.wantPTY {
			_ = session.RequestPty("xterm", 24, 120, ssh.TerminalModes{
				ssh.ECHO:          0,
				ssh.TTY_OP_ISPEED: 14400,
				ssh.TTY_OP_OSPEED: 14400,
			})
		}
		_ = session.Shell()
	}

	// Keepalive prevents mobile carrier NATs from dropping idle MCP tunnels.
	stopKA := make(chan struct{})
	defer close(stopKA)
	go func() {
		t := time.NewTicker(20 * time.Second)
		defer t.Stop()
		for {
			select {
			case <-stopKA:
				return
			case <-ctx.Done():
				_ = ln.Close()
				_ = client.Close()
				return
			case <-t.C:
				_, _, _ = client.SendRequest("keepalive@openssh.com", true, nil)
			}
		}
	}()

	for {
		remote, err := ln.Accept()
		if err != nil {
			if ctx.Err() != nil {
				return nil
			}
			return fmt.Errorf("tunnel closed: %w", err)
		}
		go bridge(remote, localAddr)
	}
}

func main() {
	provider := flag.String("provider", "cloud-relay", "Tunnel provider: cloud-relay, pinggy, localhost-run, serveo, custom")
	localAddr := flag.String("local", "127.0.0.1:9877", "Local TCP address to forward to")
	localToken := flag.String("local-token", "", "Local MCP Bearer token (used by cloud-relay)")
	relayURL := flag.String("relay-url", "", "WebSocket relay URL (wss://.../relay/<token>) for cloud-relay")
	token := flag.String("token", "", "Optional provider token (e.g. Pinggy Pro)")
	subdomain := flag.String("subdomain", "", "Optional custom subdomain (Serveo / custom)")
	customHost := flag.String("host", "", "SSH host:port for custom provider")
	customUser := flag.String("user", "nokey", "SSH username for custom provider")
	remotePort := flag.Int("remote-port", 80, "Remote listen port for custom provider")
	flag.Parse()

	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer cancel()

	if strings.EqualFold(strings.TrimSpace(*provider), "cloud-relay") {
		if strings.TrimSpace(*relayURL) == "" {
			fmt.Fprintln(os.Stderr, "ectunnel error: --provider cloud-relay requires --relay-url wss://.../relay/<token>")
			os.Exit(2)
		}
		if err := runCloudRelay(ctx, strings.TrimSpace(*relayURL), *localAddr, *localToken); err != nil {
			fmt.Fprintf(os.Stderr, "ectunnel failed: %v\n", err)
			os.Exit(1)
		}
		return
	}

	targets, err := buildTargets(*provider, *token, *subdomain, *customHost, *customUser, *remotePort)
	if err != nil {
		fmt.Fprintf(os.Stderr, "ectunnel error: %v\n", err)
		os.Exit(2)
	}

	signer, _ := makeSigner()

	var lastErr error
	for _, spec := range targets {
		if ctx.Err() != nil {
			break
		}
		err := dialAndServe(ctx, spec, *localAddr, signer)
		if err == nil || ctx.Err() != nil {
			return
		}
		lastErr = err
		fmt.Fprintf(os.Stderr, "ectunnel warning (%s): %v\n", spec.addr, err)
	}
	if lastErr != nil {
		fmt.Fprintf(os.Stderr, "ectunnel failed: %v\n", lastErr)
		os.Exit(1)
	}
}
