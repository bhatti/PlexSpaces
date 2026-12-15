// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors

package main

import (
	"bytes"
	"fmt"
	"go/ast"
	"go/format"
	"go/parser"
	"go/token"
	"io/fs"
	"reflect"
	"sort"
	"strings"
)

const sdkImport = "github.com/bhatti/PlexSpaces/sdks/go/plexspaces"

// field is one snapshotted struct field.
type field struct {
	name string   // Go field name
	key  string   // JSON key
	typ  ast.Expr // declared type
}

// actor is one struct type that embeds plexspaces.BaseActor.
type actor struct {
	name   string
	fields []field
}

// Generate returns the source of plexspaces_state_wasm.go for the package in dir, or nil when
// no actor needs one. Test files and the generated file itself are not read.
func Generate(dir string) ([]byte, error) {
	fset := token.NewFileSet()
	pkgs, err := parser.ParseDir(fset, dir, func(info fs.FileInfo) bool {
		name := info.Name()
		return !strings.HasSuffix(name, "_test.go") && name != outputName
	}, 0)
	if err != nil {
		return nil, err
	}
	var files []*ast.File
	pkgName := ""
	for name, pkg := range pkgs {
		if pkgName != "" {
			return nil, fmt.Errorf("more than one package in %s: %s and %s", dir, pkgName, name)
		}
		pkgName = name
		for _, f := range pkg.Files {
			files = append(files, f)
		}
	}
	if len(files) == 0 {
		return nil, fmt.Errorf("no Go files in %s", dir)
	}

	custom := customStateTypes(files)
	g := newGen(files)
	var actors []actor
	for _, name := range g.order {
		ts := g.decls[name]
		st, ok := ts.Type.(*ast.StructType)
		if !ok || !embedsBaseActor(st) || custom[name] {
			continue
		}
		fields, err := g.structFields(name, st)
		if err != nil {
			return nil, err
		}
		actors = append(actors, actor{name: name, fields: fields})
	}
	if len(actors) == 0 {
		return nil, nil
	}
	return g.render(pkgName, actors)
}

// customStateTypes lists the types that define their own snapshot (MarshalStateWASM or
// GetState): the tool must not add a second definition.
func customStateTypes(files []*ast.File) map[string]bool {
	custom := map[string]bool{}
	for _, f := range files {
		for _, decl := range f.Decls {
			fn, ok := decl.(*ast.FuncDecl)
			if !ok || fn.Recv == nil || len(fn.Recv.List) != 1 {
				continue
			}
			if fn.Name.Name != "MarshalStateWASM" && fn.Name.Name != "GetState" {
				continue
			}
			expr := fn.Recv.List[0].Type
			if star, ok := expr.(*ast.StarExpr); ok {
				expr = star.X
			}
			if id, ok := expr.(*ast.Ident); ok {
				custom[id.Name] = true
			}
		}
	}
	return custom
}

func embedsBaseActor(st *ast.StructType) bool {
	for _, f := range st.Fields.List {
		if len(f.Names) != 0 {
			continue
		}
		if sel, ok := f.Type.(*ast.SelectorExpr); ok && sel.Sel.Name == "BaseActor" {
			return true
		}
	}
	return false
}

// gen holds the package's type declarations and the encode/decode helpers requested so far.
type gen struct {
	decls   map[string]*ast.TypeSpec // type name -> declaration
	order   []string                 // declaration names, sorted
	helpers map[string]*helper       // helper name -> helper
	pending []string                 // helper names still to be written
}

// helper is one generated encode/decode function pair for a composite type.
type helper struct {
	suffix string
	typ    ast.Expr
	body   string // filled in when the helper is written
}

func newGen(files []*ast.File) *gen {
	g := &gen{decls: map[string]*ast.TypeSpec{}, helpers: map[string]*helper{}}
	for _, f := range files {
		for _, decl := range f.Decls {
			if gd, ok := decl.(*ast.GenDecl); ok && gd.Tok == token.TYPE {
				for _, spec := range gd.Specs {
					ts := spec.(*ast.TypeSpec)
					g.decls[ts.Name.Name] = ts
				}
			}
		}
	}
	for name := range g.decls {
		g.order = append(g.order, name)
	}
	sort.Strings(g.order)
	return g
}

// structFields reads the exported fields of st; a field tagged `json:"-"` and unexported fields
// are not part of the snapshot. Every type is checked, so an unsupported one fails here.
func (g *gen) structFields(owner string, st *ast.StructType) ([]field, error) {
	var out []field
	for _, f := range st.Fields.List {
		if len(f.Names) == 0 {
			continue
		}
		key, skip := jsonKey(f)
		for _, name := range f.Names {
			if !name.IsExported() || skip {
				continue
			}
			k := key
			if k == "" {
				k = name.Name
			}
			_, err := g.enc(f.Type, "x")
			if err == nil {
				err = g.flush()
			}
			if err != nil {
				return nil, fmt.Errorf("%s.%s: %v; tag the field `json:\"-\"` to leave it out of the snapshot or define MarshalStateWASM on %s",
					owner, name.Name, err, owner)
			}
			out = append(out, field{name: name.Name, key: k, typ: f.Type})
		}
	}
	return out, nil
}

func jsonKey(f *ast.Field) (key string, skip bool) {
	if f.Tag == nil {
		return "", false
	}
	tag := reflect.StructTag(strings.Trim(f.Tag.Value, "`")).Get("json")
	name, _, _ := strings.Cut(tag, ",")
	if name == "-" {
		return "", true
	}
	return name, false
}

func exprString(expr ast.Expr) string {
	var buf bytes.Buffer
	_ = format.Node(&buf, token.NewFileSet(), expr)
	return buf.String()
}

// basicKind classifies a predeclared type name.
func basicKind(name string) string {
	switch name {
	case "string":
		return "string"
	case "bool":
		return "bool"
	case "int", "int8", "int16", "int32", "int64":
		return "int"
	case "uint", "uint8", "uint16", "uint32", "uint64":
		return "uint"
	case "float32", "float64":
		return "float"
	}
	return ""
}

// enc returns a Go expression of type any that holds the snapshot value of v, whose static type
// is t. Composite types go through a generated helper.
func (g *gen) enc(t ast.Expr, v string) (string, error) {
	switch t := t.(type) {
	case *ast.Ident:
		if k := basicKind(t.Name); k != "" {
			switch k {
			case "int":
				return "int64(" + v + ")", nil
			case "uint":
				return "uint64(" + v + ")", nil
			case "float":
				return "float64(" + v + ")", nil
			}
			return v, nil
		}
		if t.Name == "any" {
			return v, nil
		}
		return g.helperCall("Enc", t, v)
	case *ast.InterfaceType:
		if len(t.Methods.List) == 0 {
			return v, nil
		}
	case *ast.ParenExpr:
		return g.enc(t.X, v)
	case *ast.ArrayType, *ast.MapType, *ast.StarExpr, *ast.StructType:
		return g.helperCall("Enc", t, v)
	case *ast.SelectorExpr:
		if q := exprString(t); q == "time.Time" || q == "time.Duration" {
			return g.helperCall("Enc", t, v)
		}
	}
	return "", fmt.Errorf("unsupported type %s", exprString(t))
}

// dec returns a Go expression of type t that reads the snapshot value src (an any).
func (g *gen) dec(t ast.Expr, src string) (string, error) {
	switch t := t.(type) {
	case *ast.Ident:
		switch k := basicKind(t.Name); k {
		case "string":
			return "plexspaces.StateString(" + src + ")", nil
		case "bool":
			return "plexspaces.StateBool(" + src + ")", nil
		case "int":
			return t.Name + "(plexspaces.StateInt64(" + src + "))", nil
		case "uint":
			return t.Name + "(plexspaces.StateUint64(" + src + "))", nil
		case "float":
			return t.Name + "(plexspaces.StateFloat64(" + src + "))", nil
		}
		if t.Name == "any" {
			return src, nil
		}
		return g.helperCall("Dec", t, src)
	case *ast.InterfaceType:
		if len(t.Methods.List) == 0 {
			return src, nil
		}
	case *ast.ParenExpr:
		return g.dec(t.X, src)
	case *ast.ArrayType, *ast.MapType, *ast.StarExpr, *ast.StructType:
		return g.helperCall("Dec", t, src)
	case *ast.SelectorExpr:
		if q := exprString(t); q == "time.Time" || q == "time.Duration" {
			return g.helperCall("Dec", t, src)
		}
	}
	return "", fmt.Errorf("unsupported type %s", exprString(t))
}

// helperCall registers the helper pair for t and returns the call of its Enc or Dec half.
// Registering is what makes recursive types terminate; the bodies are written by flush.
func (g *gen) helperCall(half string, t ast.Expr, arg string) (string, error) {
	if id, ok := t.(*ast.Ident); ok {
		ts, found := g.decls[id.Name]
		if !found {
			return "", fmt.Errorf("unsupported type %s (not declared in this package)", id.Name)
		}
		if ts.Assign.IsValid() {
			return "", fmt.Errorf("unsupported type %s (type alias)", id.Name)
		}
	}
	if st, ok := t.(*ast.StructType); ok && len(st.Fields.List) == 0 {
		return "", fmt.Errorf("unsupported empty struct type")
	}
	suffix := helperSuffix(t)
	name := "state" + half + "_" + suffix
	if _, ok := g.helpers[suffix]; !ok {
		g.helpers[suffix] = &helper{suffix: suffix, typ: t}
		g.pending = append(g.pending, suffix)
	}
	return name + "(" + arg + ")", nil
}

var suffixCleaner = strings.NewReplacer("[]", "Slice_", "[", "_", "]", "_", "*", "Ptr_", ".", "_", " ", "", "{", "", "}", "", ";", "_")

func helperSuffix(t ast.Expr) string {
	return strings.Trim(suffixCleaner.Replace(exprString(t)), "_")
}

// flush writes the body of every pending helper; writing one can request more.
func (g *gen) flush() error {
	for len(g.pending) > 0 {
		suffix := g.pending[0]
		g.pending = g.pending[1:]
		h := g.helpers[suffix]
		body, err := g.helperBody(h)
		if err != nil {
			return err
		}
		h.body = body
	}
	return nil
}

func (g *gen) helperBody(h *helper) (string, error) {
	typ := exprString(h.typ)
	var b strings.Builder
	head := func(half, params, result string) {
		fmt.Fprintf(&b, "\nfunc state%s_%s(%s) %s {\n", half, h.suffix, params, result)
	}
	t := h.typ
	if id, ok := t.(*ast.Ident); ok {
		t = g.decls[id.Name].Type
	}
	switch u := t.(type) {
	case *ast.ArrayType:
		if u.Len != nil {
			if _, ok := u.Len.(*ast.BasicLit); !ok {
				return "", fmt.Errorf("unsupported array type %s; the length must be a number literal", typ)
			}
		}
		e, err := g.enc(u.Elt, "item")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		d, err := g.dec(u.Elt, "items[i]")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		head("Enc", "v "+typ, "any")
		fmt.Fprintf(&b, "\tout := make([]any, 0, len(v))\n\tfor _, item := range v {\n\t\tout = append(out, %s)\n\t}\n\treturn out\n}\n", e)
		head("Dec", "v any", typ)
		if u.Len != nil {
			fmt.Fprintf(&b, "\tvar out %s\n\titems := plexspaces.StateSlice(v)\n\tfor i := 0; i < len(items) && i < len(out); i++ {\n\t\tout[i] = %s\n\t}\n\treturn out\n}\n", typ, d)
			break
		}
		fmt.Fprintf(&b, "\titems := plexspaces.StateSlice(v)\n\tif items == nil {\n\t\treturn nil\n\t}\n\tout := make(%s, len(items))\n\tfor i := range items {\n\t\tout[i] = %s\n\t}\n\treturn out\n}\n", typ, d)
	case *ast.MapType:
		if k, ok := u.Key.(*ast.Ident); !ok || k.Name != "string" {
			return "", fmt.Errorf("unsupported map key in %s; keys must be string", typ)
		}
		e, err := g.enc(u.Value, "item")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		d, err := g.dec(u.Value, "item")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		head("Enc", "v "+typ, "any")
		fmt.Fprintf(&b, "\tout := make(map[string]any, len(v))\n\tfor key, item := range v {\n\t\tout[key] = %s\n\t}\n\treturn out\n}\n", e)
		head("Dec", "v any", typ)
		fmt.Fprintf(&b, "\tm := plexspaces.StateMap(v)\n\tif m == nil {\n\t\treturn nil\n\t}\n\tout := make(%s, len(m))\n\tfor key, item := range m {\n\t\tout[key] = %s\n\t}\n\treturn out\n}\n", typ, d)
	case *ast.StarExpr:
		e, err := g.enc(u.X, "*v")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		d, err := g.dec(u.X, "v")
		if err != nil {
			return "", fmt.Errorf("%s: %v", typ, err)
		}
		head("Enc", "v "+typ, "any")
		fmt.Fprintf(&b, "\tif v == nil {\n\t\treturn nil\n\t}\n\treturn %s\n}\n", e)
		head("Dec", "v any", typ)
		fmt.Fprintf(&b, "\tif v == nil {\n\t\treturn nil\n\t}\n\tout := %s\n\treturn &out\n}\n", d)
	case *ast.StructType:
		fields, err := g.structFields(typ, u)
		if err != nil {
			return "", err
		}
		head("Enc", "v "+typ, "any")
		b.WriteString("\treturn map[string]any{\n")
		for _, f := range fields {
			e, _ := g.enc(f.typ, "v."+f.name)
			fmt.Fprintf(&b, "\t\t%q: %s,\n", f.key, e)
		}
		b.WriteString("\t}\n}\n")
		head("Dec", "v any", typ)
		b.WriteString("\tm := plexspaces.StateMap(v)\n\tvar out " + typ + "\n")
		for _, f := range fields {
			d, _ := g.dec(f.typ, fmt.Sprintf("m[%q]", f.key))
			fmt.Fprintf(&b, "\tout.%s = %s\n", f.name, d)
		}
		b.WriteString("\treturn out\n}\n")
	case *ast.Ident:
		// A named type over a predeclared one, e.g. type Status string.
		k := basicKind(u.Name)
		if k == "" {
			return "", fmt.Errorf("unsupported type %s", typ)
		}
		e, _ := g.enc(u, "v")
		d, _ := g.dec(u, "v")
		head("Enc", "v "+typ, "any")
		fmt.Fprintf(&b, "\treturn %s\n}\n", e)
		head("Dec", "v any", typ)
		fmt.Fprintf(&b, "\treturn %s(%s)\n}\n", typ, d)
	case *ast.SelectorExpr:
		head("Enc", "v "+typ, "any")
		if typ == "time.Duration" {
			b.WriteString("\treturn int64(v)\n}\n")
			head("Dec", "v any", typ)
			b.WriteString("\treturn time.Duration(plexspaces.StateInt64(v))\n}\n")
		} else {
			b.WriteString("\treturn v.Format(time.RFC3339Nano)\n}\n")
			head("Dec", "v any", typ)
			b.WriteString("\tout, _ := time.Parse(time.RFC3339Nano, plexspaces.StateString(v))\n\treturn out\n}\n")
		}
	default:
		return "", fmt.Errorf("unsupported type %s", typ)
	}
	return b.String(), nil
}

func (g *gen) render(pkgName string, actors []actor) ([]byte, error) {
	var b strings.Builder
	for _, a := range actors {
		fmt.Fprintf(&b, "\n// MarshalStateWASM snapshots %s after each message.\n", a.name)
		fmt.Fprintf(&b, "func (a *%s) MarshalStateWASM() string {\n\treturn plexspaces.SafeMarshal(map[string]any{\n", a.name)
		for _, f := range a.fields {
			e, err := g.enc(f.typ, "a."+f.name)
			if err != nil {
				return nil, err
			}
			fmt.Fprintf(&b, "\t\t%q: %s,\n", f.key, e)
		}
		b.WriteString("\t})\n}\n")
		fmt.Fprintf(&b, "\n// UnmarshalStateWASM restores %s from a snapshot.\n", a.name)
		fmt.Fprintf(&b, "func (a *%s) UnmarshalStateWASM(state string) bool {\n\tm := plexspaces.StateMap(plexspaces.StateDecode(state))\n\tif m == nil {\n\t\treturn false\n\t}\n", a.name)
		for _, f := range a.fields {
			d, err := g.dec(f.typ, fmt.Sprintf("m[%q]", f.key))
			if err != nil {
				return nil, err
			}
			fmt.Fprintf(&b, "\ta.%s = %s\n", f.name, d)
		}
		b.WriteString("\treturn true\n}\n")
	}
	if err := g.flush(); err != nil {
		return nil, err
	}
	var keys []string
	usesTime := false
	for k, h := range g.helpers {
		keys = append(keys, k)
		if strings.Contains(h.body, "time.") {
			usesTime = true
		}
	}
	sort.Strings(keys)
	for _, k := range keys {
		b.WriteString(g.helpers[k].body)
	}
	var out strings.Builder
	out.WriteString("// Code generated by plexspaces-statefile; DO NOT EDIT.\n")
	out.WriteString("// SPDX-License-Identifier: AGPL-3.0-or-later\n\n")
	out.WriteString("//go:build wasm\n\n")
	fmt.Fprintf(&out, "package %s\n\nimport (\n", pkgName)
	if usesTime {
		out.WriteString("\t\"time\"\n\n")
	}
	fmt.Fprintf(&out, "\t%q\n)\n", sdkImport)
	out.WriteString(b.String())
	return format.Source([]byte(out.String()))
}
