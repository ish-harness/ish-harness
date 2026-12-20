module tour

go 1.26

require github.com/ish-harness/ish-harness/sdks/go v0.0.0

replace github.com/ish-harness/ish-harness/sdks/go => @ROOT@/sdks/go

// @NATIVE@ (run_tour.py appends the requires and replaces of the per-platform library modules listed in sdks/go/go.mod)
