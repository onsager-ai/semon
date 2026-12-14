// The one-shot workflow builds this standard-library helper for its isolated container.
package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"
)

const (
	semon         = "/opt/semon"
	loader        = "/lib64/ld-linux-x86-64.so.2"
	address       = "127.0.0.1:17431"
	receiverURL   = "http://" + address
	fixtureHost   = "fixture-origin"
	project       = "bush-phase1-synthetic-20261214"
	needle        = "amber apricot crate"
	memoryPath    = "claude/" + project + "/orchard.md"
	ownerScope    = "fleet_and_owner_log"
	protocol      = "2025-11-25"
	responseLimit = 64 << 10
)

// Keep these exit codes in sync with the runner's fixed status messages.
const (
	failABI = iota + 10
	failSetup
	failReceiver
	failPair
	failSend
	failIndex
	failCLI
	failHTTP
	failMCP
	failCleanup
)

type object = map[string]any

type fixture struct {
	root, machine, fleetToken string
	http                      *http.Client
}

func (f *fixture) path(parts ...string) string {
	return filepath.Join(f.root, filepath.Join(parts...))
}

func (f *fixture) command(ctx context.Context, role, program string, args ...string) *exec.Cmd {
	home := f.path(role)
	cmd := exec.CommandContext(ctx, program, args...)
	cmd.Dir = home
	cmd.Env = []string{
		"PATH=/usr/bin:/bin", "LC_ALL=C", "HOME=" + home, "TMPDIR=" + home,
		"XDG_CONFIG_HOME=" + filepath.Join(home, "config"),
		"XDG_STATE_HOME=" + filepath.Join(home, "state"),
		"XDG_CACHE_HOME=" + filepath.Join(home, "cache"),
		"SEMON_PRICING_REFRESH=off",
	}
	cmd.WaitDelay = 2 * time.Second
	return cmd
}

func (f *fixture) run(ctx context.Context, role string, input []byte, args ...string) ([]byte, error) {
	ctx, cancel := context.WithTimeout(ctx, 35*time.Second)
	defer cancel()
	cmd := f.command(ctx, role, semon, args...)
	cmd.Stdin = bytes.NewReader(input)
	return cmd.Output()
}

func (f *fixture) checkABI(ctx context.Context) bool {
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if f.command(ctx, ".", loader, "--verify", semon).Run() != nil {
		return false
	}
	for _, check := range [][]string{{loader, "--list"}, {"/usr/bin/ldd", "-v"}} {
		output, err := f.command(ctx, ".", check[0], check[1], semon).CombinedOutput()
		if err != nil || bytes.Contains(output, []byte("not found")) ||
			!bytes.Contains(output, []byte("libc.so.6")) {
			return false
		}
	}
	// Resolve lazy relocations and versioned dependencies before any send.
	cmd := f.command(ctx, ".", semon, "--version")
	cmd.Env = append(cmd.Env, "LD_BIND_NOW=1")
	output, err := cmd.CombinedOutput()
	return err == nil && string(output) == "semon 0.1.0\n"
}

func writeJSON(path string, value any) error {
	data, err := json.Marshal(value)
	if err != nil {
		return err
	}
	return os.WriteFile(path, data, 0600)
}

func (f *fixture) prepare() bool {
	var random [36]byte
	if _, err := rand.Read(random[:]); err != nil {
		return false
	}
	// Semon's native machine ID is a timestamp followed by four random bytes.
	f.machine = fmt.Sprintf("machine-%08x%s", time.Now().Unix(), hex.EncodeToString(random[:4]))
	f.fleetToken = hex.EncodeToString(random[4:])
	for _, dir := range []string{
		f.path("sender", "claude", "projects", project, "memory"),
		f.path("sender", "config", "semon"), f.path("sender", "state"),
		f.path("receiver"), f.path("indexer"), f.path("client"),
	} {
		if os.MkdirAll(dir, 0700) != nil {
			return false
		}
	}
	if os.WriteFile(f.path("sender", "config", "semon", "machine-id"), []byte(f.machine+"\n"), 0600) != nil ||
		os.WriteFile(f.path("sender", "claude", "projects", project, "memory", "orchard.md"), []byte(needle+"\n"), 0600) != nil ||
		os.WriteFile(f.path("client", "token"), []byte(f.fleetToken+"\n"), 0600) != nil {
		return false
	}
	digest := sha256.Sum256([]byte(f.fleetToken))
	return writeJSON(f.path("receiver", "search.json"), object{
		"phase": "fleet_only", "db_path": f.path("indexer", "search.sqlite3"),
		"tokens": []object{{"id": "fixture-fleet", "sha256": hex.EncodeToString(digest[:]), "scopes": []string{"search:fleet"}}},
	}) == nil
}

func (f *fixture) request(ctx context.Context, method, path, token string, input []byte) (int, []byte, error) {
	req, err := http.NewRequestWithContext(ctx, method, receiverURL+path, bytes.NewReader(input))
	if err != nil {
		return 0, nil, err
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	if input != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	resp, err := f.http.Do(req)
	if err != nil {
		return 0, nil, err
	}
	defer resp.Body.Close()
	data, err := io.ReadAll(io.LimitReader(resp.Body, responseLimit+1))
	if len(data) > responseLimit || resp.Header.Get("Content-Type") != "application/json" ||
		resp.Header.Get("Cache-Control") != "no-store" {
		return resp.StatusCode, nil, fmt.Errorf("invalid fixture response")
	}
	return resp.StatusCode, data, err
}

func (f *fixture) waitReceiver(ctx context.Context, done <-chan struct{}) bool {
	ctx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		status, _, err := f.request(ctx, http.MethodGet, "/api/search?status=1", "", nil)
		if status != 0 {
			return err == nil && status == http.StatusUnauthorized
		}
		select {
		case <-ctx.Done():
			return false
		case <-done:
			return false
		case <-ticker.C:
		}
	}
}

func stopReceiver(cmd *exec.Cmd, done <-chan struct{}) bool {
	group := -cmd.Process.Pid
	_ = syscall.Kill(group, syscall.SIGTERM)
	deadline := time.Now().Add(4 * time.Second)
	select {
	case <-done:
	case <-time.After(time.Until(deadline)):
		_ = syscall.Kill(group, syscall.SIGKILL)
		return false
	}
	for syscall.Kill(group, 0) != syscall.ESRCH {
		if time.Now().After(deadline) {
			_ = syscall.Kill(group, syscall.SIGKILL)
			return false
		}
		time.Sleep(20 * time.Millisecond)
	}
	conn, err := net.DialTimeout("tcp", address, time.Second)
	if conn != nil {
		conn.Close()
	}
	return err != nil
}

func (f *fixture) pair(ctx context.Context) bool {
	output, err := f.run(ctx, "receiver", nil, "pair", "--dir", f.path("receiver", "received"))
	code, _, found := strings.Cut(string(output), " (expires at Unix ")
	if err != nil || !found || len(code) != 11 || code[5] != '-' {
		return false
	}
	// The client-side pair command would also try to start a background sender.
	request, err := json.Marshal(object{"version": 1, "code": code, "machine_id": f.machine, "hostname": fixtureHost})
	if err != nil {
		return false
	}
	status, data, err := f.request(ctx, http.MethodPost, "/v1/pair", "", request)
	var reply struct {
		Version int    `json:"version"`
		Token   string `json:"token"`
		Machine string `json:"machine_id"`
	}
	if err != nil || status != http.StatusOK || json.Unmarshal(data, &reply) != nil ||
		reply.Version != 1 || reply.Machine != f.machine || reply.Token == "" || reply.Token == f.fleetToken {
		return false
	}
	return writeJSON(f.path("sender", "config", "semon", "pair.json"), object{
		"url": receiverURL, "token": reply.Token, "machine_id": f.machine,
	}) == nil
}

func (f *fixture) receivedFixture() bool {
	root := f.path("receiver", "received", "machines", f.machine, "memory")
	content, err := os.ReadFile(filepath.Join(root, memoryPath))
	if err != nil || string(content) != needle+"\n" {
		return false
	}
	manifest, err := os.ReadFile(filepath.Join(root, "manifest.json"))
	var data struct {
		Version  int `json:"version"`
		Redactor int `json:"redactor_version"`
		Entries  []struct {
			Path  string `json:"path"`
			SHA   string `json:"sha256"`
			Bytes int    `json:"bytes"`
		} `json:"entries"`
	}
	if err != nil || json.Unmarshal(manifest, &data) != nil || data.Version != 1 || data.Redactor != 1 || len(data.Entries) != 1 {
		return false
	}
	digest := sha256.Sum256(content)
	entry := data.Entries[0]
	return entry.Path == memoryPath && entry.SHA == hex.EncodeToString(digest[:]) && entry.Bytes == len(content)
}

func hitOK(data []byte) bool {
	var result struct {
		Total     int               `json:"total"`
		IndexAsOf map[string]string `json:"index_as_of"`
		Hits      []struct {
			Kind    string `json:"kind"`
			Host    string `json:"host"`
			Path    string `json:"path_or_link"`
			Snippet string `json:"snippet"`
		} `json:"hits"`
	}
	if json.Unmarshal(data, &result) != nil || result.Total != 1 || len(result.Hits) != 1 {
		return false
	}
	hit := result.Hits[0]
	_, err := time.Parse(time.RFC3339Nano, result.IndexAsOf[fixtureHost])
	return err == nil && hit.Kind == "memory" && hit.Host == fixtureHost && hit.Path == memoryPath &&
		strings.Contains(hit.Snippet, needle)
}

func statusOK(data []byte) bool {
	type source struct {
		Kind     string `json:"source_kind"`
		Scope    string `json:"scope"`
		State    string `json:"state"`
		Received string `json:"received_cursor"`
		Indexed  string `json:"indexed_cursor"`
		Lag      *int   `json:"lag_secs"`
	}
	var status struct {
		Hosts map[string]struct {
			Sources []source `json:"sources"`
		} `json:"hosts"`
		ZeroResults *int `json:"zero_results"`
	}
	if json.Unmarshal(data, &status) != nil || status.ZeroResults == nil || *status.ZeroResults != 0 || len(status.Hosts) != 1 {
		return false
	}
	ready := 0
	for _, source := range status.Hosts[fixtureHost].Sources {
		if source.Scope != "fleet" {
			return false
		}
		if source.Kind == "memory" && source.State == "ready" && source.Received != "" &&
			source.Received == source.Indexed && source.Lag != nil && *source.Lag == 0 {
			ready++
		}
	}
	return ready == 1
}

func (f *fixture) checkCLI(ctx context.Context) bool {
	base := []string{"query", "search", "--url", receiverURL, "--token-file", f.path("client", "token"), "--json"}
	for _, check := range []struct {
		args []string
		ok   func([]byte) bool
	}{
		{[]string{needle, "--kind", "memory", "--limit", "1"}, hitOK},
		{[]string{"--status"}, statusOK},
	} {
		output, err := f.run(ctx, "client", nil, append(base, check.args...)...)
		if err != nil || !check.ok(output) {
			return false
		}
		denied := append(append(base, check.args...), "--scope", ownerScope)
		output, err = f.run(ctx, "client", nil, denied...)
		failure, ok := err.(*exec.ExitError)
		if !ok || failure.ExitCode() != 1 || len(output) != 0 ||
			!bytes.Contains(failure.Stderr, []byte("search receiver returned HTTP 403")) {
			return false
		}
	}
	return true
}

func (f *fixture) checkHTTP(ctx context.Context) bool {
	for _, check := range []struct {
		query url.Values
		ok    func([]byte) bool
	}{
		{url.Values{"q": {needle}, "kind": {"memory"}, "limit": {"1"}}, hitOK},
		{url.Values{"status": {"1"}}, statusOK},
	} {
		status, data, err := f.request(ctx, http.MethodGet, "/api/search?"+check.query.Encode(), f.fleetToken, nil)
		if err != nil || status != http.StatusOK || !check.ok(data) {
			return false
		}
		check.query.Set("scope", ownerScope)
		status, data, err = f.request(ctx, http.MethodGet, "/api/search?"+check.query.Encode(), f.fleetToken, nil)
		var refusal map[string]string
		if err != nil || status != http.StatusForbidden || json.Unmarshal(data, &refusal) != nil ||
			len(refusal) != 1 || refusal["error"] != "search scope unavailable" {
			return false
		}
	}
	return true
}

func (f *fixture) checkMCP(ctx context.Context) bool {
	var input bytes.Buffer
	encode := json.NewEncoder(&input)
	queries := []object{
		{"query": needle, "kind": "memory", "limit": 1}, {"status": true},
		{"query": needle, "kind": "memory", "limit": 1, "scope": ownerScope},
		{"status": true, "scope": ownerScope},
	}
	requests := []object{
		{"id": 1, "method": "initialize", "params": object{"protocolVersion": protocol}},
		{"method": "notifications/initialized"},
	}
	for i, query := range queries {
		requests = append(requests, object{"id": i + 2, "method": "tools/call", "params": object{"name": "search", "arguments": query}})
	}
	for _, request := range requests {
		request["jsonrpc"] = "2.0"
		if encode.Encode(request) != nil {
			return false
		}
	}
	output, err := f.run(ctx, "client", input.Bytes(), "mcp", "--remote", receiverURL, "--token-file", f.path("client", "token"))
	if err != nil || len(output) > responseLimit {
		return false
	}
	decode := json.NewDecoder(bytes.NewReader(output))
	for id := 1; id <= 5; id++ {
		var reply struct {
			ID      int             `json:"id"`
			JSONRPC string          `json:"jsonrpc"`
			Error   json.RawMessage `json:"error"`
			Result  struct {
				Protocol   string          `json:"protocolVersion"`
				IsError    *bool           `json:"isError"`
				Structured json.RawMessage `json:"structuredContent"`
				Content    []struct {
					Type string `json:"type"`
					Text string `json:"text"`
				} `json:"content"`
			} `json:"result"`
		}
		if decode.Decode(&reply) != nil || reply.ID != id || reply.JSONRPC != "2.0" || reply.Error != nil {
			return false
		}
		result := reply.Result
		if id == 1 {
			if result.Protocol != protocol {
				return false
			}
			continue
		}
		if len(result.Content) != 1 || result.Content[0].Type != "text" || result.IsError == nil || *result.IsError != (id >= 4) {
			return false
		}
		data := []byte(result.Content[0].Text)
		if id == 2 && (!hitOK(result.Structured) || !hitOK(data)) ||
			id == 3 && (!statusOK(result.Structured) || !statusOK(data)) {
			return false
		}
		if id >= 4 {
			var refusal struct {
				Error map[string]string `json:"error"`
			}
			if result.Structured != nil || json.Unmarshal(data, &refusal) != nil ||
				refusal.Error["code"] != "scope_unavailable" || refusal.Error["message"] != "Search scope unavailable (403)" {
				return false
			}
		}
	}
	return decode.Decode(new(any)) == io.EOF
}

func rehearse(ctx context.Context) (result int) {
	root, err := os.MkdirTemp("/fixture", "run-")
	if err != nil {
		return failSetup
	}
	defer func() {
		if os.RemoveAll(root) != nil {
			result = failCleanup
		}
		if _, err := os.Lstat(root); !os.IsNotExist(err) {
			result = failCleanup
		}
	}()
	f := fixture{root: root, http: &http.Client{
		Timeout: 3 * time.Second, Transport: &http.Transport{DisableKeepAlives: true},
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}}
	if !f.checkABI(ctx) {
		return failABI
	}
	if !f.prepare() {
		return failSetup
	}
	// The fixture owns the receiver process group, including any query workers.
	receiver := f.command(context.Background(), "receiver", semon, "receive", "--dir", f.path("receiver", "received"),
		"--listen", address, "--search-config", f.path("receiver", "search.json"), "--query-workers", "1", "--max-bytes", "32M")
	receiver.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	if receiver.Start() != nil {
		return failReceiver
	}
	done := make(chan struct{})
	go func() {
		_ = receiver.Wait()
		close(done)
	}()
	defer func() {
		if !stopReceiver(receiver, done) {
			result = failCleanup
		}
	}()
	if !f.waitReceiver(ctx, done) {
		return failReceiver
	}
	if !f.pair(ctx) {
		return failPair
	}
	// Both foreground commands are waited for even when a timeout kills them.
	if _, err := f.run(ctx, "sender", nil, "push", "--state", f.path("sender", "state", "push.json"),
		"--claude-home", f.path("sender", "claude"), "--push-memory", "--push-memory-project", project); err != nil || !f.receivedFixture() {
		return failSend
	}
	if output, err := f.run(ctx, "indexer", nil, "search-index", "--once", "--thermal-sensor", "off",
		"--db", f.path("indexer", "search.sqlite3"), "--received-dir", f.path("receiver", "received"),
		"--memory-machine", f.machine, "--memory-project", project); err != nil ||
		!bytes.Contains(output, []byte(" memory_indexed=1 memory_unavailable=0 ")) {
		return failIndex
	}
	if !f.checkCLI(ctx) {
		return failCLI
	}
	if !f.checkHTTP(ctx) {
		return failHTTP
	}
	if !f.checkMCP(ctx) {
		return failMCP
	}
	return 0
}

func main() {
	syscall.Umask(0077)
	lifecycle, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	ctx, cancel := context.WithTimeout(lifecycle, 150*time.Second)
	result := rehearse(ctx)
	cancel()
	stop()
	os.Exit(result)
}
