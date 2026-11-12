package main

import "testing"

func TestFloodIsSixtyFourMebibytes(t *testing.T) {
	if flood != 64<<20 {
		t.Fatalf("flood is %d bytes", flood)
	}
}
