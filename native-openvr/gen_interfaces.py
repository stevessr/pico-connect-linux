#!/usr/bin/env python3
"""Generate typed vtables from Valve OpenVR SDK headers (x86-64 Linux)."""
import pathlib
import re
import sys

tables = {}
for path in sys.argv[2:]:
    src = pathlib.Path(path).read_text()
    for iface in ("IVRSystem", "IVRCompositor", "IVRInput"):
        match = re.search(r"\bclass\s+" + iface + r"\s*\{(.*?)\n\s*};", src, re.S)
        if not match:
            raise ValueError(f"{path}: no {iface}")
        version = re.search(iface + r'_Version\s*=\s*"([\w]+)"', src)[1]
        block = re.sub(r"/\*.*?\*/|//[^\n]*", "", match[1], flags=re.S)
        methods = []
        for method in re.findall(r"virtual\s+([^;]*?)\s*=\s*0\s*;", block, re.S):
            head, args = " ".join(method.split()).split("(", 1)
            fn = re.search(r"\w+$", head.strip())[0]
            ret = head.strip()[:-len(fn)].strip()
            args = re.sub(r"\bVR_[A-Z_]+\s*\([^)]*\)", "", args[:-1])
            args = ", ".join(a.split("=")[0].strip() for a in args.split(","))
            params = re.findall(r"\b(\w+)\s*(?:,|$)", args)
            methods.append((ret, fn, args, params))
        tables.setdefault(version, (iface, methods, path == sys.argv[2]))

if sys.argv[1] == "tags":
    for fn in sorted({m[1] for _, methods, _ in tables.values() for m in methods}):
        print(f"struct {fn}Tag {{}};")
else:
    for version, (iface, methods, current) in tables.items():
        base = f" final : public {iface}" if current else " final"
        decl = "" if current else "virtual "
        override = " override" if current else ""
        print(f"class {version}_impl{base} {{ public:")
        for ret, fn, args, params in methods:
            # Historical ABI definitions are used verbatim by slot/order, and share
            # only explicitly stable argument types with the current API header.
            tail = "" if not params else ", " + ", ".join(params)
            print(f' {decl}{ret} {fn}({args}){override} {{ return call<{fn}Tag, {ret}>("{fn}"{tail}); }}')
        print(f"}} {version}_instance;")
    print("void *select_interface(const char *name) {")
    for version, (iface, _, current) in tables.items():
        ptr = f"static_cast<{iface}*>(&{version}_instance)" if current else f"&{version}_instance"
        print(f' if (!std::strcmp(name,"{version}")) return {ptr};')
    print(" return nullptr;\n}")
