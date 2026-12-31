package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha1"
	"crypto/tls"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

const wsGUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

type wsConn struct {
	raw net.Conn
	br  *bufio.Reader
	mu  sync.Mutex
}

func dialWebSocket(ctx context.Context, wsURL string) (*wsConn, error) {
	u, err := url.Parse(wsURL)
	if err != nil {
		return nil, fmt.Errorf("invalid relay URL: %w", err)
	}
	useTLS := strings.EqualFold(u.Scheme, "wss")
	if !useTLS && !strings.EqualFold(u.Scheme, "ws") {
		return nil, fmt.Errorf("relay URL must use wss:// or ws://")
	}
	host := u.Host
	if !strings.Contains(host, ":") {
		if useTLS {
			host += ":443"
		} else {
			host += ":80"
		}
	}
	dialer := &net.Dialer{Timeout: 12 * time.Second, KeepAlive: 20 * time.Second}
	var conn net.Conn
	if useTLS {
		serverName, _, splitErr := net.SplitHostPort(host)
		if splitErr != nil {
			serverName = u.Hostname()
		}
		td := &tls.Dialer{
			NetDialer: dialer,
			Config:    &tls.Config{ServerName: serverName, MinVersion: tls.VersionTLS12},
		}
		conn, err = td.DialContext(ctx, "tcp", host)
	} else {
		conn, err = dialer.DialContext(ctx, "tcp", host)
	}
	if err != nil {
		return nil, fmt.Errorf("connect %s: %w", host, err)
	}

	var keyBytes [16]byte
	if _, err := rand.Read(keyBytes[:]); err != nil {
		_ = conn.Close()
		return nil, err
	}
	wsKey := base64.StdEncoding.EncodeToString(keyBytes[:])
	path := u.RequestURI()
	if path == "" {
		path = "/"
	}

	req := fmt.Sprintf(
		"GET %s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\nUser-Agent: effectcraft-ectunnel/0.27.1\r\n\r\n",
		path, u.Host, wsKey,
	)
	_ = conn.SetDeadline(time.Now().Add(12 * time.Second))
	if _, err := io.WriteString(conn, req); err != nil {
		_ = conn.Close()
		return nil, err
	}

	br := bufio.NewReaderSize(conn, 64*1024)
	statusLine, err := br.ReadString('\n')
	if err != nil {
		_ = conn.Close()
		return nil, fmt.Errorf("ws handshake read: %w", err)
	}
	if !strings.Contains(statusLine, " 101 ") {
		_ = conn.Close()
		return nil, fmt.Errorf("ws handshake rejected: %s", strings.TrimSpace(statusLine))
	}

	accept := ""
	for {
		line, err := br.ReadString('\n')
		if err != nil {
			_ = conn.Close()
			return nil, err
		}
		line = strings.TrimRight(line, "\r\n")
		if line == "" {
			break
		}
		if k, v, ok := strings.Cut(line, ":"); ok && strings.EqualFold(strings.TrimSpace(k), "sec-websocket-accept") {
			accept = strings.TrimSpace(v)
		}
	}
	h := sha1.Sum([]byte(wsKey + wsGUID))
	expected := base64.StdEncoding.EncodeToString(h[:])
	if accept != expected {
		_ = conn.Close()
		return nil, fmt.Errorf("invalid Sec-WebSocket-Accept header")
	}
	_ = conn.SetDeadline(time.Time{})
	return &wsConn{raw: conn, br: br}, nil
}

func (c *wsConn) writeFrame(opcode byte, payload []byte) error {
	c.mu.Lock()
	defer c.mu.Unlock()

	var hdr [14]byte
	hdr[0] = 0x80 | (opcode & 0x0F)
	n := 2
	plen := len(payload)
	if plen < 126 {
		hdr[1] = 0x80 | byte(plen)
	} else if plen <= 65535 {
		hdr[1] = 0x80 | 126
		binary.BigEndian.PutUint16(hdr[2:4], uint16(plen))
		n = 4
	} else {
		hdr[1] = 0x80 | 127
		binary.BigEndian.PutUint64(hdr[2:10], uint64(plen))
		n = 10
	}
	var mask [4]byte
	_, _ = rand.Read(mask[:])
	copy(hdr[n:n+4], mask[:])
	n += 4

	masked := make([]byte, plen)
	for i := 0; i < plen; i++ {
		masked[i] = payload[i] ^ mask[i&3]
	}
	_ = c.raw.SetWriteDeadline(time.Now().Add(20 * time.Second))
	if _, err := c.raw.Write(hdr[:n]); err != nil {
		return err
	}
	if plen > 0 {
		if _, err := c.raw.Write(masked); err != nil {
			return err
		}
	}
	return nil
}

func (c *wsConn) readMessage() (byte, []byte, error) {
	var msgOpcode byte
	var assembled bytes.Buffer
	for {
		var h2 [2]byte
		if _, err := io.ReadFull(c.br, h2[:]); err != nil {
			return 0, nil, err
		}
		fin := (h2[0] & 0x80) != 0
		opcode := h2[0] & 0x0F
		masked := (h2[1] & 0x80) != 0
		plen := uint64(h2[1] & 0x7F)
		switch plen {
		case 126:
			var ext [2]byte
			if _, err := io.ReadFull(c.br, ext[:]); err != nil {
				return 0, nil, err
			}
			plen = uint64(binary.BigEndian.Uint16(ext[:]))
		case 127:
			var ext [8]byte
			if _, err := io.ReadFull(c.br, ext[:]); err != nil {
				return 0, nil, err
			}
			plen = binary.BigEndian.Uint64(ext[:])
		}
		if plen > 16*1024*1024 {
			return 0, nil, fmt.Errorf("frame too large: %d", plen)
		}
		var mask [4]byte
		if masked {
			if _, err := io.ReadFull(c.br, mask[:]); err != nil {
				return 0, nil, err
			}
		}
		payload := make([]byte, plen)
		if plen > 0 {
			if _, err := io.ReadFull(c.br, payload); err != nil {
				return 0, nil, err
			}
		}
		if masked {
			for i := range payload {
				payload[i] ^= mask[i&3]
			}
		}

		// Control frames can arrive between fragments.
		if opcode == 0x9 { // Ping
			_ = c.writeFrame(0xA, payload)
			continue
		}
		if opcode == 0xA { // Pong
			continue
		}
		if opcode == 0x8 { // Close
			return 0x8, payload, io.EOF
		}

		if opcode != 0 {
			msgOpcode = opcode
		}
		assembled.Write(payload)
		if fin {
			return msgOpcode, assembled.Bytes(), nil
		}
	}
}

func (c *wsConn) close() {
	_ = c.writeFrame(0x8, nil)
	_ = c.raw.Close()
}

type relayMsg struct {
	Type       string `json:"type"`
	ReqID      string `json:"reqId,omitempty"`
	Full       bool   `json:"full,omitempty"`
	Body       string `json:"body,omitempty"`
	ToolsCount int    `json:"tools_count,omitempty"`
	Tools      any    `json:"tools,omitempty"`
}

func forwardLocalMCP(localURL, localToken, body string) (string, error) {
	req, err := http.NewRequest(http.MethodPost, localURL, strings.NewReader(body))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json, text/event-stream")
	if localToken != "" {
		req.Header.Set("Authorization", "Bearer "+localToken)
	}
	client := &http.Client{Timeout: 15 * time.Second}
	resp, err := client.Do(req)
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(io.LimitReader(resp.Body, 12*1024*1024))
	if err != nil {
		return "", err
	}
	return string(data), nil
}

func runCloudRelay(ctx context.Context, relayURL, localAddr, localToken string) error {
	localURL := fmt.Sprintf("http://%s/mcp", localAddr)
	if !strings.HasPrefix(localAddr, "127.0.0.1:") && !strings.HasPrefix(localAddr, "localhost:") {
		if !strings.Contains(localAddr, ":") {
			localURL = "http://127.0.0.1:" + localAddr + "/mcp"
		}
	}

	// Derive public HTTPS base URL purely for reporting.
	publicBase := relayURL
	if u, err := url.Parse(relayURL); err == nil {
		scheme := "https"
		if strings.EqualFold(u.Scheme, "ws") {
			scheme = "http"
		}
		publicBase = fmt.Sprintf("%s://%s", scheme, u.Host)
	}

	backoff := 1 * time.Second
	for ctx.Err() == nil {
		ws, err := dialWebSocket(ctx, relayURL)
		if err != nil {
			fmt.Printf("ECTUNNEL_RELAY_RETRY err=%s\n", err.Error())
			select {
			case <-ctx.Done():
				return nil
			case <-time.After(backoff):
			}
			if backoff < 10*time.Second {
				backoff *= 2
			}
			continue
		}
		backoff = 1 * time.Second
		fmt.Printf("ECTUNNEL_RELAY_CONNECTED base=%s\n", publicBase)

		// Push initial tools catalog snapshot so Gemini/Claude see full metadata even while idle.
		go func() {
			raw, err := forwardLocalMCP(localURL, localToken, `{"jsonrpc":"2.0","id":0,"method":"tools/list","params":{}}`)
			if err != nil {
				hello, _ := json.Marshal(relayMsg{Type: "hello"})
				_ = ws.writeFrame(0x1, hello)
				return
			}
			var parsed struct {
				Result struct {
					Tools []json.RawMessage `json:"tools"`
				} `json:"result"`
			}
			if json.Unmarshal([]byte(raw), &parsed) == nil && len(parsed.Result.Tools) > 0 {
				hello, _ := json.Marshal(relayMsg{
					Type:       "hello",
					ToolsCount: len(parsed.Result.Tools),
					Tools:      parsed.Result.Tools,
				})
				_ = ws.writeFrame(0x1, hello)
				return
			}
			hello, _ := json.Marshal(relayMsg{Type: "hello"})
			_ = ws.writeFrame(0x1, hello)
		}()

		stopPing := make(chan struct{})
		go func() {
			t := time.NewTicker(25 * time.Second)
			defer t.Stop()
			for {
				select {
				case <-stopPing:
					return
				case <-ctx.Done():
					ws.close()
					return
				case <-t.C:
					ping, _ := json.Marshal(relayMsg{Type: "ping"})
					_ = ws.writeFrame(0x1, ping)
				}
			}
		}()

		for ctx.Err() == nil {
			op, data, err := ws.readMessage()
			if err != nil {
				break
			}
			if op != 0x1 {
				continue
			}
			var msg relayMsg
			if json.Unmarshal(data, &msg) != nil || msg.Type != "rpc" || msg.ReqID == "" {
				continue
			}
			go func(reqID, body string, full bool) {
				targetURL := localURL
				if full {
					targetURL += "?full=1"
				}
				respBody, err := forwardLocalMCP(targetURL, localToken, body)
				if err != nil {
					errJSON, _ := json.Marshal(map[string]any{
						"jsonrpc": "2.0",
						"id":      nil,
						"error":   map[string]any{"code": -32005, "message": "local MCP error: " + err.Error()},
					})
					respBody = string(errJSON)
				}
				out, _ := json.Marshal(relayMsg{Type: "rpc_res", ReqID: reqID, Body: respBody})
				_ = ws.writeFrame(0x1, out)
			}(msg.ReqID, msg.Body, msg.Full)
		}

		close(stopPing)
		ws.close()
		if ctx.Err() != nil {
			return nil
		}
		fmt.Println("ECTUNNEL_RELAY_RECONNECTING")
		select {
		case <-ctx.Done():
			return nil
		case <-time.After(2 * time.Second):
		}
	}
	return nil
}
