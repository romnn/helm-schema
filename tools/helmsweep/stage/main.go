// Command stage stages a build-local copy of the helmsweep module with Helm v4.2.3 patched by
// helm-memo.patch and jsonschema/v6 patched by jsonschema-perf.patch (PATCH.md): it downloads
// both tagged modules (Go verifies them against go.sum), copies them writable under
// <out>/third_party/, refuses unless their content digests are the pinned ones, applies each
// patch strictly (git apply --check, then git apply: no fuzz, no rejects), writes a go.mod
// replacing helm.sh/helm/v4 and github.com/santhosh-tekuri/jsonschema/v6 with those copies,
// and records each patch's sha256. The source tree is never written.
//
// Run it from tools/helmsweep: go run ./stage <build directory>. It uses only the standard
// library, so it builds with the pinned Go toolchain on every platform, Windows included.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
)

// The content digests of the tagged modules: the sha256 of `shasum -a 256` output lines
// ("<hex>  ./<path>") over every regular file, sorted bytewise by path.
const (
	pinnedHelm       = "ad77014f810d103768b7dc7aa3999b076249a315c4b5e436bc1531439867305f"
	pinnedJSONSchema = "f38954182788eb326c5653839658eaf33fdd850abbb3024aab3b2148fe94dfdd"

	jsonschemaReplaceFrom = "replace github.com/santhosh-tekuri/jsonschema/v6 => github.com/romnn/jsonschema/v6 v6.0.3-0.20261018154229-cb4d114ec4c7"
	jsonschemaReplaceTo   = "replace github.com/santhosh-tekuri/jsonschema/v6 => ./third_party/jsonschema-v6"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: go run ./stage <build directory>")
		os.Exit(2)
	}
	if err := stage(os.Args[1]); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func stage(out string) error {
	out, err := filepath.Abs(out)
	if err != nil {
		return err
	}
	src, err := os.Getwd()
	if err != nil {
		return err
	}
	modMod := []string{"GOFLAGS=-mod=mod"}
	if err := run(src, modMod, "go", "mod", "download", "helm.sh/helm/v4@v4.2.3", "github.com/romnn/jsonschema/v6@v6.0.3-0.20261018154229-cb4d114ec4c7"); err != nil {
		return err
	}
	helmModule, err := output(src, modMod, "go", "list", "-m", "-f", "{{.Dir}}", "helm.sh/helm/v4")
	if err != nil {
		return err
	}
	jsonschemaModule, err := output(src, modMod, "go", "list", "-m", "-f", "{{.Dir}}", "github.com/santhosh-tekuri/jsonschema/v6")
	if err != nil {
		return err
	}
	if err := os.RemoveAll(out); err != nil {
		return err
	}
	thirdParty := filepath.Join(out, "third_party")
	if err := os.MkdirAll(thirdParty, 0o755); err != nil {
		return err
	}
	sources, err := filepath.Glob(filepath.Join(src, "*.go"))
	if err != nil {
		return err
	}
	sources = append(sources,
		filepath.Join(src, "go.mod"),
		filepath.Join(src, "go.sum"),
		filepath.Join(src, "helm-memo.patch"),
		filepath.Join(src, "jsonschema-perf.patch"),
	)
	for _, file := range sources {
		if err := copyFile(file, filepath.Join(out, filepath.Base(file)), 0o644); err != nil {
			return err
		}
	}
	if err := copyTree(filepath.Join(src, "testdata"), filepath.Join(out, "testdata")); err != nil {
		return err
	}
	if err := stagePatchedModule(helmModule, filepath.Join(thirdParty, "helm-v4.2.3"), pinnedHelm, filepath.Join(out, "helm-memo.patch"), thirdParty); err != nil {
		return err
	}
	if err := stagePatchedModule(jsonschemaModule, filepath.Join(thirdParty, "jsonschema-v6"), pinnedJSONSchema, filepath.Join(out, "jsonschema-perf.patch"), thirdParty); err != nil {
		return err
	}
	goModPath := filepath.Join(out, "go.mod")
	goModBytes, err := os.ReadFile(goModPath)
	if err != nil {
		return err
	}
	goModText := string(goModBytes)
	if !strings.Contains(goModText, jsonschemaReplaceFrom) {
		return fmt.Errorf("staged go.mod lacks expected %q", jsonschemaReplaceFrom)
	}
	goModText = strings.Replace(goModText, jsonschemaReplaceFrom, jsonschemaReplaceTo, 1)
	goModText += "\nreplace helm.sh/helm/v4 => ./third_party/helm-v4.2.3\n"
	return os.WriteFile(goModPath, []byte(goModText), 0o644)
}

func stagePatchedModule(moduleDir, dst, pinnedDigest, patch, ceilingDir string) error {
	if err := copyTree(moduleDir, dst); err != nil {
		return err
	}
	digest, err := treeDigest(dst)
	if err != nil {
		return err
	}
	if digest != pinnedDigest {
		return fmt.Errorf("%s module copy has digest %s, not the pinned %s", filepath.Base(dst), digest, pinnedDigest)
	}
	ceiling := []string{"GIT_CEILING_DIRECTORIES=" + ceilingDir}
	if err := run(dst, ceiling, "git", "apply", "--check", patch); err != nil {
		return err
	}
	if err := run(dst, ceiling, "git", "apply", patch); err != nil {
		return err
	}
	patchSum, err := fileSHA256(patch)
	if err != nil {
		return err
	}
	return os.WriteFile(patch+".sha256", []byte(patchSum+"\n"), 0o644)
}

// treeDigest reproduces `find . -type f | LC_ALL=C sort | xargs shasum -a 256 | shasum -a 256`.
func treeDigest(root string) (string, error) {
	var paths []string
	err := filepath.WalkDir(root, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if entry.Type().IsRegular() {
			rel, err := filepath.Rel(root, path)
			if err != nil {
				return err
			}
			paths = append(paths, "./"+filepath.ToSlash(rel))
		}
		return nil
	})
	if err != nil {
		return "", err
	}
	sort.Strings(paths)
	var listing strings.Builder
	for _, path := range paths {
		sum, err := fileSHA256(filepath.Join(root, filepath.FromSlash(strings.TrimPrefix(path, "./"))))
		if err != nil {
			return "", err
		}
		fmt.Fprintf(&listing, "%s  %s\n", sum, path)
	}
	total := sha256.Sum256([]byte(listing.String()))
	return hex.EncodeToString(total[:]), nil
}

func fileSHA256(path string) (string, error) {
	file, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	hash := sha256.New()
	if _, err := io.Copy(hash, file); err != nil {
		return "", err
	}
	return hex.EncodeToString(hash.Sum(nil)), nil
}

// copyTree copies the regular files and directories under src, owner-writable (the module
// cache is read-only), keeping the executable bits.
func copyTree(src, dst string) error {
	return filepath.WalkDir(src, func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		rel, err := filepath.Rel(src, path)
		if err != nil {
			return err
		}
		target := filepath.Join(dst, rel)
		if entry.IsDir() {
			return os.MkdirAll(target, 0o755)
		}
		if !entry.Type().IsRegular() {
			return fmt.Errorf("%s: not a regular file or directory", path)
		}
		info, err := entry.Info()
		if err != nil {
			return err
		}
		return copyFile(path, target, info.Mode().Perm()|0o200)
	})
}

func copyFile(src, dst string, mode fs.FileMode) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	out, err := os.OpenFile(dst, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, mode)
	if err != nil {
		return err
	}
	if _, err := io.Copy(out, in); err != nil {
		out.Close()
		return err
	}
	return out.Close()
}

func run(dir string, env []string, name string, args ...string) error {
	cmd := exec.Command(name, args...) //nolint:gosec // G702: Callers select fixed Go and Git commands with local build arguments.
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), env...)
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("%s %s: %w", name, strings.Join(args, " "), err)
	}
	return nil
}

func output(dir string, env []string, name string, args ...string) (string, error) {
	cmd := exec.Command(name, args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), env...)
	cmd.Stderr = os.Stderr
	text, err := cmd.Output()
	if err != nil {
		return "", fmt.Errorf("%s %s: %w", name, strings.Join(args, " "), err)
	}
	return strings.TrimSpace(string(text)), nil
}
