package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

type testClient struct {
	t     *testing.T
	base  string
	token string
	user  User
	http  *http.Client
}

func TestCustomScannedRomRoomAndDirectTransferDiscovery(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "rom_host", "Rom-Host-A1", "ignored")
	guest := s.register(t, ts, "rom_guest", "Rom-Guest-B2", "ignored")

	// Unknown-to-server serial is accepted when the host supplies a scanned,
	// safe single-file ROM name. No bytes or download URL enter the server.
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "自备ROM验收房", "game_serial": "SLPS-01110", "rom_file": "SLPS-01110.chd", "rom_title": "Doko Demo Issyo",
		"max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "ignored",
	})
	if status != 201 || st.Room == nil {
		t.Fatalf("create custom rom room: %d %s", status, raw)
	}
	if st.Room.GameSerial != "SLPS-01110" || st.Room.RomFile != "SLPS-01110.chd" || st.Room.GameName != "Doko Demo Issyo" || st.Room.TransferPort != 0 {
		t.Fatalf("custom rom summary: %+v", st.Room.RoomSummary)
	}
	code := st.Room.Code
	status, _, raw = s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "bad", "game_serial": "SLPS-01110", "rom_file": "..\\secret.chd", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "x",
	})
	if status != 400 {
		t.Fatalf("traversal rom file must be rejected: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, guest, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "spectate": false})
	if status != 200 || st.Room == nil || st.Room.GameSerial != "SLPS-01110" || st.Room.RomFile != "SLPS-01110.chd" {
		t.Fatalf("guest sees host-selected rom: %d %s", status, raw)
	}
	status, _, raw = s.call(t, ts, guest, "POST", "/api/v1/rooms/"+code+"/host-endpoint", map[string]any{"host_address": "10.126.0.9", "transfer_port": 18765})
	expectError(t, status, raw, 403, "HOST_ONLY")
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/host-endpoint", map[string]any{"host_address": "10.126.0.9", "transfer_port": 18765})
	if status != 200 || st.Room == nil || st.Room.HostAddress != "10.126.0.9" || st.Room.TransferPort != 18765 {
		t.Fatalf("publish direct endpoint: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.9"})
	if status != 200 || st.Room == nil || st.Room.Launch == nil || st.Room.Launch.GameFile != "SLPS-01110.chd" || st.Room.TransferPort != 18765 {
		t.Fatalf("custom launch ticket: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, guest, "GET", "/api/v1/lobby", nil)
	if status != 200 || st.Room == nil || st.Room.Launch == nil || st.Room.Launch.GameFile != "SLPS-01110.chd" || st.Room.Launch.NetplayRole != 1 {
		t.Fatalf("guest launch ticket: %d %s", status, raw)
	}
}

type apiEnvelope struct {
	OK   bool            `json:"ok"`
	Data json.RawMessage `json:"data"`
}

type errorResp struct {
	Error struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func newTestServer(t *testing.T) (*Server, *httptest.Server) {
	t.Helper()
	dir := t.TempDir()
	cfg := Config{Listen: "127.0.0.1:0", DataDir: dir, DBPath: filepath.Join(dir, "lianji.db"), MaxRelayRooms: 8}
	s, err := NewServer(cfg)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	go s.hub.Run(ctx)
	ts := httptest.NewServer(s.middleware(s.mux))
	t.Cleanup(func() { cancel(); ts.Close(); s.Close() })
	return s, ts
}

func (s *Server) rawCall(t *testing.T, ts *httptest.Server, method, path, token string, body any) (int, []byte) {
	t.Helper()
	var rd io.Reader
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			t.Fatal(err)
		}
		rd = bytes.NewReader(b)
	}
	req, err := http.NewRequest(method, ts.URL+path, rd)
	if err != nil {
		t.Fatal(err)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := ts.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	out, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, out
}

func (s *Server) register(t *testing.T, ts *httptest.Server, username, password, nickname string) *testClient {
	t.Helper()
	status, body := s.rawCall(t, ts, "POST", "/api/v1/auth/register", "", map[string]any{"username": username, "password": password, "nickname": nickname})
	if status != 201 {
		t.Fatalf("register %s status=%d body=%s", username, status, body)
	}
	var out struct {
		Token string `json:"token"`
		User  User   `json:"user"`
	}
	if err := json.Unmarshal(body, &out); err != nil {
		t.Fatal(err)
	}
	return &testClient{t: t, base: ts.URL, token: out.Token, user: out.User, http: ts.Client()}
}

func decodeState(t *testing.T, body []byte) LobbyState {
	t.Helper()
	var st LobbyState
	if err := json.Unmarshal(body, &st); err != nil {
		t.Fatalf("decode state: %v body=%s", err, body)
	}
	return st
}

func expectError(t *testing.T, status int, body []byte, wantStatus int, wantCode string) {
	t.Helper()
	if status != wantStatus {
		t.Fatalf("status=%d want=%d body=%s", status, wantStatus, body)
	}
	var er errorResp
	if err := json.Unmarshal(body, &er); err != nil {
		t.Fatalf("decode error: %v body=%s", err, body)
	}
	if er.Error.Code != wantCode {
		t.Fatalf("error code=%q want=%q body=%s", er.Error.Code, wantCode, body)
	}
}

func (s *Server) call(t *testing.T, ts *httptest.Server, c *testClient, method, path string, body any) (int, LobbyState, []byte) {
	t.Helper()
	token := ""
	if c != nil {
		token = c.token
	}
	status, raw := s.rawCall(t, ts, method, path, token, body)
	var st LobbyState
	if status >= 200 && status < 300 && len(raw) > 0 && strings.Contains(string(raw), `"online"`) {
		st = decodeState(t, raw)
	}
	return status, st, raw
}

func TestAuthAndSecurityBasics(t *testing.T) {
	s, ts := newTestServer(t)
	status, raw := s.rawCall(t, ts, "GET", "/healthz", "", nil)
	if status != 200 || !strings.Contains(string(raw), `"status":"ok"`) || !strings.Contains(string(raw), `"version":"0.8.0"`) {
		t.Fatalf("health: %d %s", status, raw)
	}
	status, raw = s.rawCall(t, ts, "GET", "/api/v1/lobby", "", nil)
	expectError(t, status, raw, 401, "UNAUTHENTICATED")
	status, raw = s.rawCall(t, ts, "GET", "/api/v1/lobby", "deadbeef", nil)
	expectError(t, status, raw, 401, "UNAUTHENTICATED")
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/register", "", map[string]any{"username": "ab", "password": "12345678"})
	expectError(t, status, raw, 400, "BAD_USERNAME")
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/register", "", map[string]any{"username": "validuser", "password": "short"})
	expectError(t, status, raw, 400, "BAD_PASSWORD")
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/register", "", map[string]any{"username": "alice", "password": "correct horse", "nickname": "爱丽丝"})
	if status != 201 || !strings.Contains(string(raw), `"user"`) || strings.Contains(string(raw), "correct horse") {
		t.Fatalf("register response unexpected: %d %s", status, raw)
	}
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/register", "", map[string]any{"username": "ALICE", "password": "another pass"})
	expectError(t, status, raw, 409, "USERNAME_TAKEN")
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/login", "", map[string]any{"username": "alice", "password": "wrong pass"})
	expectError(t, status, raw, 401, "BAD_CREDENTIALS")
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/login", "", map[string]any{"username": "ALICE", "password": "correct horse"})
	if status != 200 {
		t.Fatalf("login: %d %s", status, raw)
	}
	var out struct {
		Token string `json:"token"`
		User  User   `json:"user"`
	}
	_ = json.Unmarshal(raw, &out)
	// v0.4: even if an old client sends nickname, the ASCII ID is the display name.
	if len(out.Token) != 64 || out.User.Username != "alice" || out.User.Nickname != "alice" {
		t.Fatalf("bad login payload: %+v", out)
	}
	status, raw = s.rawCall(t, ts, "GET", "/api/v1/auth/me", out.Token, nil)
	if status != 200 || !strings.Contains(string(raw), `"alice"`) {
		t.Fatalf("me: %d %s", status, raw)
	}
	status, raw = s.rawCall(t, ts, "POST", "/api/v1/auth/logout", out.Token, nil)
	if status != 204 {
		t.Fatalf("logout: %d %s", status, raw)
	}
	status, raw = s.rawCall(t, ts, "GET", "/api/v1/auth/me", out.Token, nil)
	expectError(t, status, raw, 401, "UNAUTHENTICATED")
}

func TestRoomLifecycleTwoPlayerAndSpectator(t *testing.T) {
	s, ts := newTestServer(t)
	alice := s.register(t, ts, "alice", "password-A1", "Alice")
	bob := s.register(t, ts, "bob", "password-B2", "Bob")
	carol := s.register(t, ts, "carol", "password-C3", "Carol")
	dave := s.register(t, ts, "dave", "password-D4", "Dave")

	// Create with defaults filled by explicit payload.
	status, st, raw := s.call(t, ts, alice, "POST", "/api/v1/rooms", map[string]any{
		"name": "周末怀旧局", "game_serial": "SLES-00095", "max_players": 2, "input_delay": 1, "mode": "relay", "password": "wasd", "game_name": "Alice1P",
	})
	if status != 201 {
		t.Fatalf("create: %d %s", status, raw)
	}
	if st.Room == nil || len(st.Rooms) != 1 || st.Room.State != "waiting" || st.Room.Code == "" {
		t.Fatalf("bad room state: %+v", st)
	}
	code := st.Room.Code
	if st.Room.HostName != "alice" || st.Room.MaxPlayers != 2 || st.Room.InputDelay != 1 || st.Room.Mode != "relay" || !st.Room.HasPassword {
		t.Fatalf("bad summary: %+v", st.Room.RoomSummary)
	}
	// Second room by same user refused.
	status, _, raw = s.call(t, ts, alice, "POST", "/api/v1/rooms", map[string]any{"name": "第二个", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "x", "game_name": "Alice"})
	expectError(t, status, raw, 409, "ALREADY_IN_ROOM")
	// Invalid inputs.
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms", map[string]any{"name": "x", "max_players": 3, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "Bob"})
	expectError(t, status, raw, 400, "BAD_MAX_PLAYERS")
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms", map[string]any{"name": "x", "game_serial": "SLUS-00000", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "Bob"})
	expectError(t, status, raw, 400, "UNSUPPORTED_GAME")

	// Bob fails wrong password then joins correctly.
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "nope", "game_name": "Bob2P"})
	expectError(t, status, raw, 403, "BAD_ROOM_PASSWORD")
	status, st, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+strings.ToLower(code)+"/join", map[string]any{"password": "wasd", "game_name": "Bob2P"})
	if status != 200 || st.Room == nil || len(st.Room.Members) != 2 {
		t.Fatalf("bob join: %d %s", status, raw)
	}
	var bobMember MemberView
	for _, m := range st.Room.Members {
		if m.UserID == bob.user.ID {
			bobMember = m
		}
	}
	if bobMember.Slot != 2 || bobMember.Role != "player" || bobMember.Ready {
		t.Fatalf("bob member: %+v", bobMember)
	}
	// Room is full for players; Carol can still spectate.
	status, _, raw = s.call(t, ts, carol, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "Carol3P"})
	expectError(t, status, raw, 409, "ROOM_FULL")
	status, st, raw = s.call(t, ts, carol, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "CarolView", "spectate": true})
	if status != 200 || st.Room == nil || st.Room.Players != 2 || st.Room.Spectators != 1 {
		t.Fatalf("carol spectate: %d %s", status, raw)
	}
	// Non-host cannot start, non-member cannot chat. Ready flags are advisory:
	// the host start while Bob is not ready is covered by a dedicated test.
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.66.0.11"})
	expectError(t, status, raw, 403, "HOST_ONLY")
	status, _, raw = s.call(t, ts, dave, "POST", "/api/v1/rooms/"+code+"/chat", map[string]any{"text": "intrude"})
	expectError(t, status, raw, 403, "NOT_IN_ROOM")
	// Bob ready; host cannot toggle ready (already ready); spectator cannot ready.
	status, _, raw = s.call(t, ts, alice, "POST", "/api/v1/rooms/"+code+"/ready", map[string]any{"ready": false})
	expectError(t, status, raw, 400, "HOST_ALWAYS_READY")
	status, _, raw = s.call(t, ts, carol, "POST", "/api/v1/rooms/"+code+"/ready", map[string]any{"ready": true})
	expectError(t, status, raw, 400, "SPECTATOR_NOT_READY")
	status, st, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/ready", map[string]any{"ready": true})
	if status != 200 {
		t.Fatalf("bob ready: %d %s", status, raw)
	}
	// Chat: room and hall; immediate second message hits anti-spam.
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/chat", map[string]any{"text": "bob 已准备"})
	if status != 200 {
		t.Fatalf("room chat: %d %s", status, raw)
	}
	status, _, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/chat", map[string]any{"text": "spam"})
	expectError(t, status, raw, 429, "CHAT_TOO_FAST")
	status, _, raw = s.call(t, ts, alice, "POST", "/api/v1/chat", map[string]any{"text": "大厅测试消息"})
	if status != 200 {
		t.Fatalf("hall chat: %d %s", status, raw)
	}
	// Host starts with virtual IP placeholder.
	status, st, raw = s.call(t, ts, alice, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.66.0.11"})
	if status != 200 || st.Room == nil || st.Room.State != "playing" {
		t.Fatalf("start: %d %s", status, raw)
	}
	if st.Room.Launch == nil || st.Room.Launch.NetplayRole != 0 || st.Room.Launch.PlayerName != "alice" || st.Room.Launch.Address != "10.66.0.11" || st.Room.Launch.Password != "wasd" || st.Room.Launch.Delay != 1 || st.Room.Launch.MaxPlayers != 2 || st.Room.Launch.GameFile != "SLES-00095.chd" {
		t.Fatalf("host launch: %+v", st.Room.Launch)
	}
	// Bob's personalized state carries guest launch info.
	status, st, raw = s.call(t, ts, bob, "GET", "/api/v1/lobby", nil)
	if status != 200 || st.Room == nil || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 1 || st.Room.Launch.PlayerName != "bob" || st.Room.Launch.Address != "10.66.0.11" {
		t.Fatalf("bob launch: %d %s", status, raw)
	}
	if st.Online < 4 {
		t.Fatalf("online count expected >=4 got %d", st.Online)
	}
	if len(st.HallChat) != 1 || st.HallChat[0].Text != "大厅测试消息" {
		t.Fatalf("hall chat missing: %+v", st.HallChat)
	}
	// Carol spectator launch role 99.
	status, st, _ = s.call(t, ts, carol, "GET", "/api/v1/lobby", nil)
	if st.Room == nil || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 99 {
		t.Fatalf("spectator launch: %+v", st.Room)
	}
	// v0.3: started rooms stay open; a full 2p room still rejects another player.
	status, _, raw = s.call(t, ts, dave, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "Dave"})
	expectError(t, status, raw, 409, "ROOM_FULL")
	// Guest leaves, room persists for host; host leaves, room closes.
	status, st, raw = s.call(t, ts, bob, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 || st.Room != nil {
		t.Fatalf("bob leave: %d %s", status, raw)
	}
	status, st, _ = s.call(t, ts, alice, "GET", "/api/v1/lobby", nil)
	if st.Room == nil || len(st.Room.Members) != 2 {
		t.Fatalf("room after bob leave: %+v", st.Room)
	}
	status, st, raw = s.call(t, ts, alice, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 || st.Room != nil || len(st.Rooms) != 0 {
		t.Fatalf("host leave close: %d %s", status, raw)
	}
	status, st, _ = s.call(t, ts, carol, "GET", "/api/v1/lobby", nil)
	if st.Room != nil {
		t.Fatalf("carol should have been removed with closed room: %+v", st.Room)
	}
}

func TestFourPlayerLaunchRoles(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "host4", "password-H1", "Host4")
	p2 := s.register(t, ts, "guest4b", "password-G2", "GuestB")
	p3 := s.register(t, ts, "guest4c", "password-G3", "GuestC")
	p4 := s.register(t, ts, "guest4d", "password-G4", "GuestD")
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{"name": "4P房", "game_serial": "SLES-00095", "max_players": 4, "input_delay": 2, "mode": "p2p", "password": "wasd", "game_name": "Host4"})
	if status != 201 {
		t.Fatalf("create 4p: %d %s", status, raw)
	}
	code := st.Room.Code
	guests := []*testClient{p2, p3, p4}
	for i, g := range guests {
		status, st, raw = s.call(t, ts, g, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": fmt.Sprintf("Guest%d", i+2)})
		if status != 200 {
			t.Fatalf("join %d: %d %s", i, status, raw)
		}
		status, st, raw = s.call(t, ts, g, "POST", "/api/v1/rooms/"+code+"/ready", map[string]any{"ready": true})
		if status != 200 {
			t.Fatalf("ready %d: %d %s", i, status, raw)
		}
	}
	if st.Room.Players != 4 || st.Room.MaxPlayers != 4 {
		t.Fatalf("expected 4 players: %+v", st.Room)
	}
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.10.9.5"})
	if status != 200 || st.Room.Launch.NetplayRole != 0 || st.Room.Launch.MaxPlayers != 4 || st.Room.Launch.Delay != 2 {
		t.Fatalf("start4: %d %s", status, raw)
	}
	for i, g := range guests {
		_, st, _ = s.call(t, ts, g, "GET", "/api/v1/lobby", nil)
		if st.Room == nil || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 3 || st.Room.Launch.MaxPlayers != 4 {
			t.Fatalf("guest %d launch: %+v", i, st.Room)
		}
	}
}

func TestWebSocketPushAndAuth(t *testing.T) {
	s, ts := newTestServer(t)
	u := s.register(t, ts, "wsuser", "password-W1", "WsUser")
	// Unauthenticated upgrade is ordinary HTTP 401.
	_, resp, err := websocket.DefaultDialer.Dial(strings.Replace(ts.URL, "http://", "ws://", 1)+"/api/v1/ws", nil)
	if err == nil || resp == nil || resp.StatusCode != 401 {
		t.Fatalf("expected 401 ws, err=%v resp=%v", err, resp)
	}
	url := strings.Replace(ts.URL, "http://", "ws://", 1) + "/api/v1/ws?token=" + u.token
	conn, _, err := websocket.DefaultDialer.Dial(url, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	_ = conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	_, msg, err := conn.ReadMessage()
	if err != nil {
		t.Fatalf("ws read initial: %v", err)
	}
	st := decodeState(t, msg)
	if st.Type != "state" || st.Version != "0.8.0" || st.Online < 1 {
		t.Fatalf("ws initial state: %+v", st)
	}
	// Trigger a change over REST; hub should push a fresh state to the socket.
	status, raw := s.rawCall(t, ts, "POST", "/api/v1/chat", u.token, map[string]any{"text": "推送测试"})
	if status != 200 {
		t.Fatalf("chat: %d %s", status, raw)
	}
	_ = conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	got := false
	for i := 0; i < 6; i++ {
		_, msg, err = conn.ReadMessage()
		if err != nil {
			t.Fatalf("ws read: %v", err)
		}
		st = decodeState(t, msg)
		if len(st.HallChat) == 1 && st.HallChat[0].Text == "推送测试" {
			got = true
			break
		}
	}
	if !got {
		t.Fatalf("websocket never pushed chat state")
	}
}

func TestSoloStartAndMidGameDropIn(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "solohost", "SoloPass-H1", "SoloHost")
	friend := s.register(t, ts, "latefriend", "LatePass-F2", "LateFriend")
	watcher := s.register(t, ts, "lateviewer", "ViewPass-W3", "LateViewer")
	replacement := s.register(t, ts, "latefill", "FillPass-R4", "LateFill")

	// Host creates a 2p room alone. Start is allowed without any second player.
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "solo-vs-cpu", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "SoloCPU",
	})
	if status != 201 || st.Room == nil || st.Room.Players != 1 || st.Room.State != "waiting" {
		t.Fatalf("solo create: %d %s", status, raw)
	}
	code := st.Room.Code
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.2"})
	if status != 200 || st.Room == nil || st.Room.State != "playing" || st.Room.Players != 1 {
		t.Fatalf("solo start: %d %s", status, raw)
	}
	if st.Room.Launch == nil || st.Room.Launch.NetplayRole != 0 || st.Room.Launch.Address != "10.126.0.2" || st.Room.Launch.MaxPlayers != 2 {
		t.Fatalf("solo host launch: %+v", st.Room.Launch)
	}
	// Room remains listed and visible as playing.
	status, st, raw = s.call(t, ts, friend, "GET", "/api/v1/lobby", nil)
	if status != 200 || len(st.Rooms) != 1 || st.Rooms[0].State != "playing" || st.Rooms[0].Players != 1 {
		t.Fatalf("friend lobby view: %d %s", status, raw)
	}
	// Wrong room password is still rejected after start.
	status, _, raw = s.call(t, ts, friend, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wrong", "game_name": "LateGuy"})
	expectError(t, status, raw, 403, "BAD_ROOM_PASSWORD")
	// Friend takes the free P2 slot while host is already playing.
	status, st, raw = s.call(t, ts, friend, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "LateGuy"})
	if status != 200 || st.Room == nil || st.Room.State != "playing" || st.Room.Players != 2 {
		t.Fatalf("midgame join: %d %s", status, raw)
	}
	var me MemberView
	for _, m := range st.Room.Members {
		if m.UserID == friend.user.ID {
			me = m
		}
	}
	if me.Role != "player" || me.Slot != 2 || !me.Ready {
		t.Fatalf("late player member: %+v", me)
	}
	if st.Room.Launch == nil || st.Room.Launch.NetplayRole != 1 || st.Room.Launch.Address != "10.126.0.2" || st.Room.Launch.MaxPlayers != 2 || st.Room.Launch.PlayerName != "latefriend" {
		t.Fatalf("late player launch: %+v", st.Room.Launch)
	}
	// Host sees the mid-game joiner; starting again is refused.
	status, st, raw = s.call(t, ts, host, "GET", "/api/v1/lobby", nil)
	if status != 200 || st.Room.Players != 2 || len(st.Room.Members) != 2 {
		t.Fatalf("host sees late join: %d %s", status, raw)
	}
	status, _, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.2"})
	expectError(t, status, raw, 409, "ROOM_LOCKED")
	// A third player cannot enter because 2p room is full; spectator still can.
	status, _, raw = s.call(t, ts, watcher, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "Watcher"})
	expectError(t, status, raw, 409, "ROOM_FULL")
	status, st, raw = s.call(t, ts, watcher, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "WatcherView", "spectate": true})
	if status != 200 || st.Room == nil || st.Room.Players != 2 || st.Room.Spectators != 1 || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 99 || st.Room.Launch.Address != "10.126.0.2" {
		t.Fatalf("midgame spectator: %d %s", status, raw)
	}
	// If the late friend leaves, another player may drop into the freed slot.
	status, _, raw = s.call(t, ts, friend, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 {
		t.Fatalf("late friend leave: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, replacement, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "Replacement"})
	if status != 200 || st.Room == nil || st.Room.Players != 2 || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 1 || st.Room.Launch.PlayerName != "latefill" {
		t.Fatalf("slot refill: %d %s", status, raw)
	}
	// Host leaving still dissolves the playing room.
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 || st.Room != nil || len(st.Rooms) != 0 {
		t.Fatalf("host closes playing room: %d %s", status, raw)
	}
}

func TestFourPlayerSoloStartAndLateRoles(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "solo4host", "Solo4Pass-H1", "Solo4Host")
	guests := []*testClient{
		s.register(t, ts, "dropin4b", "Drop4Pass-B2", "Drop4B"),
		s.register(t, ts, "dropin4c", "Drop4Pass-C3", "Drop4C"),
		s.register(t, ts, "dropin4d", "Drop4Pass-D4", "Drop4D"),
	}
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "solo4-vs-cpu", "max_players": 4, "input_delay": 2, "mode": "p2p", "password": "wasd", "game_name": "Solo4",
	})
	if status != 201 {
		t.Fatalf("create 4p: %d %s", status, raw)
	}
	code := st.Room.Code
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.9"})
	if status != 200 || st.Room.State != "playing" || st.Room.Players != 1 {
		t.Fatalf("solo4 start: %d %s", status, raw)
	}
	for i, g := range guests {
		status, st, raw = s.call(t, ts, g, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": fmt.Sprintf("Drop%d", i+2)})
		if status != 200 || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 3 || st.Room.Launch.MaxPlayers != 4 || st.Room.Launch.Address != "10.126.0.9" || st.Room.Launch.Delay != 2 {
			t.Fatalf("drop-in %d: %d %s", i, status, raw)
		}
	}
	if st.Room.Players != 4 {
		t.Fatalf("expected full 4p room, got %d", st.Room.Players)
	}
	extra := s.register(t, ts, "dropin4e", "Drop4Pass-E5", "Drop4E")
	status, _, raw = s.call(t, ts, extra, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "DropE"})
	expectError(t, status, raw, 409, "ROOM_FULL")
}

func TestHostCanStartWhileJoinedPlayerNotReady(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "impatient", "ImpPass-H1", "Impatient")
	guest := s.register(t, ts, "stilljoining", "JoinPass-G2", "StillJoining")
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "start-before-ready", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "Host",
	})
	if status != 201 {
		t.Fatalf("create: %d %s", status, raw)
	}
	code := st.Room.Code
	status, st, raw = s.call(t, ts, guest, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd", "game_name": "Guest"})
	if status != 200 || st.Room.Players != 2 {
		t.Fatalf("guest join: %d %s", status, raw)
	}
	// Guest has not pressed Ready. Host still decides to start; both get tickets.
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.2"})
	if status != 200 || st.Room.State != "playing" || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 0 {
		t.Fatalf("host early start: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, guest, "GET", "/api/v1/lobby", nil)
	if status != 200 || st.Room.State != "playing" || st.Room.Launch == nil || st.Room.Launch.NetplayRole != 1 || st.Room.Launch.Address != "10.126.0.2" {
		t.Fatalf("guest unready ticket: %d %s", status, raw)
	}
}

func TestCleanupRemovesPlayingRoomAfterHostDisappears(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "gonehost", "GonePass-H1", "GoneHost")
	status, st, raw := s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "zombie-playing-room", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "Gone",
	})
	if status != 201 {
		t.Fatalf("create: %d %s", status, raw)
	}
	code := st.Room.Code
	status, _, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.2"})
	if status != 200 {
		t.Fatalf("solo start: %d %s", status, raw)
	}
	// Simulate the host launcher disappearing without sending /leave.
	s.hub.mu.Lock()
	delete(s.hub.seen, host.user.ID)
	s.hub.mu.Unlock()
	s.lobby.Cleanup()
	status, st, raw = s.call(t, ts, host, "GET", "/api/v1/lobby", nil)
	if status != 200 || st.Room != nil || len(st.Rooms) != 0 {
		t.Fatalf("stale playing room survived cleanup: %d %s", status, raw)
	}
}

func TestCaptainTsubasaNewGameCatalogAndLaunch(t *testing.T) {
	s, ts := newTestServer(t)
	host := s.register(t, ts, "tsubasa_host", "Tsubasa-Host1", "ignored")
	guest := s.register(t, ts, "tsubasa_guest", "Tsubasa-Guest2", "ignored")

	status, st, raw := s.call(t, ts, host, "GET", "/api/v1/lobby", nil)
	if status != 200 || len(st.Games) != 2 || st.Games[0].Serial != "SLES-00095" || st.Games[1].Serial != "SLPS-00310" || st.Games[1].File != "SLPS-00310.chd" {
		t.Fatalf("games catalog: %d %s", status, raw)
	}
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms", map[string]any{
		"name": "足球小将新游戏", "game_serial": "SLPS-00310", "max_players": 2, "input_delay": 2, "mode": "p2p", "password": "wasd", "game_name": "legacy-ignored",
	})
	if status != 201 || st.Room == nil || st.Room.GameSerial != "SLPS-00310" || !strings.Contains(st.Room.GameName, "Captain Tsubasa J") || st.Room.HostName != "tsubasa_host" {
		t.Fatalf("create new game room: %d %s", status, raw)
	}
	code := st.Room.Code
	status, st, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/start", map[string]any{"host_address": "10.126.0.2"})
	if status != 200 || st.Room == nil || st.Room.Launch == nil {
		t.Fatalf("start new game: %d %s", status, raw)
	}
	if st.Room.Launch.GameSerial != "SLPS-00310" || st.Room.Launch.GameFile != "SLPS-00310.chd" || st.Room.Launch.NetplayRole != 0 || st.Room.Launch.PlayerName != "tsubasa_host" || st.Room.Launch.Delay != 2 {
		t.Fatalf("host new game ticket: %+v", st.Room.Launch)
	}
	status, st, raw = s.call(t, ts, guest, "POST", "/api/v1/rooms/"+code+"/join", map[string]any{"password": "wasd"})
	if status != 200 || st.Room == nil || st.Room.Launch == nil {
		t.Fatalf("guest midgame join new game: %d %s", status, raw)
	}
	if st.Room.Launch.GameSerial != "SLPS-00310" || st.Room.Launch.GameFile != "SLPS-00310.chd" || st.Room.Launch.NetplayRole != 1 || st.Room.Launch.PlayerName != "tsubasa_guest" || st.Room.Launch.Address != "10.126.0.2" {
		t.Fatalf("guest new game ticket: %+v", st.Room.Launch)
	}
	status, _, raw = s.call(t, ts, host, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 {
		t.Fatalf("cleanup new game room: %d %s", status, raw)
	}
}

func TestRelayRoomCapacityLimit(t *testing.T) {
	s, ts := newTestServer(t)
	s.lobby.maxRelayRooms = 1
	host1 := s.register(t, ts, "relayhost1", "RelayPass-A1", "RelayHost1")
	host2 := s.register(t, ts, "relayhost2", "RelayPass-B2", "RelayHost2")

	// A P2P room does not consume the explicit relay reservation.
	status, st, raw := s.call(t, ts, host2, "POST", "/api/v1/rooms", map[string]any{
		"name": "p2p-room", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "P2P",
	})
	if status != 201 {
		t.Fatalf("p2p create: %d %s", status, raw)
	}
	p2pCode := st.Room.Code
	status, _, raw = s.call(t, ts, host2, "POST", "/api/v1/rooms/"+p2pCode+"/leave", map[string]any{})
	if status != 200 {
		t.Fatalf("p2p leave: %d %s", status, raw)
	}

	status, st, raw = s.call(t, ts, host1, "POST", "/api/v1/rooms", map[string]any{
		"name": "relay-room-1", "max_players": 2, "input_delay": 1, "mode": "relay", "password": "wasd", "game_name": "Relay1",
	})
	if status != 201 {
		t.Fatalf("first relay room: %d %s", status, raw)
	}
	code := st.Room.Code
	status, _, raw = s.call(t, ts, host2, "POST", "/api/v1/rooms", map[string]any{
		"name": "relay-room-2", "max_players": 2, "input_delay": 1, "mode": "relay", "password": "wasd", "game_name": "Relay2",
	})
	expectError(t, status, raw, 503, "RELAY_CAPACITY_FULL")

	// Direct mode remains available while relay reservation is full.
	status, st, raw = s.call(t, ts, host2, "POST", "/api/v1/rooms", map[string]any{
		"name": "direct-while-relay-full", "max_players": 2, "input_delay": 1, "mode": "p2p", "password": "wasd", "game_name": "P2P2",
	})
	if status != 201 {
		t.Fatalf("p2p while relay full: %d %s", status, raw)
	}
	status, _, raw = s.call(t, ts, host2, "POST", "/api/v1/rooms/"+st.Room.Code+"/leave", map[string]any{})
	if status != 200 {
		t.Fatalf("p2p2 leave: %d %s", status, raw)
	}

	// Releasing the relay room frees its slot.
	status, _, raw = s.call(t, ts, host1, "POST", "/api/v1/rooms/"+code+"/leave", map[string]any{})
	if status != 200 {
		t.Fatalf("relay leave: %d %s", status, raw)
	}
	status, _, raw = s.call(t, ts, host2, "POST", "/api/v1/rooms", map[string]any{
		"name": "relay-room-2-retry", "max_players": 2, "input_delay": 1, "mode": "relay", "password": "wasd", "game_name": "Relay2",
	})
	if status != 201 {
		t.Fatalf("relay after release: %d %s", status, raw)
	}
}

func TestDownloadAssetsManifestAndRanges(t *testing.T) {
	s, ts := newTestServer(t)
	dir := t.TempDir()
	s.cfg.DownloadDir = dir
	if err := os.MkdirAll(filepath.Join(dir, "roms"), 0o755); err != nil {
		t.Fatal(err)
	}
	manifest := `{"version":1,"client":{"version":"0.6.0"},"games":[]}`
	if err := os.WriteFile(filepath.Join(dir, "manifest.json"), []byte(manifest), 0o644); err != nil {
		t.Fatal(err)
	}
	payload := []byte("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ")
	if err := os.WriteFile(filepath.Join(dir, "roms", "SLPS-00310.chd"), payload, 0o644); err != nil {
		t.Fatal(err)
	}
	status, raw := s.rawCall(t, ts, "GET", "/downloads/manifest.json", "", nil)
	if status != 200 || string(raw) != manifest {
		t.Fatalf("manifest: %d %q", status, raw)
	}
	req, _ := http.NewRequest("GET", ts.URL+"/downloads/roms/SLPS-00310.chd", nil)
	req.Header.Set("Range", "bytes=10-19")
	resp, err := ts.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	part, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	if resp.StatusCode != http.StatusPartialContent || string(part) != "ABCDEFGHIJ" || resp.Header.Get("Accept-Ranges") != "bytes" {
		t.Fatalf("range: status=%d body=%q accept-ranges=%q", resp.StatusCode, part, resp.Header.Get("Accept-Ranges"))
	}
	status, _ = s.rawCall(t, ts, "GET", "/downloads/roms/", "", nil)
	if status != 404 {
		t.Fatalf("directory listing must be hidden, got %d", status)
	}
	status, _ = s.rawCall(t, ts, "GET", "/downloads/roms/..%2Fmanifest.json", "", nil)
	if status == 200 {
		t.Fatalf("encoded traversal must not succeed")
	}
}
