package main

import (
	"context"
	"encoding/json"
	"log"
	"net/http"
	"sync"
	"time"

	"github.com/gorilla/websocket"
)

const onlineWindow = 45 * time.Second

type wsClient struct {
	conn   *websocket.Conn
	userID int64
	send   chan []byte
}

type Hub struct {
	mu      sync.Mutex
	clients map[*wsClient]struct{}
	seen    map[int64]time.Time
	lobby   *Lobby
	notify  chan struct{}
	up      websocket.Upgrader
}

func newHub() *Hub {
	return &Hub{
		clients: make(map[*wsClient]struct{}),
		seen:    make(map[int64]time.Time),
		notify:  make(chan struct{}, 1),
		up: websocket.Upgrader{
			ReadBufferSize:  4096,
			WriteBufferSize: 16384,
			// Native desktop client: no browser origins. The token in the
			// Authorization header or query string authenticates the socket.
			CheckOrigin: func(r *http.Request) bool { return true },
		},
	}
}

// Touch records authenticated activity so REST polling counts as online too.
func (h *Hub) Touch(userID int64) {
	h.mu.Lock()
	h.seen[userID] = time.Now()
	h.mu.Unlock()
	h.Notify()
}

func (h *Hub) IsOnline(userID int64) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	t, ok := h.seen[userID]
	return ok && time.Since(t) <= onlineWindow
}

func (h *Hub) OnlineCount() int {
	h.mu.Lock()
	defer h.mu.Unlock()
	now := time.Now()
	n := 0
	for id, t := range h.seen {
		if now.Sub(t) <= onlineWindow {
			n++
		} else {
			delete(h.seen, id)
		}
	}
	// Any live websocket is online even while waiting for the next pong.
	for c := range h.clients {
		if _, ok := h.seen[c.userID]; !ok {
			h.seen[c.userID] = now
		}
	}
	return n
}

func (h *Hub) Notify() {
	select {
	case h.notify <- struct{}{}:
	default:
	}
}

// Run coalesces state changes and fans out personalized snapshots.
func (h *Hub) Run(ctx context.Context) {
	ticker := time.NewTicker(5 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-h.notify:
			h.broadcast()
		case <-ticker.C:
			before := h.OnlineCount()
			h.broadcast()
			_ = before
		}
	}
}

func (h *Hub) remove(c *wsClient) {
	h.mu.Lock()
	if _, ok := h.clients[c]; ok {
		delete(h.clients, c)
		close(c.send)
	}
	h.mu.Unlock()
	h.Notify()
}

type clientPayload struct {
	c    *wsClient
	data []byte
}

func (h *Hub) broadcast() {
	h.mu.Lock()
	clients := make([]*wsClient, 0, len(h.clients))
	for c := range h.clients {
		clients = append(clients, c)
	}
	h.mu.Unlock()
	if len(clients) == 0 {
		return
	}
	payloads := make([]clientPayload, 0, len(clients))
	for _, c := range clients {
		st := h.lobby.stateFor(c.userID)
		b, err := json.Marshal(st)
		if err != nil {
			continue
		}
		payloads = append(payloads, clientPayload{c, b})
	}
	h.mu.Lock()
	for _, p := range payloads {
		if _, ok := h.clients[p.c]; !ok {
			continue
		}
		select {
		case p.c.send <- p.data:
		default:
			// Slow consumer: drop the connection; it will reconnect and resync.
		}
	}
	h.mu.Unlock()
}

func (h *Hub) ServeWS(w http.ResponseWriter, r *http.Request, u *User) {
	conn, err := h.up.Upgrade(w, r, nil)
	if err != nil {
		return
	}
	c := &wsClient{conn: conn, userID: u.ID, send: make(chan []byte, 32)}
	h.mu.Lock()
	h.clients[c] = struct{}{}
	h.seen[u.ID] = time.Now()
	h.mu.Unlock()
	h.Notify()
	go h.writePump(c)
	h.readPump(c)
}

func (h *Hub) readPump(c *wsClient) {
	defer func() {
		h.remove(c)
		_ = c.conn.Close()
	}()
	c.conn.SetReadLimit(2048)
	_ = c.conn.SetReadDeadline(time.Now().Add(70 * time.Second))
	c.conn.SetPongHandler(func(string) error {
		_ = c.conn.SetReadDeadline(time.Now().Add(70 * time.Second))
		h.Touch(c.userID)
		return nil
	})
	for {
		if _, _, err := c.conn.ReadMessage(); err != nil {
			return
		}
		// The websocket is server-push only. Ignore client text.
	}
}

func (h *Hub) writePump(c *wsClient) {
	ping := time.NewTicker(20 * time.Second)
	defer func() {
		ping.Stop()
		_ = c.conn.Close()
	}()
	for {
		select {
		case msg, ok := <-c.send:
			_ = c.conn.SetWriteDeadline(time.Now().Add(10 * time.Second))
			if !ok {
				_ = c.conn.WriteMessage(websocket.CloseMessage, []byte{})
				return
			}
			if err := c.conn.WriteMessage(websocket.TextMessage, msg); err != nil {
				log.Printf("ws write user=%d: %v", c.userID, err)
				return
			}
		case <-ping.C:
			_ = c.conn.SetWriteDeadline(time.Now().Add(10 * time.Second))
			if err := c.conn.WriteMessage(websocket.PingMessage, nil); err != nil {
				return
			}
		}
	}
}
