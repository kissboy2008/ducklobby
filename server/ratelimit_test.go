package main

import (
	"testing"
	"time"
)

func TestChatRateLimitIsOneSecondAndSharedByHallAndRoom(t *testing.T) {
	l := &Lobby{lastChat: make(map[int64]time.Time)}
	const userID int64 = 7
	t0 := time.Date(2026, 12, 27, 10, 0, 0, 0, time.UTC)

	if !l.checkChatRateLocked(userID, t0) {
		t.Fatal("first message must be accepted")
	}
	if l.checkChatRateLocked(userID, t0.Add(999*time.Millisecond)) {
		t.Fatal("message at 999ms must be rejected")
	}
	// Rejected attempts do not move lastChat. Hall and room both use this map.
	if !l.checkChatRateLocked(userID, t0.Add(time.Second)) {
		t.Fatal("message at the exact one-second boundary must be accepted")
	}
	if l.checkChatRateLocked(userID, t0.Add(1900*time.Millisecond)) {
		t.Fatal("next message 900ms after the accepted boundary send must be rejected")
	}
	if !l.checkChatRateLocked(userID, t0.Add(2001*time.Millisecond)) {
		t.Fatal("message more than one second after the newly accepted send must pass")
	}
	if !l.checkChatRateLocked(userID+1, t0.Add(1500*time.Millisecond)) {
		t.Fatal("another user must have an independent one-second window")
	}
}
