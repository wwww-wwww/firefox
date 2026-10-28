#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.

"""Generate Rust FFI bindings for Dawn's webgpu.h and DawnProcTable.

Usage: python3 gfx/dawn/generate_webgpu_sys.py
Writes gfx/wgpu_bindings/src/dawn_sys.rs.
"""

import os
import re

HERE = os.path.dirname(os.path.abspath(__file__))
INCLUDE = os.path.join(HERE, "generated", "include", "dawn")
OUT = os.path.join(HERE, "..", "wgpu_bindings", "src", "dawn_sys.rs")

PRIMS = {
    "void": "c_void",
    "char": "c_char",
    "uint8_t": "u8",
    "uint16_t": "u16",
    "uint32_t": "u32",
    "uint64_t": "u64",
    "int8_t": "i8",
    "int16_t": "i16",
    "int32_t": "i32",
    "int64_t": "i64",
    "size_t": "usize",
    "int": "i32",
    "unsigned": "u32",
    "float": "f32",
    "double": "f64",
}

KEYWORDS = {"type", "ref", "box", "match", "mod", "move", "loop", "in"}


def rust_name(name):
    return name + "_" if name in KEYWORDS else name


def strip_attrs(text):
    text = re.sub(r"\bWGPU_NULLABLE\b", "", text)
    text = re.sub(r"\bWGPU_FUNCTION_ATTRIBUTE\b", "", text)
    text = re.sub(r"\bWGPU_STRUCTURE_ATTRIBUTE\b", "", text)
    text = re.sub(r"\bWGPU_ENUM_ATTRIBUTE\b", "", text)
    text = re.sub(r"\bWGPU_OBJECT_ATTRIBUTE\b", "", text)
    text = re.sub(r"\bstruct\b", "", text)
    return text


def convert_type(ctype, handles):
    """Convert a C type (possibly with pointers) to a Rust type string."""
    ctype = strip_attrs(ctype).strip()
    ctype = re.sub(r"\s+", " ", ctype)
    ptr_levels = []
    # Peel trailing pointers; track constness of the pointee.
    while True:
        m = re.match(r"^(.*?)\s*\*\s*(const)?$", ctype)
        if not m:
            break
        ctype = m.group(1).strip()
        ptr_levels.append(ctype)
    const_pointee = False
    ctype_base = ctype
    if ctype_base.startswith("const "):
        const_pointee = True
        ctype_base = ctype_base[6:].strip()
    if ctype_base.endswith(" const"):
        const_pointee = True
        ctype_base = ctype_base[:-6].strip()
    base = PRIMS.get(ctype_base, ctype_base)
    if base in handles:
        pass
    return base, len(ptr_levels), const_pointee, ctype


def full_type(ctype, handles):
    """Return the Rust type for a C declaration type fragment."""
    s = strip_attrs(ctype).strip()
    s = re.sub(r"\s+", " ", s)
    # Count pointer depth and track const for each level, left to right.
    tokens = re.findall(r"\*|const|[A-Za-z_][A-Za-z_0-9]*", s)
    base_tokens = []
    stars = []  # list of is_const_pointee for each pointer level
    pending_const = False
    seen_star = False
    for tok in tokens:
        if tok == "*":
            seen_star = True
            stars.append(pending_const)
            pending_const = False
        elif tok == "const":
            pending_const = True
        else:
            base_tokens.append(tok)
    if base_tokens and not seen_star:
        pass
    base = " ".join(base_tokens)
    base = PRIMS.get(base, base)
    # `pending_const` before the first star applies to the pointee of level 1.
    # Re-scan to assign const properly: const before '*' qualifies pointee.
    result = base
    consts = []
    cur_const = False
    for tok in tokens:
        if tok == "const":
            cur_const = True
        elif tok == "*":
            consts.append(cur_const)
            cur_const = False
    for is_const in consts:
        result = ("*const " if is_const else "*mut ") + result
    if not consts:
        return result
    return result


def parse_params(params):
    params = params.strip()
    if params in ("", "void"):
        return []
    out = []
    for p in split_top(params):
        p = strip_attrs(p).strip()
        m = re.match(r"^(.*?)([A-Za-z_][A-Za-z_0-9]*)$", p)
        ctype, name = m.group(1), m.group(2)
        out.append((name, ctype))
    return out


def split_top(s):
    parts, depth, cur = [], 0, ""
    for ch in s:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append(cur)
            cur = ""
        else:
            cur += ch
    if cur.strip():
        parts.append(cur)
    return parts


def fn_type(ret, params, handles):
    args = ", ".join(
        "{}: {}".format(rust_name(n), full_type(t, handles)) for n, t in parse_params(params)
    )
    ret = strip_attrs(ret).strip()
    r = "" if ret == "void" else " -> " + full_type(ret, handles)
    return "Option<unsafe extern \"C\" fn({}){}>".format(args, r)


def main():
    text = open(os.path.join(INCLUDE, "webgpu.h")).read()
    # Drop macro INIT blocks and preprocessor noise.
    text = re.sub(r"#define [A-Z_0-9]+_INIT[^\n]*(\\\n[^\n]*)*\n", "", text)

    out = []
    out.append("// This Source Code Form is subject to the terms of the Mozilla Public")
    out.append("// License, v. 2.0. If a copy of the MPL was not distributed with this")
    out.append("// file, You can obtain one at http://mozilla.org/MPL/2.0/.")
    out.append("")
    out.append("//! Generated by gfx/dawn/generate_webgpu_sys.py. Do not edit.")
    out.append("")
    out.append("#![allow(non_camel_case_types, non_upper_case_globals, non_snake_case)]")
    out.append("#![allow(dead_code, clippy::all)]")
    out.append("")
    out.append("use std::os::raw::{c_char, c_void};")
    out.append("")
    out.append("pub type WGPUFlags = u64;")
    out.append("pub type WGPUBool = u32;")
    out.append("pub const WGPU_STRLEN: usize = usize::MAX;")
    out.append("")

    handles = set(re.findall(r"typedef struct (WGPU\w+)Impl\*\s+(WGPU\w+)", text) and
                  [m[1] for m in re.findall(r"typedef struct (WGPU\w+)Impl\*\s+(WGPU\w+)", text)])
    for h in sorted(handles):
        out.append("pub type {} = *mut c_void;".format(h))
    out.append("")

    # Flag typedefs.
    flags = re.findall(r"typedef WGPUFlags (WGPU\w+);", text)
    for f in flags:
        out.append("pub type {} = u64;".format(f))
    out.append("")
    for m in re.finditer(r"static const (WGPU\w+) (WGPU\w+) = (0x[0-9A-Fa-f]+|\d+);", text):
        out.append("pub const {}: u64 = {};".format(m.group(2), m.group(3)))
    out.append("")

    # Enums.
    for m in re.finditer(r"typedef enum (WGPU\w+) \{(.*?)\} (WGPU\w+)", text, re.S):
        name = m.group(1)
        out.append("pub type {} = u32;".format(name))
        for em in re.finditer(r"(WGPU\w+)\s*=\s*(0x[0-9A-Fa-f]+|\d+)", m.group(2)):
            out.append("pub const {}: u32 = {};".format(em.group(1), em.group(2)))
    out.append("")

    # Callbacks and proc typedefs (function pointer types).
    for m in re.finditer(
        r"typedef\s+(?:WGPU_NULLABLE\s+)?([^;(]*?)\s*\(\*(WGPU\w+)\)\((.*?)\)\s*WGPU_FUNCTION_ATTRIBUTE;",
        text,
        re.S,
    ):
        ret, name, params = m.group(1), m.group(2), m.group(3)
        out.append("pub type {} = {};".format(name, fn_type(ret, params, handles)))
    out.append("")

    # Structs.
    for m in re.finditer(r"typedef struct (WGPU\w+) \{(.*?)\} (WGPU\w+)", text, re.S):
        name = m.group(1)
        if name.endswith("Impl"):
            continue
        out.append("#[repr(C)]")
        out.append("#[derive(Clone, Copy)]")
        out.append("pub struct {} {{".format(name))
        for line in m.group(2).split(";"):
            line = strip_attrs(line).strip()
            if not line:
                continue
            fm = re.match(r"^(.*?)([A-Za-z_][A-Za-z_0-9]*)$", line)
            ctype, fname = fm.group(1), fm.group(2)
            out.append("    pub {}: {},".format(rust_name(fname), full_type(ctype, handles)))
        out.append("}")
        out.append("")

    # Free functions are reached through DawnProcTable, not linked directly.
    proc = open(os.path.join(INCLUDE, "dawn_proc_table.h")).read()
    out.append("#[repr(C)]")
    out.append("#[derive(Clone, Copy)]")
    out.append("pub struct DawnProcTable {")
    out.append("    pub version: [u8; 20],")
    for m in re.finditer(r"^\s*(WGPUProc\w+) (\w+) = nullptr;", proc, re.M):
        out.append("    pub {}: {},".format(rust_name(m.group(2)), m.group(1)))
    out.append("}")
    out.append("")

    with open(OUT, "w", newline="\n") as f:
        f.write("\n".join(out))
    print("wrote", os.path.normpath(OUT), len(out), "lines")


if __name__ == "__main__":
    main()
