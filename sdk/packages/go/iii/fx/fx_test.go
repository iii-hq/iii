package fx_test

import (
	"errors"
	"go/ast"
	"go/importer"
	"go/parser"
	"go/token"
	"go/types"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/iii-hq/iii/sdk/packages/go/iii/fx"
)

type pg struct{}

func (pg) Address() fx.Address { return fx.Fixed{Host: "pg.internal", Port: 5432} }

type feed struct{}

func (feed) Address() fx.Address { return fx.Env{Key: "FEED_URL"} }

type redis struct{}

func (redis) Address() fx.Address {
	return fx.Config{Key: "adapter.config.redis_url", Default: "redis://localhost:6379"}
}

type orders struct{}

func (orders) Place() fx.Place { return fx.Table{Store: pg{}, Name: "orders"} }

type notes struct{}

func (notes) Place() fx.Place { return fx.Memory{Name: "notes"} }

type drafts struct{}

func (drafts) Place() fx.Place { return fx.Folder{Path: fx.FixedPath{Path: "data/drafts"}} }

type pulled struct{}

func (pulled) Place() fx.Place {
	return fx.File{Path: fx.Env{Key: "PULLED_FILE", Default: "pulled.json"}}
}

type save struct{}

func (save) ID() string { return "notes::save" }

func TestDoReturnsTheValue(t *testing.T) {
	if got := fx.Do[fx.Write[notes]](7); got != 7 {
		t.Fatalf("Write: got %d", got)
	}
	if got := fx.Do[fx.Read[orders]]("a"); got != "a" {
		t.Fatalf("Read: got %q", got)
	}
	if got := fx.Do[fx.Delete[drafts]]([]int{1}); len(got) != 1 {
		t.Fatalf("Delete: got %v", got)
	}
	if got := fx.Do[fx.Get[feed]](true); !got {
		t.Fatal("Get: got false")
	}
	if got := fx.Do[fx.Connect[redis]](fx.Do[fx.Post[pg]](2)); got != 2 {
		t.Fatalf("Post, Connect: got %d", got)
	}
	if got := fx.Do[fx.Call[save]](3); got != 3 {
		t.Fatalf("Call: got %d", got)
	}
	if got := fx.Do[fx.Read[pulled]](4); got != 4 {
		t.Fatalf("Read file: got %d", got)
	}
}

func TestDo2ReturnsBothValues(t *testing.T) {
	want := errors.New("refused")
	n, err := fx.Do2[fx.Post[pg]](5, want)
	if n != 5 || err != want {
		t.Fatalf("got (%d, %v)", n, err)
	}
}

type SoldOut struct{}

func (SoldOut) Code() string { return "SOLD_OUT" }

func TestALawGoesOnAnyValue(t *testing.T) {
	handler := func(x int) int { return x + 1 }
	handler = fx.Do[fx.Deterministic](fx.Do[fx.Commutative](fx.Do[fx.Idempotent](fx.Do[fx.Throws[SoldOut]](handler))))
	if got := handler(1); got != 2 {
		t.Fatalf("got %d", got)
	}
}

func TestThePlacesKeepTheKeyAndTheDefault(t *testing.T) {
	if got, want := (orders{}).Place(), (fx.Table{Store: pg{}, Name: "orders"}); got != want {
		t.Fatalf("orders: got %#v", got)
	}
	if got, want := (redis{}).Address(), (fx.Config{Key: "adapter.config.redis_url", Default: "redis://localhost:6379"}); got != want {
		t.Fatalf("redis: got %#v", got)
	}
	if got, want := (pulled{}).Place(), (fx.File{Path: fx.Env{Key: "PULLED_FILE", Default: "pulled.json"}}); got != want {
		t.Fatalf("pulled: got %#v", got)
	}
	if got := (save{}).ID(); got != "notes::save" {
		t.Fatalf("save: got %q", got)
	}
}

const fxPath = "github.com/iii-hq/iii/sdk/packages/go/iii/fx"

// places is the head of each source that typeCheck compiles.
const places = `package use

import "github.com/iii-hq/iii/sdk/packages/go/iii/fx"

type Pg struct{}

func (Pg) Address() fx.Address { return fx.Fixed{Host: "pg.internal", Port: 5432} }

type Notes struct{}

func (Notes) Place() fx.Place { return fx.Memory{Name: "notes"} }

func use() {
`

// typeCheck compiles places + body + "}" against the source of this package,
// with no build of it.
func typeCheck(t *testing.T, body string) error {
	t.Helper()
	fset := token.NewFileSet()
	entries, err := os.ReadDir(".")
	if err != nil {
		t.Fatal(err)
	}
	var files []*ast.File
	for _, entry := range entries {
		name := entry.Name()
		if !strings.HasSuffix(name, ".go") || strings.HasSuffix(name, "_test.go") {
			continue
		}
		file, err := parser.ParseFile(fset, filepath.Join(".", name), nil, 0)
		if err != nil {
			t.Fatal(err)
		}
		files = append(files, file)
	}
	pkg, err := (&types.Config{Importer: importer.Default()}).Check(fxPath, fset, files, nil)
	if err != nil {
		t.Fatal(err)
	}

	use, err := parser.ParseFile(fset, "use.go", places+body+"\n}\n", 0)
	if err != nil {
		t.Fatal(err)
	}
	conf := types.Config{Importer: importerFunc(func(path string) (*types.Package, error) {
		if path == fxPath {
			return pkg, nil
		}
		return importer.Default().Import(path)
	})}
	_, err = conf.Check("use", fset, []*ast.File{use}, nil)
	return err
}

type importerFunc func(path string) (*types.Package, error)

func (f importerFunc) Import(path string) (*types.Package, error) { return f(path) }

func TestTheCompilerAcceptsTheEffects(t *testing.T) {
	err := typeCheck(t, `
	var kept int = fx.Do[fx.Write[Notes]](1)
	_ = kept
	_ = fx.Do[fx.Get[Pg]]("body")
	_ = fx.Do[fx.Idempotent](use)
	_ = fx.Folder{Path: fx.FixedPath{Path: "data"}}
	_ = fx.Folder{Path: fx.Config{Key: "adapter.config.file_path", Default: "data/state"}}
	_ = fx.Table{Store: Pg{}, Name: "orders"}`)
	if err != nil {
		t.Fatal(err)
	}
}

func TestTheCompilerRefusesAWrongType(t *testing.T) {
	cases := []struct {
		name, body, error string
	}{
		{"a host is not a resource", `_ = fx.Do[fx.Write[Pg]](1)`, "Pg does not satisfy fx.Resource"},
		{"a resource is not a host", `_ = fx.Do[fx.Get[Notes]](1)`, "Notes does not satisfy fx.Host"},
		{"only an effect or a law", `_ = fx.Do[int](1)`, "does not satisfy fx.Effect"},
		{"the value keeps its type", `var s string = fx.Do[fx.Write[Notes]](1); _ = s`, "cannot use"},
		{"a path is not a plain string", `_ = fx.Folder{Path: "data"}`, "cannot use"},
		{"an address is not a path", `_ = fx.File{Path: fx.Fixed{Host: "h", Port: 1}}`, "does not implement fx.Location"},
		{"a path is not an address", `_ = fx.Table{Store: Notes{}, Name: "t"}`, "does not implement fx.Host"},
		{"a default is a string", `_ = fx.Config{Key: "k", Default: 4}`, "cannot use"},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			err := typeCheck(t, c.body)
			if err == nil {
				t.Fatal("compiled; want an error")
			}
			if !strings.Contains(err.Error(), c.error) {
				t.Fatalf("error %q; want it to contain %q", err, c.error)
			}
		})
	}
}
