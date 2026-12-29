// Package client has the client of the worker: its one connection to the engine.
// The worker and its bindings (the package workers) use the same one.
package client

import (
	"os"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"
)

// III is the client of this worker.
var III = iii.RegisterWorker(os.Getenv("III_URL"))
