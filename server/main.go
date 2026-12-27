package main

import (
	"context"
	"encoding/json"
	"errors"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
)

const Version = "0.9.3"

type Config struct {
	Listen        string
	DataDir       string
	DBPath        string
	DownloadDir   string
	MaxRelayRooms int
}

func loadConfig() Config {
	wd, _ := os.Getwd()
	cfg := Config{
		Listen:        envOr("LIANJI_LISTEN", "127.0.0.1:18080"),
		DataDir:       envOr("LIANJI_DATA_DIR", filepath.Join(wd, "data")),
		DownloadDir:   envOr("LIANJI_DOWNLOAD_DIR", filepath.Join(wd, "downloads")),
		MaxRelayRooms: envInt("LIANJI_MAX_RELAY_ROOMS", 8),
	}
	cfg.DBPath = envOr("LIANJI_DB_PATH", filepath.Join(cfg.DataDir, "lianji.db"))
	return cfg
}

func envOr(k, d string) string {
	if v := strings.TrimSpace(os.Getenv(k)); v != "" {
		return v
	}
	return d
}

func envInt(k string, d int) int {
	if v := strings.TrimSpace(os.Getenv(k)); v != "" {
		if n, err := strconv.Atoi(v); err == nil {
			return n
		}
	}
	return d
}

type Server struct {
	cfg   Config
	store *Store
	lobby *Lobby
	hub   *Hub
	mux   *http.ServeMux
	limit *rateLimiter
}

func NewServer(cfg Config) (*Server, error) {
	store, err := openStore(cfg.DBPath)
	if err != nil {
		return nil, err
	}
	hub := newHub()
	lobby := newLobby(store)
	lobby.maxRelayRooms = cfg.MaxRelayRooms
	lobby.hub = hub
	hub.lobby = lobby
	s := &Server{cfg: cfg, store: store, lobby: lobby, hub: hub, mux: http.NewServeMux(), limit: newRateLimiter()}
	s.routes()
	return s, nil
}

func (s *Server) Close() error { return s.store.Close() }

func (s *Server) routes() {
	m := s.mux
	m.HandleFunc("GET /healthz", s.handleHealth)
	m.HandleFunc("GET /api/v1/meta", s.handleMeta)
	m.HandleFunc("GET /downloads/", s.handleDownload)
	m.HandleFunc("POST /api/v1/auth/register", s.handleRegister)
	m.HandleFunc("POST /api/v1/auth/login", s.handleLogin)
	m.Handle("GET /api/v1/auth/me", s.auth(s.handleMe))
	m.Handle("POST /api/v1/auth/logout", s.auth(s.handleLogout))
	m.Handle("GET /api/v1/lobby", s.auth(s.handleLobby))
	m.HandleFunc("GET /api/v1/ws", s.handleWS)
	m.Handle("POST /api/v1/chat", s.auth(s.handleHallChat))
	m.Handle("POST /api/v1/rooms", s.auth(s.handleCreateRoom))
	m.Handle("POST /api/v1/rooms/{code}/join", s.auth(s.handleJoinRoom))
	m.Handle("POST /api/v1/rooms/{code}/leave", s.auth(s.handleLeaveRoom))
	m.Handle("POST /api/v1/rooms/{code}/ready", s.auth(s.handleReady))
	m.Handle("POST /api/v1/rooms/{code}/chat", s.auth(s.handleRoomChat))
	m.Handle("POST /api/v1/rooms/{code}/start", s.auth(s.handleStart))
	m.Handle("POST /api/v1/rooms/{code}/host-endpoint", s.auth(s.handleHostEndpoint))
}

// ---------- small in-memory rate limiter ----------

type rateLimiter struct {
	mu   sync.Mutex
	hits map[string][]time.Time
}

func newRateLimiter() *rateLimiter { return &rateLimiter{hits: make(map[string][]time.Time)} }

func (rl *rateLimiter) allow(key string, max int, window time.Duration) bool {
	rl.mu.Lock()
	defer rl.mu.Unlock()
	now := time.Now()
	cut := now.Add(-window)
	src := rl.hits[key]
	out := src[:0]
	for _, t := range src {
		if t.After(cut) {
			out = append(out, t)
		}
	}
	if len(out) >= max {
		rl.hits[key] = out
		return false
	}
	out = append(out, now)
	rl.hits[key] = out
	// Opportunistic sweep to bound memory.
	if len(rl.hits) > 4096 {
		for k, v := range rl.hits {
			if len(v) == 0 || v[len(v)-1].Before(cut) {
				delete(rl.hits, k)
			}
		}
	}
	return true
}

func isLoopback(host string) bool {
	if host == "localhost" || host == "::1" || host == "127.0.0.1" {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

func clientIP(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		host = r.RemoteAddr
	}
	if isLoopback(host) {
		if xff := r.Header.Get("X-Forwarded-For"); xff != "" {
			first := strings.TrimSpace(strings.Split(xff, ",")[0])
			if first != "" {
				return first
			}
		}
		if rip := strings.TrimSpace(r.Header.Get("X-Real-IP")); rip != "" {
			return rip
		}
	}
	return host
}

// ---------- helpers ----------

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	if v != nil {
		_ = json.NewEncoder(w).Encode(v)
	}
}

type errorBody struct {
	Error struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func writeErr(w http.ResponseWriter, e *APIError) {
	var b errorBody
	b.Error.Code = e.Code
	b.Error.Message = e.Message
	writeJSON(w, e.Status, b)
}

func internalErr(w http.ResponseWriter, err error) {
	log.Printf("internal error: %v", err)
	writeErr(w, apiErr(500, "INTERNAL", "服务器内部错误"))
}

func decodeJSON(w http.ResponseWriter, r *http.Request, dst any) *APIError {
	r.Body = http.MaxBytesReader(w, r.Body, 16*1024)
	dec := json.NewDecoder(r.Body)
	dec.DisallowUnknownFields()
	if err := dec.Decode(dst); err != nil {
		if strings.Contains(err.Error(), "request body too large") {
			return apiErr(413, "BODY_TOO_LARGE", "请求体过大")
		}
		return apiErr(400, "BAD_JSON", "请求 JSON 格式不正确")
	}
	// Reject trailing garbage.
	if err := dec.Decode(&struct{}{}); err == nil {
		return apiErr(400, "BAD_JSON", "请求包含多余内容")
	}
	return nil
}

func bearer(r *http.Request) string {
	h := r.Header.Get("Authorization")
	if len(h) > 7 && strings.EqualFold(h[:7], "Bearer ") {
		return strings.TrimSpace(h[7:])
	}
	return ""
}

type userHandler func(http.ResponseWriter, *http.Request, *User)

func (s *Server) auth(next userHandler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		token := bearer(r)
		if token == "" {
			writeErr(w, apiErr(401, "UNAUTHENTICATED", "请先登入大厅账号"))
			return
		}
		u, err := s.store.UserByToken(token)
		if err != nil {
			writeErr(w, apiErr(401, "UNAUTHENTICATED", "登录已过期，请重新登入"))
			return
		}
		s.hub.Touch(u.ID)
		next(w, r, u)
	})
}

// ---------- basic handlers ----------

func (s *Server) handleHealth(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, 200, map[string]any{"status": "ok", "service": "lianji-server", "version": Version, "time": time.Now().UTC(), "max_relay_rooms": s.cfg.MaxRelayRooms, "active_relay_rooms": s.lobby.activeRelayRooms()})
}

func (s *Server) handleMeta(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, 200, map[string]any{"service": "lianji-server", "version": Version, "games": SupportedGames()})
}

var usernameRE = regexp.MustCompile(`^[A-Za-z0-9_]{3,20}$`)

func validateCredentials(username, password string) *APIError {
	if !usernameRE.MatchString(username) {
		return apiErr(400, "BAD_USERNAME", "用户名需为 3–20 位字母、数字或下划线")
	}
	n := len([]byte(password))
	if n < 8 || n > 72 {
		return apiErr(400, "BAD_PASSWORD", "密码长度需为 8–72 个字符")
	}
	return nil
}

func (s *Server) handleRegister(w http.ResponseWriter, r *http.Request) {
	if !s.limit.allow("register:"+clientIP(r), 12, time.Minute) {
		writeErr(w, apiErr(429, "RATE_LIMITED", "注册太频繁，请稍后再试"))
		return
	}
	var req struct {
		Username string `json:"username"`
		Password string `json:"password"`
		// Deprecated legacy field: accepted for old-client compatibility and ignored.
		Nickname string `json:"nickname"`
	}
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	req.Username = strings.TrimSpace(req.Username)
	if e := validateCredentials(req.Username, req.Password); e != nil {
		writeErr(w, e)
		return
	}
	// v0.4 identity rule: the registered ASCII ID is the one and only display
	// name. Any legacy nickname field in an older client's JSON is ignored.
	u, err := s.store.CreateUser(req.Username, req.Username, req.Password)
	if errors.Is(err, errUserExists) {
		writeErr(w, apiErr(409, "USERNAME_TAKEN", "用户名已被注册"))
		return
	}
	if err != nil {
		internalErr(w, err)
		return
	}
	token, exp, err := s.store.CreateSession(u.ID)
	if err != nil {
		internalErr(w, err)
		return
	}
	s.hub.Touch(u.ID)
	writeJSON(w, 201, map[string]any{"token": token, "expires_at": exp, "user": u})
}

func (s *Server) handleLogin(w http.ResponseWriter, r *http.Request) {
	ip := clientIP(r)
	if !s.limit.allow("login:"+ip, 30, time.Minute) {
		writeErr(w, apiErr(429, "RATE_LIMITED", "登入尝试太频繁，请稍后再试"))
		return
	}
	var req struct {
		Username string `json:"username"`
		Password string `json:"password"`
	}
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	req.Username = strings.TrimSpace(req.Username)
	// Per-account failure brake, on top of the per-IP request limit.
	if !s.limit.allow("login-acct:"+strings.ToLower(req.Username), 15, 5*time.Minute) {
		writeErr(w, apiErr(429, "RATE_LIMITED", "该账号尝试太频繁，请稍后再试"))
		return
	}
	u, err := s.store.Authenticate(req.Username, req.Password)
	if err != nil {
		writeErr(w, apiErr(401, "BAD_CREDENTIALS", "用户名或密码不正确"))
		return
	}
	token, exp, err := s.store.CreateSession(u.ID)
	if err != nil {
		internalErr(w, err)
		return
	}
	s.hub.Touch(u.ID)
	writeJSON(w, 200, map[string]any{"token": token, "expires_at": exp, "user": u})
}

func (s *Server) handleMe(w http.ResponseWriter, r *http.Request, u *User) {
	writeJSON(w, 200, map[string]any{"user": u, "version": Version})
}

func (s *Server) handleLogout(w http.ResponseWriter, r *http.Request, u *User) {
	_ = s.store.DeleteSession(bearer(r))
	s.hub.Notify()
	w.WriteHeader(204)
}

func (s *Server) handleLobby(w http.ResponseWriter, r *http.Request, u *User) {
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleWS(w http.ResponseWriter, r *http.Request) {
	token := bearer(r)
	if token == "" {
		token = r.URL.Query().Get("token")
	}
	u, err := s.store.UserByToken(token)
	if err != nil {
		writeErr(w, apiErr(401, "UNAUTHENTICATED", "请先登入大厅账号"))
		return
	}
	s.hub.Touch(u.ID)
	s.hub.ServeWS(w, r, u)
}

func (s *Server) handleHallChat(w http.ResponseWriter, r *http.Request, u *User) {
	var req ChatRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if e := s.lobby.HallChatSend(u, req.Text); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleCreateRoom(w http.ResponseWriter, r *http.Request, u *User) {
	if !s.limit.allow("create:"+strconv.FormatInt(u.ID, 10), 20, time.Minute) {
		writeErr(w, apiErr(429, "RATE_LIMITED", "建房太频繁，请稍后再试"))
		return
	}
	var req CreateRoomRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if _, e := s.lobby.CreateRoom(u, req); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 201, s.lobby.stateFor(u.ID))
}

func (s *Server) handleJoinRoom(w http.ResponseWriter, r *http.Request, u *User) {
	var req JoinRoomRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if _, e := s.lobby.JoinRoom(u, r.PathValue("code"), req); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleLeaveRoom(w http.ResponseWriter, r *http.Request, u *User) {
	if e := s.lobby.LeaveRoom(u, r.PathValue("code")); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleReady(w http.ResponseWriter, r *http.Request, u *User) {
	var req ReadyRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if _, e := s.lobby.SetReady(u, r.PathValue("code"), req.Ready); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleRoomChat(w http.ResponseWriter, r *http.Request, u *User) {
	var req ChatRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if e := s.lobby.RoomChatSend(u, r.PathValue("code"), req.Text); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleStart(w http.ResponseWriter, r *http.Request, u *User) {
	var req StartRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if _, e := s.lobby.StartGame(u, r.PathValue("code"), req); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

func (s *Server) handleHostEndpoint(w http.ResponseWriter, r *http.Request, u *User) {
	var req HostEndpointRequest
	if e := decodeJSON(w, r, &req); e != nil {
		writeErr(w, e)
		return
	}
	if _, e := s.lobby.SetHostEndpoint(u, r.PathValue("code"), req); e != nil {
		writeErr(w, e)
		return
	}
	writeJSON(w, 200, s.lobby.stateFor(u.ID))
}

// middleware adds security headers and recovers panics.
func (s *Server) middleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.Header().Set("Referrer-Policy", "no-referrer")
		defer func() {
			if rec := recover(); rec != nil {
				log.Printf("panic serving %s %s: %v", r.Method, r.URL.Path, rec)
				http.Error(w, `{"error":{"code":"INTERNAL","message":"server error"}}`, 500)
			}
		}()
		next.ServeHTTP(w, r)
	})
}

func main() {
	log.SetFlags(log.Ldate | log.Ltime | log.LUTC)
	cfg := loadConfig()
	s, err := NewServer(cfg)
	if err != nil {
		log.Fatalf("init failed: %v", err)
	}
	defer s.Close()
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	go s.hub.Run(ctx)
	go func() {
		t := time.NewTicker(time.Minute)
		defer t.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-t.C:
				s.lobby.Cleanup()
			}
		}
	}()
	httpSrv := &http.Server{
		Addr:              cfg.Listen,
		Handler:           s.middleware(s.mux),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       15 * time.Second,
		IdleTimeout:       90 * time.Second,
		MaxHeaderBytes:    16 * 1024,
	}
	ln, err := net.Listen("tcp", cfg.Listen)
	if err != nil {
		log.Fatalf("listen %s: %v", cfg.Listen, err)
	}
	log.Printf("lianji-server %s listening on %s data=%s max_relay_rooms=%d", Version, cfg.Listen, cfg.DataDir, cfg.MaxRelayRooms)
	go func() {
		<-ctx.Done()
		_ = httpSrv.Close()
	}()
	if err := httpSrv.Serve(ln); err != nil && !errors.Is(err, http.ErrServerClosed) {
		log.Fatalf("serve: %v", err)
	}
	log.Printf("lianji-server stopped")
}
