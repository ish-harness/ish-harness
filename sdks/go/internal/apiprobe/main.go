package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"go/ast"
	"go/parser"
	"go/printer"
	"go/token"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

type paramRow struct {
	Name     string `json:"name"`
	Type     string `json:"type"`
	Variadic bool   `json:"variadic"`
}

type memberRow struct {
	Name       string      `json:"name"`
	Signature  string      `json:"signature"`
	Kind       string      `json:"kind"`
	Parameters *[]paramRow `json:"parameters,omitempty"`
}

type apiRow struct {
	Module         string      `json:"module"`
	Type           *string     `json:"type"`
	TypeIdentity   string      `json:"type_identity,omitempty"`
	TypePublicPath string      `json:"type_public_path,omitempty"`
	TypeKind       string      `json:"type_kind,omitempty"`
	Name           string      `json:"name,omitempty"`
	Signature      string      `json:"signature,omitempty"`
	Kind           string      `json:"kind,omitempty"`
	Parameters     *[]paramRow `json:"parameters,omitempty"`
	PublicPath     string      `json:"public_path,omitempty"`
	Members        []memberRow `json:"members,omitempty"`
}

func exprString(fset *token.FileSet, expr ast.Expr) string {
	if expr == nil {
		return ""
	}
	var buf bytes.Buffer
	_ = printer.Fprint(&buf, fset, expr)
	return buf.String()
}

func receiverTypeName(expr ast.Expr) string {
	switch tv := expr.(type) {
	case *ast.StarExpr:
		return receiverTypeName(tv.X)
	case *ast.Ident:
		return tv.Name
	case *ast.IndexExpr:
		return receiverTypeName(tv.X)
	case *ast.IndexListExpr:
		return receiverTypeName(tv.X)
	default:
		return ""
	}
}

func extractParams(fset *token.FileSet, fl *ast.FieldList) ([]paramRow, string) {
	params := make([]paramRow, 0)
	parts := make([]string, 0)
	if fl == nil {
		return params, ""
	}
	for idx, field := range fl.List {
		tStr := exprString(fset, field.Type)
		_, isVar := field.Type.(*ast.Ellipsis)
		if len(field.Names) == 0 {
			pname := fmt.Sprintf("_p%d", idx)
			params = append(params, paramRow{Name: pname, Type: tStr, Variadic: isVar})
			parts = append(parts, tStr)
			continue
		}
		names := make([]string, 0, len(field.Names))
		for _, n := range field.Names {
			names = append(names, n.Name)
			params = append(params, paramRow{Name: n.Name, Type: tStr, Variadic: isVar})
		}
		parts = append(parts, strings.Join(names, ", ")+" "+tStr)
	}
	return params, strings.Join(parts, ", ")
}

func extractResults(fset *token.FileSet, fl *ast.FieldList) string {
	if fl == nil || len(fl.List) == 0 {
		return ""
	}
	parts := make([]string, 0, len(fl.List))
	totalNames := 0
	for _, field := range fl.List {
		tStr := exprString(fset, field.Type)
		if len(field.Names) == 0 {
			parts = append(parts, tStr)
			totalNames++
		} else {
			names := make([]string, 0, len(field.Names))
			for _, n := range field.Names {
				names = append(names, n.Name)
				totalNames++
			}
			parts = append(parts, strings.Join(names, ", ")+" "+tStr)
		}
	}
	if len(parts) == 1 && totalNames == 1 && len(fl.List[0].Names) == 0 {
		return " " + parts[0]
	}
	return " (" + strings.Join(parts, ", ") + ")"
}

func funcSignature(fset *token.FileSet, name string, fd *ast.FuncType) ([]paramRow, string) {
	params, paramSig := extractParams(fset, fd.Params)
	resSig := extractResults(fset, fd.Results)
	return params, fmt.Sprintf("%s(%s)%s", name, paramSig, resSig)
}

func main() {
	dir := "."
	if len(os.Args) > 1 {
		dir = os.Args[1]
	}
	matches, err := filepath.Glob(filepath.Join(dir, "*.go"))
	if err != nil {
		fmt.Fprintf(os.Stderr, "glob failed: %v\n", err)
		os.Exit(1)
	}
	sort.Strings(matches)

	fset := token.NewFileSet()
	typeMembers := map[string][]memberRow{}
	typeOrder := map[string]string{}
	topLevel := []apiRow{}

	ensureType := func(name string, kind string) {
		if _, exists := typeOrder[name]; !exists {
			typeOrder[name] = kind
		}
		if _, exists := typeMembers[name]; !exists {
			typeMembers[name] = []memberRow{}
		}
	}

	for _, path := range matches {
		if strings.HasSuffix(path, "_test.go") {
			continue
		}
		fileAst, err := parser.ParseFile(fset, path, nil, 0)
		if err != nil {
			fmt.Fprintf(os.Stderr, "parse %s failed: %v\n", path, err)
			os.Exit(1)
		}
		pkgName := fileAst.Name.Name
		for _, decl := range fileAst.Decls {
			switch d := decl.(type) {
			case *ast.GenDecl:
				switch d.Tok {
				case token.TYPE:
					for _, spec := range d.Specs {
						ts := spec.(*ast.TypeSpec)
						if !ast.IsExported(ts.Name.Name) {
							continue
						}
						tName := ts.Name.Name
						switch st := ts.Type.(type) {
						case *ast.StructType:
							ensureType(tName, "struct")
							if st.Fields != nil {
								for _, field := range st.Fields.List {
									if len(field.Names) == 0 {
										continue
									}
									fType := exprString(fset, field.Type)
									for _, n := range field.Names {
										if !ast.IsExported(n.Name) {
											continue
										}
										typeMembers[tName] = append(typeMembers[tName], memberRow{
											Name:      n.Name,
											Signature: n.Name + " " + fType,
											Kind:      "field",
										})
									}
								}
							}
						case *ast.InterfaceType:
							ensureType(tName, "interface")
							if st.Methods != nil {
								for _, m := range st.Methods.List {
									if len(m.Names) == 0 {
										continue
									}
									ft, ok := m.Type.(*ast.FuncType)
									if !ok {
										continue
									}
									for _, n := range m.Names {
										if !ast.IsExported(n.Name) {
											continue
										}
										params, sig := funcSignature(fset, n.Name, ft)
										pList := params
										typeMembers[tName] = append(typeMembers[tName], memberRow{
											Name:       n.Name,
											Signature:  sig,
											Kind:       "method",
											Parameters: &pList,
										})
									}
								}
							}
						default:
							ensureType(tName, exprString(fset, ts.Type))
						}
					}
				case token.CONST, token.VAR:
					declKind := "constant"
					if d.Tok == token.VAR {
						declKind = "var"
					}
					for _, spec := range d.Specs {
						vs := spec.(*ast.ValueSpec)
						vType := exprString(fset, vs.Type)
						for _, n := range vs.Names {
							if !ast.IsExported(n.Name) {
								continue
							}
							sig := declKind + " " + n.Name
							if vType != "" {
								sig += " " + vType
							}
							topLevel = append(topLevel, apiRow{
								Module:     pkgName,
								Type:       nil,
								Name:       n.Name,
								Signature:  sig,
								Kind:       declKind,
								PublicPath: pkgName + "." + n.Name,
							})
						}
					}
				}
			case *ast.FuncDecl:
				if !ast.IsExported(d.Name.Name) {
					continue
				}
				params, sig := funcSignature(fset, d.Name.Name, d.Type)
				pList := params
				if d.Recv != nil && len(d.Recv.List) > 0 {
					recvName := receiverTypeName(d.Recv.List[0].Type)
					if !ast.IsExported(recvName) {
						continue
					}
					ensureType(recvName, "struct")
					recvExpr := exprString(fset, d.Recv.List[0].Type)
					typeMembers[recvName] = append(typeMembers[recvName], memberRow{
						Name:       d.Name.Name,
						Signature:  fmt.Sprintf("(%s) %s", recvExpr, sig),
						Kind:       "method",
						Parameters: &pList,
					})
				} else {
					topLevel = append(topLevel, apiRow{
						Module:     pkgName,
						Type:       nil,
						Name:       d.Name.Name,
						Signature:  "func " + sig,
						Kind:       "function",
						Parameters: &pList,
						PublicPath: pkgName + "." + d.Name.Name,
					})
				}
			}
		}
	}

	typeNames := make([]string, 0, len(typeOrder))
	for name := range typeOrder {
		typeNames = append(typeNames, name)
	}
	sort.Strings(typeNames)

	rows := make([]apiRow, 0, len(typeNames)+len(topLevel))
	for _, name := range typeNames {
		n := name
		members := typeMembers[name]
		sort.Slice(members, func(i, j int) bool {
			if members[i].Kind != members[j].Kind {
				return members[i].Kind < members[j].Kind
			}
			if members[i].Name != members[j].Name {
				return members[i].Name < members[j].Name
			}
			return members[i].Signature < members[j].Signature
		})
		rows = append(rows, apiRow{
			Module:         "ish",
			Type:           &n,
			TypeIdentity:   name,
			TypePublicPath: "ish." + name,
			TypeKind:       typeOrder[name],
			Members:        members,
		})
	}
	sort.Slice(topLevel, func(i, j int) bool {
		if topLevel[i].Name != topLevel[j].Name {
			return topLevel[i].Name < topLevel[j].Name
		}
		return topLevel[i].Signature < topLevel[j].Signature
	})
	rows = append(rows, topLevel...)

	var out bytes.Buffer
	enc := json.NewEncoder(&out)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(rows); err != nil {
		fmt.Fprintf(os.Stderr, "encode failed: %v\n", err)
		os.Exit(1)
	}
	fmt.Print(out.String())
}
