package ish

// AGUIStream delivers AG-UI events from the shared Rust FIFO.
type AGUIStream struct {
	client *IshClient
	handle string
}

func NewAGUIStream(client *IshClient) (*AGUIStream, error) {
	result, err := client.Invoke("agui.stream.create", map[string]any{})
	if err != nil {
		return nil, err
	}
	return &AGUIStream{client: client, handle: asString(result["handle"])}, nil
}

func (s *AGUIStream) Emit(eventType string, data any, timestamp *float64) (float64, error) {
	result, err := s.client.Invoke("agui.stream.emit", map[string]any{
		"handle": s.handle, "event_type": eventType, "data": data, "timestamp": timestamp,
	})
	if err != nil {
		return 0, err
	}
	return toFloat64(result["timestamp"]), nil
}

// Receive reads the next event, optionally waiting for an emit or finish.
func (s *AGUIStream) Receive(timeoutMillis int64) (map[string]any, error) {
	return s.client.Invoke("agui.stream.receive", map[string]any{
		"handle": s.handle, "timeout_ms": timeoutMillis,
	})
}

// Finish closes the stream to new events. Queued events remain available to receive.
func (s *AGUIStream) Finish() error {
	_, err := s.client.Invoke("agui.stream.close", map[string]any{"handle": s.handle})
	return err
}

// Close releases the stream handle and discards any unread events.
func (s *AGUIStream) Close() error {
	_, err := s.client.Invoke("handle.close", map[string]any{"handle": s.handle})
	return err
}
