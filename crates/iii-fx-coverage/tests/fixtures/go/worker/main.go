// Two calls: `a` runs a(), any other line runs b().
package main

import (
	"bufio"
	"fmt"
	"os"

	"example.com/fxgo/fx"
)

func a(n int) int {
	total := 0
	for i := 0; i < n; i++ {
		total += i
	}
	fx.Record("a", total)
	return total
}

func b(text string) string {
	kind := "short"
	if len(text) > 3 { kind = "long" }
	return kind
}

func never() string {
	return "not run"
}

func main() {
	fmt.Println("ready")
	scanner := bufio.NewScanner(os.Stdin)
	for scanner.Scan() {
		line := scanner.Text()
		var result any
		if line == "a" {
			result = a(4)
		} else {
			result = b(line)
		}
		fmt.Printf("done %s %v\n", line, result)
	}
	if len(os.Args) > 99 {
		fmt.Println(never())
	}
}
