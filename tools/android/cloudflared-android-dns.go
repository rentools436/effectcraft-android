package main

import (
	"context"
	"net"
	"os"
	"strings"
	"time"
)

// Android has no /etc/resolv.conf, so upstream static cloudflared defaults to [::1]:53 and fails.
// Mutate net.DefaultResolver in-place (preserving method values captured by edgediscovery) so
// quick tunnel provisioning, edge SRV/IP lookups, and prechecks all use EffectCraft's native
// Android Bionic DNS relay (EC_DNS_SERVERS) with public DNS fallback.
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
