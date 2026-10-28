#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.

"""Generate gfx/wgpu_bindings/src/dawn_convert.rs: wgpu-types enum -> WGPU* constant.

Variants are matched by case-insensitive name against the constants in dawn_sys.rs.
Run gfx/dawn/generate_webgpu_sys.py first.
"""

import glob
import os
import re

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..")
SYS = os.path.join(ROOT, "gfx", "wgpu_bindings", "src", "dawn_sys.rs")
OUT = os.path.join(ROOT, "gfx", "wgpu_bindings", "src", "dawn_convert.rs")

# (wgt enum, dawn prefix, rust fn name, fallback expression for unmapped variants)
ENUMS = [
    ("TextureDimension", "WGPUTextureDimension_", "texture_dimension"),
    ("TextureViewDimension", "WGPUTextureViewDimension_", "texture_view_dimension"),
    ("TextureAspect", "WGPUTextureAspect_", "texture_aspect"),
    ("AddressMode", "WGPUAddressMode_", "address_mode"),
    ("FilterMode", "WGPUFilterMode_", "filter_mode"),
    ("MipmapFilterMode", "WGPUMipmapFilterMode_", "mipmap_filter_mode"),
    ("CompareFunction", "WGPUCompareFunction_", "compare_function"),
    ("BlendFactor", "WGPUBlendFactor_", "blend_factor"),
    ("BlendOperation", "WGPUBlendOperation_", "blend_operation"),
    ("StencilOperation", "WGPUStencilOperation_", "stencil_operation"),
    ("PrimitiveTopology", "WGPUPrimitiveTopology_", "primitive_topology"),
    ("FrontFace", "WGPUFrontFace_", "front_face"),
    ("Face", "WGPUCullMode_", "cull_mode_face"),
    ("IndexFormat", "WGPUIndexFormat_", "index_format"),
    ("VertexStepMode", "WGPUVertexStepMode_", "vertex_step_mode"),
    ("VertexFormat", "WGPUVertexFormat_", "vertex_format"),
    ("StoreOp", "WGPUStoreOp_", "store_op"),
    ("BufferBindingType", "WGPUBufferBindingType_", "buffer_binding_type"),
    ("SamplerBindingType", "WGPUSamplerBindingType_", "sampler_binding_type"),
    ("TextureSampleType", "WGPUTextureSampleType_", "texture_sample_type"),
    ("StorageTextureAccess", "WGPUStorageTextureAccess_", "storage_texture_access"),
    ("TextureFormat", "WGPUTextureFormat_", "texture_format"),
]

ALIAS = {
    "D1": "1d", "D2": "2d", "D3": "3d", "D2Array": "2darray",
    "Plane0": "plane0only", "Plane1": "plane1only", "Plane2": "plane2only",
    "NV12": "r8bg8biplanar420unorm", "P010": "r10x6bg10x6biplanar420unorm",
        "Unorm8x4BGRA": "unorm8x4bgra",
    "Noop": "null", "Dx12": "d3d12", "Gl": "opengl",
}


# Enums with data-carrying variants, converted by hand below.
CUSTOM = {"BufferBindingType", "TextureSampleType"}


def read_all(pattern):
    text = ""
    for f in glob.glob(os.path.join(ROOT, pattern), recursive=True):
        text += open(f, encoding="utf-8").read() + "\n"
    return text


def strip_attributes(text):
    """Removes `#[...]` attributes, tolerating nested brackets."""
    out = []
    i = 0
    while i < len(text):
        if text.startswith("#[", i):
            depth = 0
            while i < len(text):
                if text[i] == "[":
                    depth += 1
                elif text[i] == "]":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                i += 1
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def variants(src, name):
    m = re.search(r"pub enum %s\s*\{(.*?)\n\}" % name, src, re.S)
    if not m:
        raise SystemExit("enum not found: " + name)
    body = re.sub(r"///.*", "", m.group(1))
    body = re.sub(r"//.*", "", body)
    body = strip_attributes(body)
    out = []
    depth = 0
    cur = ""
    for ch in body:
        if ch in "{(":
            depth += 1
        elif ch in "})":
            depth -= 1
        if ch == "," and depth == 0:
            out.append(cur)
            cur = ""
        else:
            cur += ch
    out.append(cur)
    res = []
    for part in out:
        mm = re.match(r"\s*([A-Za-z0-9_]+)", part)
        if mm:
            res.append(mm.group(1))
    return res


CUSTOM_CODE = """pub fn buffer_binding_type(v: wgt::BufferBindingType) -> u32 {
    match v {
        wgt::BufferBindingType::Uniform => WGPUBufferBindingType_Uniform,
        wgt::BufferBindingType::Storage { read_only: false } => WGPUBufferBindingType_Storage,
        wgt::BufferBindingType::Storage { read_only: true } => WGPUBufferBindingType_ReadOnlyStorage,
    }
}

pub fn texture_sample_type(v: wgt::TextureSampleType) -> u32 {
    match v {
        wgt::TextureSampleType::Float { filterable: true } => WGPUTextureSampleType_Float,
        wgt::TextureSampleType::Float { filterable: false } => WGPUTextureSampleType_UnfilterableFloat,
        wgt::TextureSampleType::Depth => WGPUTextureSampleType_Depth,
        wgt::TextureSampleType::Sint => WGPUTextureSampleType_Sint,
        wgt::TextureSampleType::Uint => WGPUTextureSampleType_Uint,
    }
}
"""


def main():
    wgt = read_all("third_party/rust/wgpu-types/src/**/*.rs") + read_all(
        "third_party/rust/naga-types/src/lib.rs"
    )
    sys_src = open(SYS, encoding="utf-8").read()
    out = [
        "// This Source Code Form is subject to the terms of the Mozilla Public",
        "// License, v. 2.0. If a copy of the MPL was not distributed with this",
        "// file, You can obtain one at http://mozilla.org/MPL/2.0/.",
        "",
        "//! Generated by gfx/dawn/generate_enum_convert.py. Do not edit.",
        "",
        "use crate::dawn_sys::*;",
        "",
    ]
    for wname, prefix, fname in ENUMS:
        if wname in CUSTOM:
            continue
        consts = re.findall(r"pub const (%s\w+): u32" % prefix, sys_src)
        by_norm = {c[len(prefix):].lower(): c for c in consts}
        vs = variants(wgt, wname)
        arms = []
        for v in vs:
            if v == "Astc" and wname == "TextureFormat":
                continue
            key = ALIAS.get(v, v).lower()
            c = by_norm.get(key)
            if c is None:
                print("unmapped", wname, v)
                c = prefix + "Undefined"
                if c not in consts:
                    c = consts[0]
            arms.append("        wgt::{}::{} => {},".format(wname, v, c))
        if wname == "TextureFormat":
            arms.append("        wgt::TextureFormat::Astc { block, channel } => astc_format(block, channel),")
        out.append("pub fn {}(v: wgt::{}) -> u32 {{".format(fname, wname))
        out.append("    match v {")
        out.extend(arms)
        out.append("    }")
        out.append("}")
        out.append("")
    out.append(CUSTOM_CODE)
    # ASTC.
    blocks = variants(wgt, "AstcBlock")
    out.append("fn astc_format(block: wgt::AstcBlock, channel: wgt::AstcChannel) -> u32 {")
    out.append("    let srgb = matches!(channel, wgt::AstcChannel::UnormSrgb);")
    out.append("    match (block, srgb) {")
    for b in blocks:
        dim = b[1:]
        out.append(
            "        (wgt::AstcBlock::{b}, false) => WGPUTextureFormat_ASTC{d}Unorm,".format(b=b, d=dim)
        )
        out.append(
            "        (wgt::AstcBlock::{b}, true) => WGPUTextureFormat_ASTC{d}UnormSrgb,".format(b=b, d=dim)
        )
    out.append("    }")
    out.append("}")
    out.append("")
    with open(OUT, "w", newline="\n") as f:
        f.write("\n".join(out))
    print("wrote", os.path.normpath(OUT))


if __name__ == "__main__":
    main()
