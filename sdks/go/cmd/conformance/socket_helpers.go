package main

import (
	"fmt"
	"io"
	"net"
	"strings"
	"time"
)

// socketLatin1 is a raw request as bytes: the case's strings hold code points below 256, one byte each.
func socketLatin1(text string) []byte {
	out := make([]byte, 0, len(text))
	for _, r := range text {
		out = append(out, byte(r))
	}
	return out
}

// socketExchange sends raw bytes on a new connection and reads until the server closes it (5 s at most).
func socketExchange(port int64, raw string) (string, error) {
	conn, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", port))
	if err != nil {
		return "", err
	}
	defer conn.Close()
	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	if _, err := conn.Write(socketLatin1(raw)); err != nil {
		return "", err
	}
	data, _ := io.ReadAll(conn)
	return strings.ToValidUTF8(string(data), "�"), nil
}

// socketHeld opens that many connections and keeps them idle (sending nothing); 200 ms after they open, so the server has
// accepted them. The caller closes them with socketRelease.
func socketHeld(port int64, count any) ([]net.Conn, error) {
	held := []net.Conn{}
	number, _ := asInt64(count)
	for range number {
		conn, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", port))
		if err != nil {
			socketRelease(held)
			return nil, err
		}
		held = append(held, conn)
	}
	if len(held) > 0 {
		time.Sleep(200 * time.Millisecond)
	}
	return held, nil
}

func socketRelease(held []net.Conn) {
	for _, conn := range held {
		_ = conn.Close()
	}
}
