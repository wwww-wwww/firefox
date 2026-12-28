# Vendored: Dawn (Google)

Upstream repository: https://dawn.googlesource.com/dawn
Vendored revision:   1716e88cc9e58398fab5d4473f7f2e858667b677
License:             BSD 3-Clause (see LICENSE-DAWN.txt and dawn/LICENSE)

This directory vendors the subset of Dawn required to build its WebGPU
implementation into Firefox's xul. It is NOT a full upstream checkout; see
below for what was pruned and how the tree is kept in sync.

## Layout
- `dawn/` - pruned copy of the upstream repo at the vendored revision.
- `generated/` - checked-in output of Dawn's code generators (see below).
  Mirrors the upstream gen-dir layout: `src/dawn/native/*_autogen.*`,
  `src/tint/**` (Tint enum/intrinsic tables), `include/dawn/dawn_version.h`,
  `webgpu-headers/webgpu.h`.
- `generate_mozbuild.py` - regenerates `moz.build` from Dawn's GN files.

## Vendored from the main repo (dawn/)
- src/dawn/{common,native,platform,utils,wire,serialization} - the library
  (wire/ and serialization/ are not compiled; kept for completeness)
- src/dawn/partition_alloc - raw_ptr header support (headers only)
- src/tint - Dawn's shader compiler (WGSL -> HLSL/SPIR-V/Metal)
- src/utils - shared utilities (assert/log)
- include/ - public API headers (dawn/native, dawn/platform, webgpu, tint);
  include/dawn/replay pruned (capture/replay not used by Firefox)
- generator/ - build-time code generation (webgpu.h, version, proc tables)

Pruned from the main repo: tests, fuzzers, samples, node/glfw bindings,
replay, emscripten targets, CI/tooling (infra, tools, scripts, docs, etc.).

## Vendored dependencies (dawn/third_party/), at their DEPS-pinned revisions
| dep | pinned rev | note |
|-----|-----------|------|
| webgpu-headers/src | a1dc77409bb2b8bd80540cbf4b8db219e123e909 | generator input (upstream WebGPU C API) |
| vulkan-headers/include | 73814d006638aa00bd553215b054f0f02e457e22 | Vulkan headers for the VK backend |
| spirv-headers | fbf86836a9b1966586faf7be7bb8a6440e156d62 | SPIR-V headers for Tint |
| OpenGL-Registry/api | 6af574a14089ccfee87efe230ebcdd8742859813 | GLES/EGL headers (GLES backend, not built yet) |
| EGL-Registry | e964211ff5f7c2bcada786954a16d5b813379395 | EGL registry data |
| directx-headers/src | 980971e835876dc0cde415e8f9bc646e64667bf7 | D3D headers (non-Windows) |
| abseil-cpp | af5aede14a0b4013be6890148d34e0fd7b1fac69 | C++ abstractions used by Dawn |

Not vendored: glslang (test-only use), vulkan-loader (Dawn dlopens the system
Vulkan loader at runtime; only headers are needed), ANGLE and
directx-shader-compiler (see "Backends" below).

## Backends built for Firefox
Per platform, from `moz.build` (generated):
- Windows: D3D12 + Vulkan + Null. The D3D12 backend loads dxcompiler.dll at
  runtime (no DAWN_USE_BUILT_DXC); it searches the standard system/SDK
  locations plus any path Dawn is told to look in.
- Linux:    Vulkan + Null.
- macOS:    Metal + Vulkan + Null (.mm sources, plain SOURCES).

Disabled relative to upstream defaults (and why):
- D3D11 backend - legacy; D3D12 covers Windows.
- OpenGL/GLES backends - need ANGLE on Windows and the generated GL loader;
  not required for WebGPU-on-Dawn v1.
- SPIR-V validation (spirv-tools) - large dep; runtime toggle exists, we
  compile it out.
- Vulkan validation layers, SwiftShader, RenderDoc, Perfetto tracing,
  X11/Wayland/GLFW windowing, Android/UWP/iOS paths, webgpu-on-webgpu debug
  backend - not applicable to Firefox.

## Code generation (run when updating the vendored revision)
All outputs are checked in under `generated/`; they are NOT regenerated at
Firefox build time. To regenerate after a Dawn update:

1. Native + public API headers (Python 3, needs jinja2):
   ```
   python -m venv genvenv && genvenv/bin/pip install jinja2 markupsafe
   P=genvenv/bin/python   # or the Windows Scripts/ equivalent
   $P dawn/generator/dawn_json_generator.py \
        --dawn-json dawn/src/dawn/dawn.json \
        --native-json dawn/src/dawn/dawn_native.json \
        --targets native_utils \
        --template-dir dawn/generator/templates \
        --output-dir generated
   $P dawn/generator/dawn_json_generator.py \
        --dawn-json dawn/src/dawn/dawn.json \
        --native-json dawn/src/dawn/dawn_native.json \
        --targets webgpu_headers \
        --template-dir dawn/generator/templates \
        --output-dir generated
   ```
2. Version header (needs a one-liner file with the pinned git hash):
   ```
   printf '%s' <pinned-revision> > .version_file
   $P dawn/generator/dawn_version_generator.py gen \
        --dawn-dir . --version-json dawn/src/dawn/dawn_version.json \
        --version-file .version_file \
        --template-dir dawn/generator/templates \
        --output-dir generated
   ```
3. Tint enum/intrinsic tables (needs a Go >= 1.26 toolchain placed at
   `tools/golang/windows-amd64/bin/go[.exe]` in a FULL upstream checkout,
   i.e. run from the staging clone, not this pruned tree):
   ```
   python3 tools/generate-sources-gn.py <path-to-this>/generated
   ```

## Renamed headers (Windows include-path shadowing)
mozbuild puts each manifest's source directory on the compiler include
path. On case-insensitive filesystems that makes any header whose basename
matches a C/C++ standard header a shadow: `#include <math.h>` from an
MSVC/UCRT system header resolved to Dawn's `src/dawn/common/Math.h` and
broke the system header chain. The affected Dawn/Tint/abseil headers were
renamed (all references updated in-tree):

- `src/dawn/common/`: Math.h->DawnMath.h, Time.h->DawnTime.h,
  Atomic.h->DawnAtomic.h, Mutex.h->DawnMutex.h, Numeric.h->DawnNumeric.h
- `src/dawn/native/`: Limits.h->DawnLimits.h, Format.h->DawnFormat.h
- `src/utils/`: assert.h->dawn_assert.h, numeric.h->dawn_numeric.h,
  span.h->dawn_span.h
- `src/tint/`: constant/string.h, type/{array,atomic,string,vector}.h,
  glsl/writer/common/version.h, wgsl/ast/type_traits.h, wgsl/sem/array.h,
  utils/containers/{map,vector}.h, utils/math/{hash,math}.h,
  utils/text/string.h -> same names prefixed `tint_`
- `third_party/abseil-cpp/absl/`: debugging/stacktrace.h, hash/hash.h,
  hash/internal/hash.h, strings/{charconv,numbers,string_view}.h,
  synchronization/mutex.h, time/time.h, types/{any,compare,optional,
  span,variant}.h -> same names prefixed `absl_`

`rename_shadowed_headers.py` performed the migration; rerun it after a
re-vendor from upstream (before regenerating codegen outputs). Unused
upstream build files (CMake/Bazel, `.nc` nocompile tests) keep their
original names.

## Local changes
- `src/dawn/native/d3d12/PhysicalDeviceD3D12.cpp`: advertise
  `MultiPlanarFormatP010`, needed to import 10-bit video frames. Reapply after a
  re-vendor.

## moz.build
`moz.build` is auto-generated by `generate_mozbuild.py`, which parses the
GN source lists in `dawn/src/dawn/native/BUILD.gn` (and walks Tint/abseil)
and emits per-platform UNIFIED_SOURCES into xul, mirroring how gfx/skia is
built. Regenerate with:

    python3 gfx/dawn/generate_mozbuild.py
