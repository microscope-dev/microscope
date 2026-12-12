// The first instance dies in its container cgroup. Only the replacement exposes metrics.
package main

import (
	"fmt"
	"log"
	"net/http"
	"os"
	"runtime"
	"strings"
	"time"
)

func main() {
	if _, err := os.Stat("/state/attempted"); err == nil {
		http.HandleFunc("/after-restart", func(w http.ResponseWriter, r *http.Request) {
			fmt.Fprintln(w, "# TYPE kind_restart_value gauge\nkind_restart_value 42")
		})
		log.Fatal(http.ListenAndServe(":9191", nil))
	}
	limit, err := os.ReadFile("/sys/fs/cgroup/memory.max")
	if err != nil || strings.TrimSpace(string(limit)) != "33554432" {
		log.Fatalf("refusing allocation: expected 32 MiB memory.max, got %q (%v)", limit, err)
	}
	deadline := time.Now().Add(time.Minute)
	for now := range time.Tick(100 * time.Millisecond) {
		if now.After(deadline) {
			log.Fatal("timed out waiting for trigger")
		}
		if _, err := os.Stat("/test/trigger"); err == nil {
			break
		}
	}
	if err := os.WriteFile("/state/attempted", nil, 0600); err != nil {
		log.Fatal(err)
	}
	buf := make([]byte, 64<<20)
	for i := 0; i < len(buf); i += 4096 {
		buf[i] = 1
	}
	runtime.KeepAlive(buf)
	log.Fatal("allocation unexpectedly succeeded")
}
