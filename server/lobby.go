package main

import (
	"crypto/rand"
	"crypto/subtle"
	"fmt"
	"math/big"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
	"unicode/utf8"
)

type APIError struct {
	Status  int
	Code    string
	Message string
}

func (e *APIError) Error() string { return e.Message }

func apiErr(status int, code, msg string) *APIError {
	return &APIError{Status: status, Code: code, Message: msg}
}

type GameInfo struct {
	Serial string `json:"serial"`
	Name   string `json:"name"`
	File   string `json:"file"`
}

var games = map[string]GameInfo{
	"SLES-00095": {Serial: "SLES-00095", Name: "4-4-2 Soccer (Europe) 怀旧版", File: "SLES-00095.chd"},
	"SLPS-00310": {Serial: "SLPS-00310", Name: "Captain Tsubasa J: Get in the Tomorrow (Japan)", File: "SLPS-00310.chd"},
}

func SupportedGames() []GameInfo {
	out := make([]GameInfo, 0, len(games))
	for _, g := range games {
		out = append(out, g)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Serial < out[j].Serial })
	return out
}

// validRomFile accepts only a single basename with a DuckStation-playable
// single-file extension. The server never stores ROM bytes; it records this
// name only so every member's launch ticket points at the host-chosen image.
func validRomFile(s string) (string, bool) {
	s = strings.TrimSpace(s)
	if s == "" || utf8.RuneCountInString(s) > 120 || !utf8.ValidString(s) {
		return "", false
	}
	if filepath.Base(s) != s || s == "." || s == ".." || strings.ContainsAny(s, `/\\<>:"|?*`) {
		return "", false
	}
	for _, r := range s {
		if r < 0x20 || r == 0x7f {
			return "", false
		}
	}
	ext := strings.ToLower(strings.TrimPrefix(filepath.Ext(s), "."))
	switch ext {
	case "chd", "iso", "img", "pbp":
		return s, true
	default:
		return "", false
	}
}

type ChatMessage struct {
	ID        int64     `json:"id"`
	Scope     string    `json:"scope"`
	SenderID  int64     `json:"sender_id"`
	Sender    string    `json:"sender"`
	Text      string    `json:"text"`
	CreatedAt time.Time `json:"created_at"`
}

type Member struct {
	UserID   int64
	Username string
	Nickname string
	GameName string
	Role     string // host | player | spectator
	Slot     int    // 1..maxPlayers for players; 0 for spectators
	Ready    bool
	JoinedAt time.Time
}

type MemberView struct {
	UserID   int64  `json:"user_id"`
	Username string `json:"username"`
	Nickname string `json:"nickname"`
	GameName string `json:"game_name"`
	Role     string `json:"role"`
	Slot     int    `json:"slot"`
	Ready    bool   `json:"ready"`
	Online   bool   `json:"online"`
	IsSelf   bool   `json:"is_self"`
}

type LaunchInfo struct {
	NetplayRole int    `json:"netplay_role"`
	GameSerial  string `json:"game_serial"`
	GameFile    string `json:"game_file"`
	Address     string `json:"address"`
	HostAddress string `json:"host_address"`
	PlayerName  string `json:"player_name"`
	Password    string `json:"password"`
	Delay       int    `json:"delay"`
	MaxPlayers  int    `json:"max_players"`
}

type Room struct {
	Code         string
	Name         string
	GameSerial   string
	GameName     string
	GameFile     string
	Mode         string
	State        string
	HostID       int64
	MaxPlayers   int
	InputDelay   int
	Password     string
	HostAddress  string
	TransferPort int
	Members      []*Member
	Messages     []ChatMessage
	CreatedAt    time.Time
	StartedAt    *time.Time
}

type RoomSummary struct {
	Code         string     `json:"code"`
	Name         string     `json:"name"`
	GameSerial   string     `json:"game_serial"`
	GameName     string     `json:"game_name"`
	RomFile      string     `json:"rom_file"`
	HostName     string     `json:"host_name"`
	Players      int        `json:"players"`
	MaxPlayers   int        `json:"max_players"`
	Spectators   int        `json:"spectators"`
	InputDelay   int        `json:"input_delay"`
	Mode         string     `json:"mode"`
	State        string     `json:"state"`
	HasPassword  bool       `json:"has_password"`
	HostAddress  string     `json:"host_address,omitempty"`
	TransferPort int        `json:"transfer_port,omitempty"`
	CreatedAt    time.Time  `json:"created_at"`
	StartedAt    *time.Time `json:"started_at,omitempty"`
}

type RoomView struct {
	RoomSummary
	Members []MemberView  `json:"members"`
	Chat    []ChatMessage `json:"chat"`
	Launch  *LaunchInfo   `json:"launch,omitempty"`
}

type LobbyState struct {
	Type       string        `json:"type"`
	Version    string        `json:"version"`
	Online     int           `json:"online"`
	Rooms      []RoomSummary `json:"rooms"`
	HallChat   []ChatMessage `json:"hall_chat"`
	Room       *RoomView     `json:"room"`
	Games      []GameInfo    `json:"games"`
	ServerTime time.Time     `json:"server_time"`
}

type CreateRoomRequest struct {
	Name       string `json:"name"`
	GameSerial string `json:"game_serial"`
	MaxPlayers int    `json:"max_players"`
	InputDelay int    `json:"input_delay"`
	Mode       string `json:"mode"`
	Password   string `json:"password"`
	GameName   string `json:"game_name"`
	RomFile    string `json:"rom_file"`
	RomTitle   string `json:"rom_title"`
}

type JoinRoomRequest struct {
	Password string `json:"password"`
	GameName string `json:"game_name"`
	Spectate bool   `json:"spectate"`
}

type ReadyRequest struct {
	Ready bool `json:"ready"`
}

type ChatRequest struct {
	Text string `json:"text"`
}

type StartRequest struct {
	HostAddress string `json:"host_address"`
}

type HostEndpointRequest struct {
	HostAddress  string `json:"host_address"`
	TransferPort int    `json:"transfer_port"`
}

type Lobby struct {
	mu            sync.Mutex
	roomMu        sync.Mutex
	store         *Store
	hub           *Hub
	rooms         map[string]*Room
	hallChat      []ChatMessage
	msgSeq        int64
	lastChat      map[int64]time.Time
	now           func() time.Time
	maxRelayRooms int
}

func newLobby(store *Store) *Lobby {
	return &Lobby{store: store, rooms: make(map[string]*Room), lastChat: make(map[int64]time.Time), now: func() time.Time { return time.Now().UTC() }, maxRelayRooms: 8}
}

// activeRelayRoomsLocked counts rooms that explicitly reserve relay capacity.
// Caller must hold l.mu.
func (l *Lobby) activeRelayRoomsLocked() int {
	n := 0
	for _, r := range l.rooms {
		if r.Mode == "relay" {
			n++
		}
	}
	return n
}

// activeRelayRooms is safe to call from health/monitoring handlers.
func (l *Lobby) activeRelayRooms() int {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.activeRelayRoomsLocked()
}

const codeAlphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"

func newRoomCode() (string, error) {
	var b strings.Builder
	max := big.NewInt(int64(len(codeAlphabet)))
	for i := 0; i < 6; i++ {
		n, err := rand.Int(rand.Reader, max)
		if err != nil {
			return "", err
		}
		b.WriteByte(codeAlphabet[n.Int64()])
	}
	return b.String(), nil
}

func cleanText(s string, maxRunes int) (string, bool) {
	s = strings.TrimSpace(strings.ReplaceAll(s, "\r", " "))
	s = strings.ReplaceAll(s, "\n", " ")
	s = strings.ReplaceAll(s, "\t", " ")
	if s == "" || utf8.RuneCountInString(s) > maxRunes || !utf8.ValidString(s) {
		return "", false
	}
	for _, r := range s {
		if r < 0x20 || r == 0x7f {
			return "", false
		}
	}
	return s, true
}

func isASCII(s string) bool {
	for _, r := range s {
		if r > 0x7e {
			return false
		}
	}
	return true
}

func (l *Lobby) findRoomOfLocked(userID int64) *Room {
	for _, r := range l.rooms {
		for _, m := range r.Members {
			if m.UserID == userID {
				return r
			}
		}
	}
	return nil
}

func (l *Lobby) summary(r *Room) RoomSummary {
	players, specs := 0, 0
	hostName := ""
	for _, m := range r.Members {
		if m.Role == "spectator" {
			specs++
		} else {
			players++
		}
		if m.UserID == r.HostID {
			hostName = m.GameName
		}
	}
	return RoomSummary{Code: r.Code, Name: r.Name, GameSerial: r.GameSerial, GameName: r.GameName, HostName: hostName,
		Players: players, MaxPlayers: r.MaxPlayers, Spectators: specs, InputDelay: r.InputDelay, Mode: r.Mode, State: r.State,
		RomFile: r.GameFile, HasPassword: r.Password != "", HostAddress: r.HostAddress, TransferPort: r.TransferPort, CreatedAt: r.CreatedAt, StartedAt: r.StartedAt}
}

func (l *Lobby) viewLocked(r *Room, forUser int64) *RoomView {
	v := &RoomView{RoomSummary: l.summary(r), Members: make([]MemberView, 0, len(r.Members))}
	for _, m := range r.Members {
		v.Members = append(v.Members, MemberView{UserID: m.UserID, Username: m.Username, Nickname: m.Nickname, GameName: m.GameName,
			Role: m.Role, Slot: m.Slot, Ready: m.Ready, Online: l.hub.IsOnline(m.UserID), IsSelf: m.UserID == forUser})
		if m.UserID == forUser && r.State == "playing" {
			role := 99
			if m.Role == "host" {
				role = 0
			} else if m.Role == "player" {
				if r.MaxPlayers == 2 {
					role = 1
				} else {
					role = 3
				}
			}
			gameFile := r.GameFile
			if gameFile == "" {
				gameFile = games[r.GameSerial].File
			}
			v.Launch = &LaunchInfo{NetplayRole: role, GameSerial: r.GameSerial, GameFile: gameFile,
				Address: r.HostAddress, HostAddress: r.HostAddress, PlayerName: m.GameName, Password: r.Password,
				Delay: r.InputDelay, MaxPlayers: r.MaxPlayers}
		}
	}
	v.Chat = append(make([]ChatMessage, 0, len(r.Messages)), r.Messages...)
	return v
}

func (l *Lobby) stateFor(userID int64) LobbyState {
	l.mu.Lock()
	rooms := make([]RoomSummary, 0, len(l.rooms))
	keys := make([]string, 0, len(l.rooms))
	for k := range l.rooms {
		keys = append(keys, k)
	}
	sort.Slice(keys, func(i, j int) bool { return l.rooms[keys[i]].CreatedAt.After(l.rooms[keys[j]].CreatedAt) })
	var roomView *RoomView
	for _, k := range keys {
		r := l.rooms[k]
		rooms = append(rooms, l.summary(r))
		for _, m := range r.Members {
			if m.UserID == userID {
				roomView = l.viewLocked(r, userID)
			}
		}
	}
	hall := append(make([]ChatMessage, 0, len(l.hallChat)), l.hallChat...)
	l.mu.Unlock()
	return LobbyState{Type: "state", Version: Version, Online: l.hub.OnlineCount(), Rooms: rooms, HallChat: hall, Room: roomView, Games: SupportedGames(), ServerTime: l.now()}
}

func (l *Lobby) CreateRoom(u *User, req CreateRoomRequest) (*RoomView, *APIError) {
	name, ok := cleanText(req.Name, 32)
	if !ok {
		return nil, apiErr(400, "BAD_ROOM_NAME", "房间名需要 1–32 个字符")
	}
	req.GameSerial = strings.TrimSpace(req.GameSerial)
	if req.GameSerial == "" {
		req.GameSerial = "SLES-00095"
	}
	game, knownGame := games[req.GameSerial]
	romFile := strings.TrimSpace(req.RomFile)
	if romFile != "" {
		safe, ok := validRomFile(romFile)
		if !ok {
			return nil, apiErr(400, "BAD_ROM_FILE", "ROM 文件名不合法，仅支持 chd/iso/img/pbp 单文件镜像")
		}
		romFile = safe
	}
	if !knownGame && romFile == "" {
		return nil, apiErr(400, "UNSUPPORTED_GAME", "不支持的游戏编号，请刷新大厅游戏列表")
	}
	gameDisplayName := game.Name
	if knownGame {
		if romFile == "" {
			romFile = game.File
		}
	} else {
		serial, ok := cleanText(req.GameSerial, 48)
		if !ok {
			return nil, apiErr(400, "BAD_GAME_SERIAL", "游戏编号需要 1–48 个字符")
		}
		req.GameSerial = serial
		gameDisplayName = serial
		if title, ok := cleanText(req.RomTitle, 80); ok {
			gameDisplayName = title
		}
	}
	if req.MaxPlayers != 2 && req.MaxPlayers != 4 {
		return nil, apiErr(400, "BAD_MAX_PLAYERS", "人数只能选 2 或 4")
	}
	if req.InputDelay < 0 || req.InputDelay > 20 {
		return nil, apiErr(400, "BAD_INPUT_DELAY", "输入延迟范围为 0–20 帧")
	}
	if req.Mode == "" {
		req.Mode = "p2p"
	}
	if req.Mode != "p2p" && req.Mode != "relay" {
		return nil, apiErr(400, "BAD_MODE", "mode 只能是 p2p 或 relay")
	}
	if len(req.Password) > 32 {
		return nil, apiErr(400, "BAD_PASSWORD", "房间密码最长 32 个字符")
	}
	// v0.4: no separate game nickname. All player-facing names (lobby row,
	// room member, chat sender and -playername launch ticket) use the
	// registered ASCII username. Ignore any legacy game_name from old clients.
	gameName := u.Username
	l.mu.Lock()
	defer l.mu.Unlock()
	if old := l.findRoomOfLocked(u.ID); old != nil {
		return nil, apiErr(409, "ALREADY_IN_ROOM", "你已在房间 "+old.Code+" 中，请先离开")
	}
	// 3 Mbps relay budget on the Aliyun host is tiny. Only relay-mode rooms
	// are hard-capped here; direct P2P rooms must still be verified by
	// EasyTier path selection and are not counted against this reservation.
	if req.Mode == "relay" && l.activeRelayRoomsLocked() >= l.maxRelayRooms {
		return nil, apiErr(503, "RELAY_CAPACITY_FULL", "中继房间已达上限（3 Mbps 带宽预算），请创建直连 P2P 房间或稍后再试")
	}
	var code string
	for i := 0; i < 32; i++ {
		c, err := newRoomCode()
		if err != nil {
			return nil, apiErr(500, "INTERNAL", "生成房间号失败")
		}
		if _, exists := l.rooms[c]; !exists {
			code = c
			break
		}
	}
	if code == "" {
		return nil, apiErr(503, "ROOM_CODE_EXHAUSTED", "房间号已满，请稍后再试")
	}
	now := l.now()
	r := &Room{Code: code, Name: name, GameSerial: req.GameSerial, GameName: gameDisplayName, GameFile: romFile, Mode: req.Mode, State: "waiting", HostID: u.ID,
		MaxPlayers: req.MaxPlayers, InputDelay: req.InputDelay, Password: req.Password, CreatedAt: now}
	r.Members = append(r.Members, &Member{UserID: u.ID, Username: u.Username, Nickname: u.Nickname, GameName: gameName, Role: "host", Slot: 1, Ready: true, JoinedAt: now})
	l.rooms[code] = r
	v := l.viewLocked(r, u.ID)
	go l.notify()
	return v, nil
}

func (l *Lobby) JoinRoom(u *User, code string, req JoinRoomRequest) (*RoomView, *APIError) {
	code = strings.ToUpper(strings.TrimSpace(code))
	// v0.4: joining also ignores legacy game_name and follows the ASCII ID.
	gameName := u.Username
	l.mu.Lock()
	defer l.mu.Unlock()
	r, ok := l.rooms[code]
	if !ok {
		return nil, apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	for _, m := range r.Members {
		if m.UserID == u.ID {
			return l.viewLocked(r, u.ID), nil
		}
	}
	if old := l.findRoomOfLocked(u.ID); old != nil {
		return nil, apiErr(409, "ALREADY_IN_ROOM", "你已在房间 "+old.Code+" 中，请先离开")
	}
	// v0.3 drop-in: a started room stays open. Friends may take any free
	// player slot (or a spectator seat) while the host is already playing
	// against the CPU; their personalized launch ticket is generated from the
	// room's existing HostAddress.
	if r.State != "waiting" && r.State != "playing" {
		return nil, apiErr(409, "ROOM_LOCKED", "房间当前不可加入")
	}
	if subtle.ConstantTimeCompare([]byte(req.Password), []byte(r.Password)) != 1 {
		return nil, apiErr(403, "BAD_ROOM_PASSWORD", "房间密码不对")
	}
	now := l.now()
	if req.Spectate {
		specs := 0
		for _, m := range r.Members {
			if m.Role == "spectator" {
				specs++
			}
		}
		if specs >= 8 {
			return nil, apiErr(409, "SPECTATORS_FULL", "观战席已满（最多 8 人）")
		}
		r.Members = append(r.Members, &Member{UserID: u.ID, Username: u.Username, Nickname: u.Nickname, GameName: gameName, Role: "spectator", Slot: 0, Ready: true, JoinedAt: now})
	} else {
		used := map[int]bool{}
		players := 0
		for _, m := range r.Members {
			if m.Role != "spectator" {
				players++
				used[m.Slot] = true
			}
		}
		if players >= r.MaxPlayers {
			return nil, apiErr(409, "ROOM_FULL", "房间已满")
		}
		slot := 0
		for s := 2; s <= r.MaxPlayers; s++ {
			if !used[s] {
				slot = s
				break
			}
		}
		r.Members = append(r.Members, &Member{UserID: u.ID, Username: u.Username, Nickname: u.Nickname, GameName: gameName, Role: "player", Slot: slot, Ready: r.State == "playing", JoinedAt: now})
	}
	v := l.viewLocked(r, u.ID)
	go l.notify()
	return v, nil
}

func (l *Lobby) LeaveRoom(u *User, code string) *APIError {
	code = strings.ToUpper(strings.TrimSpace(code))
	l.mu.Lock()
	r, ok := l.rooms[code]
	if !ok {
		l.mu.Unlock()
		return apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	if u.ID == r.HostID {
		delete(l.rooms, code)
		l.mu.Unlock()
		go l.notify()
		return nil
	}
	found := false
	out := r.Members[:0]
	for _, m := range r.Members {
		if m.UserID == u.ID {
			found = true
			continue
		}
		out = append(out, m)
	}
	if !found {
		l.mu.Unlock()
		return apiErr(404, "NOT_IN_ROOM", "你不在这个房间里")
	}
	r.Members = out
	l.mu.Unlock()
	go l.notify()
	return nil
}

func (l *Lobby) SetReady(u *User, code string, ready bool) (*RoomView, *APIError) {
	code = strings.ToUpper(strings.TrimSpace(code))
	l.mu.Lock()
	defer l.mu.Unlock()
	r, ok := l.rooms[code]
	if !ok {
		return nil, apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	if r.State != "waiting" {
		return nil, apiErr(409, "ROOM_LOCKED", "游戏已开始")
	}
	for _, m := range r.Members {
		if m.UserID == u.ID {
			if m.Role == "host" {
				return nil, apiErr(400, "HOST_ALWAYS_READY", "房主无需准备")
			}
			if m.Role == "spectator" {
				return nil, apiErr(400, "SPECTATOR_NOT_READY", "观战无需准备")
			}
			m.Ready = ready
			v := l.viewLocked(r, u.ID)
			go l.notify()
			return v, nil
		}
	}
	return nil, apiErr(403, "NOT_IN_ROOM", "你不在这个房间里")
}

func (l *Lobby) checkChatRateLocked(userID int64, now time.Time) bool {
	if last, ok := l.lastChat[userID]; ok && now.Sub(last) < time.Second {
		return false
	}
	l.lastChat[userID] = now
	return true
}

func (l *Lobby) HallChatSend(u *User, text string) *APIError {
	txt, ok := cleanText(text, 200)
	if !ok {
		return apiErr(400, "BAD_CHAT", "消息需要 1–200 个字符")
	}
	l.mu.Lock()
	now := l.now()
	if !l.checkChatRateLocked(u.ID, now) {
		l.mu.Unlock()
		return apiErr(429, "CHAT_TOO_FAST", "发言太快：1 秒只能发送 1 句")
	}
	l.msgSeq++
	l.hallChat = append(l.hallChat, ChatMessage{ID: l.msgSeq, Scope: "hall", SenderID: u.ID, Sender: u.Nickname, Text: txt, CreatedAt: now})
	if len(l.hallChat) > 100 {
		l.hallChat = l.hallChat[len(l.hallChat)-100:]
	}
	l.mu.Unlock()
	go l.notify()
	return nil
}

func (l *Lobby) RoomChatSend(u *User, code, text string) *APIError {
	txt, ok := cleanText(text, 200)
	if !ok {
		return apiErr(400, "BAD_CHAT", "消息需要 1–200 个字符")
	}
	code = strings.ToUpper(strings.TrimSpace(code))
	l.mu.Lock()
	r, ok := l.rooms[code]
	if !ok {
		l.mu.Unlock()
		return apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	var me *Member
	for _, m := range r.Members {
		if m.UserID == u.ID {
			me = m
		}
	}
	if me == nil {
		l.mu.Unlock()
		return apiErr(403, "NOT_IN_ROOM", "你不在这个房间里")
	}
	now := l.now()
	if !l.checkChatRateLocked(u.ID, now) {
		l.mu.Unlock()
		return apiErr(429, "CHAT_TOO_FAST", "发言太快：1 秒只能发送 1 句")
	}
	l.msgSeq++
	r.Messages = append(r.Messages, ChatMessage{ID: l.msgSeq, Scope: "room", SenderID: u.ID, Sender: me.GameName, Text: txt, CreatedAt: now})
	if len(r.Messages) > 100 {
		r.Messages = r.Messages[len(r.Messages)-100:]
	}
	l.mu.Unlock()
	go l.notify()
	return nil
}

func (l *Lobby) StartGame(u *User, code string, req StartRequest) (*RoomView, *APIError) {
	code = strings.ToUpper(strings.TrimSpace(code))
	hostAddr := strings.TrimSpace(req.HostAddress)
	if len(hostAddr) > 64 || strings.ContainsAny(hostAddr, " \t\r\n\"'&|<>`$") {
		return nil, apiErr(400, "BAD_HOST_ADDRESS", "主机地址格式不正确")
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	r, ok := l.rooms[code]
	if !ok {
		return nil, apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	if r.HostID != u.ID {
		return nil, apiErr(403, "HOST_ONLY", "只有房主可以开始游戏")
	}
	if r.State != "waiting" {
		return nil, apiErr(409, "ROOM_LOCKED", "游戏已经开始")
	}
	// v0.3: the host decides when to start. Ready flags are advisory only.
	// The host may start alone against the CPU, or while a joined friend is
	// still getting ready; the room stays "playing" and accepts drop-ins
	// into free slots until it is full or the host leaves.
	now := l.now()
	r.State = "playing"
	r.StartedAt = &now
	if hostAddr != "" {
		r.HostAddress = hostAddr
	}
	v := l.viewLocked(r, u.ID)
	go l.notify()
	return v, nil
}

// SetHostEndpoint publishes the host VPN address and the ephemeral TCP port of
// the launcher's read-only ROM share. Only discovery metadata touches the
// lobby; file bytes flow directly between the two launchers on the overlay.
func (l *Lobby) SetHostEndpoint(u *User, code string, req HostEndpointRequest) (*RoomView, *APIError) {
	code = strings.ToUpper(strings.TrimSpace(code))
	hostAddr := strings.TrimSpace(req.HostAddress)
	if hostAddr == "" || len(hostAddr) > 64 || strings.ContainsAny(hostAddr, " \t\r\n\"'&|<>`$") {
		return nil, apiErr(400, "BAD_HOST_ADDRESS", "主机地址格式不正确")
	}
	if req.TransferPort < 1 || req.TransferPort > 65535 {
		return nil, apiErr(400, "BAD_TRANSFER_PORT", "直传端口范围为 1–65535")
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	r, ok := l.rooms[code]
	if !ok {
		return nil, apiErr(404, "ROOM_NOT_FOUND", "房间不存在或已解散")
	}
	if r.HostID != u.ID {
		return nil, apiErr(403, "HOST_ONLY", "只有房主可以发布 ROM 直传地址")
	}
	changed := r.HostAddress != hostAddr || r.TransferPort != req.TransferPort
	r.HostAddress = hostAddr
	r.TransferPort = req.TransferPort
	v := l.viewLocked(r, u.ID)
	if changed {
		go l.notify()
	}
	return v, nil
}

// Cleanup drops stale waiting rooms. Playing rooms are kept until the host leaves.
func (l *Lobby) Cleanup() {
	l.mu.Lock()
	changed := false
	now := l.now()
	for code, r := range l.rooms {
		if r.State == "waiting" && now.Sub(r.CreatedAt) > 4*time.Hour {
			delete(l.rooms, code)
			changed = true
		}
		// A playing room whose host launcher vanished (power loss, killed
		// process) must not stay "游戏中" forever. The client polls every
		// 0.8s, so an online host is always inside the 45s presence window.
		if r.State == "playing" && l.hub != nil && !l.hub.IsOnline(r.HostID) {
			delete(l.rooms, code)
			changed = true
		}
	}
	for id, t := range l.lastChat {
		if now.Sub(t) > 10*time.Minute {
			delete(l.lastChat, id)
		}
	}
	l.mu.Unlock()
	if changed {
		go l.notify()
	}
}

func (l *Lobby) notify() {
	if l.hub != nil {
		l.hub.Notify()
	}
}

func (l *Lobby) debugString() string {
	l.mu.Lock()
	defer l.mu.Unlock()
	return fmt.Sprintf("rooms=%d hallChat=%d", len(l.rooms), len(l.hallChat))
}
