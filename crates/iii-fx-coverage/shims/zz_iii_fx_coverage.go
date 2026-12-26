// Added to the build by the boundary test. It is not part of the worker.
package main

import (
	"os"
	"os/signal"
	"runtime/coverage"
	"strconv"
	"syscall"
)

func init() {
	dir, pids := os.Getenv("GOCOVERDIR"), os.Getenv("III_FX_COVERAGE_PIDS")
	if dir == "" || pids == "" {
		return
	}
	_ = os.MkdirAll(pids, 0o755)
	pid := pids + "/" + strconv.Itoa(os.Getpid())
	_ = os.WriteFile(pid, nil, 0o644)
	_ = coverage.WriteMetaDir(dir)
	usr2 := make(chan os.Signal, 1)
	signal.Notify(usr2, syscall.SIGUSR2)
	go func() {
		for range usr2 {
			// Clear the counters only when they are on disk. A failed write keeps
			// them for the next snapshot, and writes <pid>.fail for this one.
			if err := coverage.WriteCountersDir(dir); err != nil {
				_ = os.WriteFile(pid+".fail", []byte(err.Error()), 0o644)
				continue
			}
			if err := coverage.ClearCounters(); err != nil {
				_ = os.WriteFile(pid+".fail", []byte(err.Error()), 0o644)
				continue
			}
			_ = os.WriteFile(pid+".ack", nil, 0o644)
		}
	}()
}
