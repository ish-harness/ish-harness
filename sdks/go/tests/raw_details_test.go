package tests

// sent is the raw details of an error, which is always readable for one Rust raised.
func sent(raw map[string]any, err error) map[string]any {
	if err != nil {
		panic(err)
	}
	return raw
}
