// Worker `stock`, with `iii.Fn`: it keeps the stock of each product in its memory.
// Each operation that touches the world has a type: fx.Do[E](value).
// After each reservation it calls its private function `stock::on-reserved`.
// Only this worker can call it; other workers can observe it.
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"log"
	"net/http"
	"os"
	"sync"

	iii "github.com/iii-hq/iii/sdk/packages/go/iii"

	"stock/client"
	"stock/fx"
	"stock/workers"
)

// What the worker reaches. Each type names one thing, once.

// Stock is the stock of each product, in the memory of this worker.
type Stock struct{}

func (Stock) Place() fx.Place { return fx.Memory{Name: "stock"} }

type reserveInput struct {
	Sku string `json:"sku"`
	Qty int    `json:"qty"`
}

func main() {
	// The client of the worker is in the package `client`. The bindings in the
	// package `workers` use the same one: the worker has one connection.
	var mu sync.Mutex
	reserved := map[string]int{}

	// A law goes on the definition: two reservations leave the same stock in any order.
	iii.Fn(fx.Do[fx.Commutative](func(ctx context.Context, data json.RawMessage) (any, error) {
		var input reserveInput
		if err := json.Unmarshal(data, &input); err != nil {
			return nil, err
		}
		if input.Qty > 1000 {
			// The binding of `audit::log`. The worker `audit` registers no
			// schema, so the payload of the binding has the type `any`.
			event := map[string]any{"event": "big-reserve", "sku": input.Sku}

			_, err := workers.Audit.Log(ctx, event)
			if err != nil {
				return nil, err
			}
		}
		mu.Lock()
		reserved[input.Sku] = fx.Do[fx.Write[Stock]](reserved[input.Sku] + input.Qty)
		event := map[string]any{"sku": input.Sku, "reserved": reserved[input.Sku]}
		mu.Unlock()
		payload, _ := json.Marshal(event)
		if _, err := client.III.Call(ctx, iii.CallRequest{FunctionID: "stock::on-reserved", Payload: payload}); err != nil {
			return nil, err
		}
		return event, nil
	}), iii.RegisterFunctionOptions{FunctionID: "stock::reserve"})

	// The event of a reservation. Its handler returns the event as it is: it
	// carries the stock of a product, so an observer reads the stock.
	iii.Fn(func(ctx context.Context, data json.RawMessage) (any, error) {
		return fx.Do[fx.Read[Stock]](data), nil
	}, iii.RegisterFunctionOptions{FunctionID: "stock::on-reserved", Private: true})

	if err := client.III.Connect(context.Background()); err != nil {
		log.Fatal(err)
	}

	// The configuration of this worker: compose gives it, and the worker reads it at start.
	conf, err := readConfig(context.Background())
	if err != nil {
		log.Fatal(err)
	}
	iii.Fn(refill(conf.Supplier.URL), iii.RegisterFunctionOptions{FunctionID: "stock::refill"})
	select {}
}

// Supplier is who sells the products. The configuration of this worker has its address.
type Supplier struct{}

func (Supplier) Address() fx.Address { return fx.Config{Key: "supplier.url"} }

type config struct {
	Supplier struct {
		URL string `json:"url"`
	} `json:"supplier"`
}

func readConfig(ctx context.Context) (config, error) {
	var entry struct {
		Value config `json:"value"`
	}
	payload, _ := json.Marshal(map[string]string{"id": os.Getenv("III_CONFIG_NAME")})
	result, err := client.III.Call(ctx, iii.CallRequest{FunctionID: "configuration::get", Payload: payload})
	if err != nil {
		return entry.Value, err
	}
	return entry.Value, json.Unmarshal(result, &entry)
}

// refill orders more of a product from the supplier.
func refill(url string) func(context.Context, json.RawMessage) (any, error) {
	return func(ctx context.Context, data json.RawMessage) (any, error) {
		res, err := fx.Do2[fx.Post[Supplier]](http.Post(url+"/v1/orders", "application/json", bytes.NewReader(data)))
		if err != nil {
			return nil, err
		}
		defer res.Body.Close()
		return map[string]any{"status": res.StatusCode}, nil
	}
}
