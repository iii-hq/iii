package fx

import "fmt"

var seen []string

func Record(name string, value int) {
	seen = append(seen, fmt.Sprint(name, value))
}
