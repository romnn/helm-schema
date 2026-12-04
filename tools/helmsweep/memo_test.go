package main

import (
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"testing"

	"helm.sh/helm/v4/pkg/chart/common"
	"helm.sh/helm/v4/pkg/chart/common/util"
)

// memoDelta runs f and returns how many compiles and memo hits it caused.
func memoDelta(f func()) (compiles, hits int64) {
	c0, h0 := util.CompiledSchemaMemoStats()
	f()
	c1, h1 := util.CompiledSchemaMemoStats()
	return c1 - c0, h1 - h0
}

func validate(schema string, values map[string]any) string {
	if err := util.ValidateAgainstSingleSchema(common.Values(values), []byte(schema)); err != nil {
		return err.Error()
	}
	return ""
}

// schemaFor is a draft-07 schema unique to the test, not memoized when the
// test starts or after it ends.
func schemaFor(t *testing.T, body string) string {
	schema := fmt.Sprintf(`{"$schema":"http://json-schema.org/draft-07/schema#","$comment":%q,%s}`, t.Name(), body)
	util.DropCompiledSchema([]byte(schema))
	t.Cleanup(func() { util.DropCompiledSchema([]byte(schema)) })
	return schema
}

func TestMemoCompilesOnceThenHits(t *testing.T) {
	schema := schemaFor(t, `"type":"object","properties":{"replicas":{"type":"integer"}}`)
	var first, second string
	compiles, hits := memoDelta(func() {
		first = validate(schema, map[string]any{"replicas": "x"})
		second = validate(schema, map[string]any{"replicas": 2})
	})
	if compiles != 1 || hits != 1 {
		t.Fatalf("compiles=%d hits=%d, want 1 and 1", compiles, hits)
	}
	if !strings.Contains(first, "got string, want integer") || second != "" {
		t.Fatalf("verdicts %q / %q", first, second)
	}
}

func TestMemoSingleFlight(t *testing.T) {
	schema := schemaFor(t, `"type":"object","patternProperties":{"^[a-z]+$":{"type":"string","pattern":"^[a-z0-9-]{1,63}$"}}`)
	const callers = 16
	var start, done sync.WaitGroup
	start.Add(1)
	verdicts := make([]string, callers)
	compiles, hits := memoDelta(func() {
		for i := range callers {
			done.Go(func() {
				start.Wait()
				verdicts[i] = validate(schema, map[string]any{"name": fmt.Sprintf("value-%d", i)})
			})
		}
		start.Done()
		done.Wait()
	})
	if compiles != 1 || hits != callers-1 {
		t.Fatalf("compiles=%d hits=%d, want 1 and %d", compiles, hits, callers-1)
	}
	for i, v := range verdicts {
		if v != "" {
			t.Fatalf("caller %d: %q", i, v)
		}
	}
}

func TestMemoDropForgetsTheCompile(t *testing.T) {
	schema := schemaFor(t, `"type":"object"`)
	compiles, _ := memoDelta(func() {
		validate(schema, map[string]any{})
		util.DropCompiledSchema([]byte(schema))
		validate(schema, map[string]any{})
	})
	if compiles != 2 {
		t.Fatalf("compiles=%d, want 2", compiles)
	}
}

func TestMemoKeepsNoFailedCompile(t *testing.T) {
	schema := schemaFor(t, `"type":"object","properties":{"a":{"type":"string","pattern":"\\u"}}`)
	var first, second string
	compiles, hits := memoDelta(func() {
		first = validate(schema, map[string]any{})
		second = validate(schema, map[string]any{})
	})
	if compiles != 2 || hits != 0 || first == "" || first != second {
		t.Fatalf("compiles=%d hits=%d verdicts %q / %q", compiles, hits, first, second)
	}
}

// A compile that loaded an external resource is never kept: the resource may
// change while the schema bytes do not.
func TestMemoKeepsNoCompileThatLoadedAResource(t *testing.T) {
	external := filepath.Join(t.TempDir(), "external.json")
	if err := os.WriteFile(external, []byte(`{"type":"integer"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	schema := schemaFor(t, fmt.Sprintf(`"type":"object","properties":{"a":{"$ref":"file://%s"}}`, external))
	var first, second string
	compiles, hits := memoDelta(func() {
		first = validate(schema, map[string]any{"a": "x"})
		if err := os.WriteFile(external, []byte(`{"type":"string"}`), 0o600); err != nil {
			t.Fatal(err)
		}
		second = validate(schema, map[string]any{"a": "x"})
	})
	if compiles != 2 || hits != 0 || first == "" || second != "" {
		t.Fatalf("compiles=%d hits=%d verdicts %q / %q", compiles, hits, first, second)
	}
}

// Validation against one shared compiled schema from many goroutines gives
// exactly the verdicts of a fresh compile per call. Run under -race. Helm's
// message lists sibling errors in Go map order, so lines compare as a set.
func TestConcurrentValidationMatchesFreshCompiles(t *testing.T) {
	schema := schemaFor(t, `"type":"object","additionalProperties":false,
		"properties":{"name":{"type":"string","pattern":"^[a-z]+$"},"replicas":{"type":"integer","minimum":1},
		"mode":{"enum":["a","b"]},"tags":{"type":"array","items":{"type":"string"},"uniqueItems":true},
		"nested":{"anyOf":[{"type":"null"},{"type":"object","required":["x"]}]}}`)
	instances := make([]map[string]any, 0, 64)
	for i := range 64 {
		instances = append(instances, map[string]any{
			"name": []any{"abc", "ABC", 7}[i%3], "replicas": []any{1, 0, "2", 3.5}[i%4],
			"mode": []any{"a", "c"}[i%2], "tags": []any{[]any{"x", "x"}, []any{"x"}}[i%2],
			"nested": []any{nil, map[string]any{}, map[string]any{"x": 1}}[i%3],
		})
		if i%5 == 0 {
			instances[i]["extra"] = true
		}
	}
	want := make([]string, len(instances))
	for i, instance := range instances {
		util.DropCompiledSchema([]byte(schema))
		want[i] = validate(schema, instance)
	}
	have := make([]string, len(instances))
	var wg sync.WaitGroup
	for i, instance := range instances {
		wg.Go(func() { have[i] = validate(schema, instance) })
	}
	wg.Wait()
	for i := range instances {
		if sortedLines(have[i]) != sortedLines(want[i]) {
			t.Fatalf("instance %d: shared %q, fresh %q", i, have[i], want[i])
		}
	}
}

// The staged module (stage/main.go; the tests run in its build directory) is the
// tagged v4.2.3 module (h1:JEejtPE0… in go.sum), every file byte-identical
// except the two files helm-memo.patch changes (PATCH.md).
func TestVendoredHelmIsUpstreamPlusOnePatch(t *testing.T) {
	const (
		root      = "third_party/helm-v4.2.3"
		patched   = "pkg/chart/common/util/jsonschema.go"
		upstream  = "273e9869fc19585e7d008927724102a3ae1e40b0c22f8dae449a77d11e423735" // 1982 unpatched files
		patchedTo = "98d7b0cfcaba4953e4716c8cbaa26c1bac1b5c2d4c8a3acbeb6f35bbf69da4b8"
		patchFile = "6f87f4cc1c25316fffd450894b0b6c322e69b517e87f69f81cd30a6a80072f08"
	)
	if sum, err := fileSHA256("helm-memo.patch"); err != nil || sum != patchFile {
		t.Fatalf("helm-memo.patch has sha256 %s (%v), want %s", sum, err, patchFile)
	}
	var lines []string
	err := filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		sum, err := fileSHA256(path)
		if err != nil {
			return err
		}
		if rel == "pkg/action/validate.go" {
			if sum != "fe1c92a2c4c37559ff7c9127a01191a4e07cf343e2e68864879f0fa4e665f5a2" {
				t.Errorf("metadata visitor bridge changed: %s", sum)
			}
			return nil
		}
		if rel == patched {
			if sum != patchedTo {
				t.Errorf("%s has sha256 %s, want %s", rel, sum, patchedTo)
			}
			return nil
		}
		lines = append(lines, sum+"  "+rel+"\n")
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	sort.Slice(lines, func(i, j int) bool { return lines[i][66:] < lines[j][66:] })
	if got := fmt.Sprintf("%x", sha256.Sum256([]byte(strings.Join(lines, "")))); len(lines) != 1982 || got != upstream {
		t.Fatalf("%d unpatched files hash to %s, want 1982 hashing to %s", len(lines), got, upstream)
	}
}

// The staged jsonschema/v6 module is the pinned romnn/jsonschema/v6 tree,
// every file byte-identical except the three files jsonschema-perf.patch
// changes (PATCH.md).
func TestVendoredJSONSchemaIsUpstreamPlusOnePatch(t *testing.T) {
	const (
		root      = "third_party/jsonschema-v6"
		upstream  = "e0121b0c8b7a1d7c7db112e20522623588a5cff2a59cf1f6d83ebc96e4607f7b" // 82 unpatched files
		patchFile = "4c1c3e4250426324bb3fe81fad714952a9ed02f3742df1ed126cf954a323e50d"
	)
	patchedTo := map[string]string{
		"root.go":      "c14414d2eb6893e642bf95e2ccb153ff601421edc6af26c5c7e7f22b395610ea",
		"roots.go":     "dff8d370dedd7b6dc424d6a4ace565994dee10982ce27b6d9c00b2780514cf39",
		"validator.go": "b2232a86fbab4fdbc0545a2577ea62a9369a0de563fed2566b1b0cffdb543373",
	}
	if sum, err := fileSHA256("jsonschema-perf.patch"); err != nil || sum != patchFile {
		t.Fatalf("jsonschema-perf.patch has sha256 %s (%v), want %s", sum, err, patchFile)
	}
	var lines []string
	seenPatched := 0
	err := filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return err
		}
		rel, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		rel = filepath.ToSlash(rel)
		sum, err := fileSHA256(path)
		if err != nil {
			return err
		}
		if want, ok := patchedTo[rel]; ok {
			seenPatched++
			if sum != want {
				t.Errorf("%s has sha256 %s, want %s", rel, sum, want)
			}
			return nil
		}
		lines = append(lines, sum+"  "+rel+"\n")
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if seenPatched != len(patchedTo) {
		t.Fatalf("saw %d patched files, want %d", seenPatched, len(patchedTo))
	}
	sort.Slice(lines, func(i, j int) bool { return lines[i][66:] < lines[j][66:] })
	if got := fmt.Sprintf("%x", sha256.Sum256([]byte(strings.Join(lines, "")))); len(lines) != 82 || got != upstream {
		t.Fatalf("%d unpatched files hash to %s, want 82 hashing to %s", len(lines), got, upstream)
	}
}

func TestBuildIdentityPinsHelmJSONSchemaAndPatch(t *testing.T) {
	id, err := buildIdentity()
	if err != nil {
		t.Fatal(err)
	}
	patch, err := fileSHA256("helm-memo.patch")
	if err != nil {
		t.Fatal(err)
	}
	jsPatch, err := fileSHA256("jsonschema-perf.patch")
	if err != nil {
		t.Fatal(err)
	}
	if id.Helm != "v4.2.3 => ./third_party/helm-v4.2.3" || id.JSONSchema != "v6.0.2 => ./third_party/jsonschema-v6" || id.Patch != patch || id.JSONSchemaPatch != jsPatch || len(id.Executable) != 64 {
		t.Fatalf("identity %+v (patch %s, jsPatch %s)", id, patch, jsPatch)
	}
}

func sortedLines(text string) string {
	lines := strings.Split(text, "\n")
	sort.Strings(lines)
	return strings.Join(lines, "\n")
}

// The two resident chart schemas stay hot until another schema request
// displaces the least recently used entry; validation results are never cached.
func TestMemoRetainsOnlyTwoLeastRecentlyUsedSchemas(t *testing.T) {
	util.SetCompiledSchemaMemoLimit(2)
	t.Cleanup(func() { util.SetCompiledSchemaMemoLimit(0) })
	a := schemaFor(t, `"type":"object","properties":{"a":{"type":"string"}}`)
	b := schemaFor(t, `"type":"object","properties":{"b":{"type":"string"}}`)
	c := schemaFor(t, `"type":"object","properties":{"c":{"type":"string"}}`)
	var verdicts []string
	compiles, hits := memoDelta(func() {
		for _, schema := range []string{a, b, a, c, a, b} {
			verdicts = append(verdicts, validate(schema, map[string]any{}))
		}
	})
	if compiles != 4 || hits != 2 {
		t.Fatalf("compiles=%d hits=%d, want 4 and 2", compiles, hits)
	}
	for _, verdict := range verdicts {
		if verdict != "" {
			t.Fatalf("cache eviction changed validation: %q", verdict)
		}
	}
}

// A third schema cannot leave the first schema permanently retained.
func TestMemoEvictionRecompilesWithoutChangingRejection(t *testing.T) {
	util.SetCompiledSchemaMemoLimit(2)
	t.Cleanup(func() { util.SetCompiledSchemaMemoLimit(0) })
	a := schemaFor(t, `"type":"object","properties":{"a":{"type":"string"}}`)
	b := schemaFor(t, `"type":"object","properties":{"b":{"type":"string"}}`)
	c := schemaFor(t, `"type":"object","properties":{"c":{"type":"string"}}`)
	var before, after string
	compiles, hits := memoDelta(func() {
		before = validate(a, map[string]any{"a": 1})
		validate(b, map[string]any{})
		validate(c, map[string]any{})
		after = validate(a, map[string]any{"a": 1})
	})
	if compiles != 4 || hits != 0 || before == "" || before != after {
		t.Fatalf("compiles=%d hits=%d verdicts %q / %q, want 4 and 0 with identical rejection", compiles, hits, before, after)
	}
}

// Eviction cannot invalidate validators or waiters already using another entry.
func TestMemoConcurrentEvictionPreservesFreshVerdicts(t *testing.T) {
	util.SetCompiledSchemaMemoLimit(2)
	t.Cleanup(func() { util.SetCompiledSchemaMemoLimit(0) })
	schemas := []string{
		schemaFor(t, `"type":"object","required":["first"]`),
		schemaFor(t, `"type":"object","required":["second"]`),
		schemaFor(t, `"type":"object","required":["third"]`),
	}
	want := make([]string, len(schemas))
	for index, schema := range schemas {
		util.DropCompiledSchema([]byte(schema))
		want[index] = validate(schema, map[string]any{})
	}
	const callers = 24
	have := make([]string, callers)
	var start, done sync.WaitGroup
	start.Add(1)
	for index := range callers {
		done.Go(func() {
			start.Wait()
			have[index] = validate(schemas[index%len(schemas)], map[string]any{})
		})
	}
	start.Done()
	done.Wait()
	for index, verdict := range have {
		if verdict != want[index%len(schemas)] {
			t.Fatalf("caller %d: shared %q, fresh %q", index, verdict, want[index%len(schemas)])
		}
	}
}

// Tuple items and additionalItems must not share memo slots across distinct
// array elements, and cyclic $ref results under not/allOf must never poison
// later acyclic evaluations of the same subschema.
func TestValidatorMemoRespectsCyclesAndTupleAdditionalItems(t *testing.T) {
	tupleSchema := schemaFor(t, `"definitions":{"num":{"type":"integer"}},
		"type":"object","properties":{"arr":{
			"type":"array",
			"items":[{"$ref":"#/definitions/num"}],
			"additionalItems":{"$ref":"#/definitions/num"}
		}}`)
	if got := validate(tupleSchema, map[string]any{"arr": []any{1, "bad"}}); got == "" {
		t.Fatalf("tuple additionalItems accepted non-integer second element")
	}
	if got := validate(tupleSchema, map[string]any{"arr": []any{1, 2}}); got != "" {
		t.Fatalf("tuple additionalItems rejected valid integers: %q", got)
	}

	cycleSchema := schemaFor(t, `"definitions":{
		"A":{"anyOf":[{"$ref":"#/definitions/B"},{"type":"object"}]},
		"B":{"not":{"$ref":"#/definitions/A"}}
	},"allOf":[{"$ref":"#/definitions/A"},{"$ref":"#/definitions/B"}]`)
	// A succeeds via B (under A, B's nested A hits RefCycle so not(A) succeeds).
	// A subsequent top-level evaluation of B must NOT hit a memoized valid result:
	// outside A, A succeeds on {}, so B = not(A) must FAIL.
	if got := validate(cycleSchema, map[string]any{}); got == "" {
		t.Fatalf("cycle-contaminated B was wrongly memoized as valid")
	}
}
