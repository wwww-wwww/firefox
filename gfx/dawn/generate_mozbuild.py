# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this file,
# You can obtain one at http://mozilla.org/MPL/2.0/.

"""Regenerates the gfx/dawn moz.build files from Dawn's GN build files.

Usage: python3 gfx/dawn/generate_mozbuild.py

The vendored tree under gfx/dawn/dawn is a pruned copy of
https://dawn.googlesource.com/dawn at the revision recorded in VENDORING.md.
This script parses the GN source lists from that tree and emits one moz.build
per source directory (mozbuild requires unique source basenames per manifest,
which Dawn's Tint/abseil trees violate), plus a top-level gfx/dawn/moz.build
that links them all together via DIRS.

Only the backends Firefox enables are emitted; source lists whose conditions
mention unsupported features (OpenGL/GLES, SwiftShader, RenderDoc, X11/Wayland
windowing, Android, UWP, ...) are dropped.
"""

import os
import re


ROOT = os.path.dirname(os.path.abspath(__file__))
TREE = os.path.join(ROOT, "dawn")
GENERATED = os.path.join(ROOT, "generated")
MOZ_BUILD = os.path.join(ROOT, "moz.build")

PLATFORMS = ("win", "linux", "macos")
TOOLKIT = {"win": "windows", "linux": "gtk", "macos": "cocoa"}

# Tint platform-specific compilation units and the platforms they build on.
# An empty tuple means the file is built on none of our three platforms.
# (env_other.cc is the non-Windows env implementation, hence linux+macOS.)
TINT_PLATFORM_FILES = {
    "command_posix.cc": ("linux", "macos"),
    "command_windows.cc": ("win",),
    "command_other.cc": (),
    "tmpfile_posix.cc": ("linux", "macos"),
    "tmpfile_windows.cc": ("win",),
    "tmpfile_other.cc": (),
    "env_other.cc": ("linux", "macos"),
    "env_windows.cc": ("win",),
    "executable_file_mac.cc": ("macos",),
    "executable_path_linux.cc": ("linux",),
    "executable_path_windows.cc": ("win",),
    "terminal_posix.cc": ("linux", "macos"),
    "terminal_windows.cc": ("win",),
    "terminal_other.cc": (),
    "styled_text_printer_posix.cc": ("linux", "macos"),
    "styled_text_printer_windows.cc": ("win",),
    "styled_text_printer_other.cc": (),
}


# ---------------------------------------------------------------------------
# GN parsing: extract every `sources` list with its enclosing if-conditions.
# ---------------------------------------------------------------------------

def parse_gn(path):
    results = []  # (conditions_tuple, [files])
    stack = []  # (indent, condition_text)
    in_list = None

    def close_list():
        nonlocal in_list
        if in_list is not None:
            results.append((tuple(c for _, c in stack), in_list))
            in_list = None

    with open(path, encoding="utf-8") as f:
        lines = [l.rstrip("\n") for l in f]

    i = 0
    while i < len(lines):
        raw = lines[i]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            i += 1
            continue

        indent = len(raw) - len(raw.lstrip())

        # `if (cond) {` may span multiple lines; accumulate until the brace.
        if re.match(r"if\s*\(", stripped):
            cond = ""
            j = i
            while True:
                line = lines[j].strip()
                cond += " " + line
                if "{" in line.split("//")[0]:
                    break
                j += 1
            stack.append((indent, cond))
            i = j + 1
            continue

        # Closing brace(s): pop blocks opened at this indent or deeper.
        if stripped.startswith("}"):
            close_list()
            while stack and stack[-1][0] >= indent:
                stack.pop()
            rest = re.sub(r"^\}+\s*", "", stripped)
            m = re.match(r"else\s+(.*)$", rest)
            if m:
                tail = m.group(1).strip()
                if not tail.startswith("if"):
                    stack.append((indent, "ELSE"))
                else:
                    # `else if (cond) {` - the condition may span lines.
                    cond = ""
                    j = i
                    while True:
                        line = re.sub(r"^\}+\s*", "", lines[j]).strip()
                        cond += " " + re.sub(r"^else\s*", "", line)
                        if "{" in line.split("//")[0]:
                            break
                        j += 1
                    stack.append((indent, cond))
                    i = j + 1
                    continue
            i += 1
            continue

        # A list opening on this line (entries follow on later lines).
        if re.match(r"sources\s*\+?=\s*\[\s*$", stripped):
            in_list = []
            i += 1
            continue

        if in_list is not None:
            if "]" in stripped:
                close_list()
            else:
                for entry in re.findall(r'"([^"]*)"', stripped):
                    in_list.append(entry)
            i += 1
            continue

        m = re.match(r"sources\s*\+?=\s*\[(.*?)\]", stripped)
        if m:
            files = re.findall(r'"([^"]*)"', m.group(1))
            results.append((tuple(c for _, c in stack), files))
            i += 1
            continue

        # Multi-line statements we don't care about (deps, configs, ...).
        i += 1

    close_list()
    return results


# ---------------------------------------------------------------------------
# Platform classification of condition tuples.
# ---------------------------------------------------------------------------

def platforms_for_conditions(conditions):
    text = "\n".join(conditions)
    if re.search(r"android|is_ios|chromeos|fuchsia|uwp", text, re.I):
        return ()
    if "dawn_enable_d3d11" in text and "dawn_enable_d3d12" not in text:
        # D3D11 backend is not built for Firefox.
        return ()
    if re.search(r"dawn_enable_(opengl|opengles|desktop_gl)", text):
        return ()
    if re.search(r"webgpu_on_webgpu|spirv_validation|spvtools", text):
        return ()
    if re.search(r"x11|wayland|glfw|swiftshader|renderdoc|perfetto|agility", text, re.I):
        return ()
    plats = set()
    for p in PLATFORMS:
        ok = True
        if "dawn_enable_d3d12" in text or "dawn_enable_d3d11" in text:
            ok = p == "win"
        elif "dawn_enable_metal" in text:
            ok = p == "macos"
        if ok:
            plats.add(p)
    return tuple(sorted(plats))


# ---------------------------------------------------------------------------
# Source collection. All paths are relative to gfx/ (the top manifest dir).
# ---------------------------------------------------------------------------

def rel_to_root(path):
    return os.path.relpath(path, ROOT).replace(os.sep, "/")


class Collector:
    def __init__(self):
        self.sources = {p: set() for p in PLATFORMS}
        self.missing = []

    def add(self, path, conditions=(), force_plats=None):
        # Only compilation units go into the build; headers are found via
        # LOCAL_INCLUDES.
        if not path.endswith((".cpp", ".cc", ".mm")):
            return
        plats = tuple(force_plats) if force_plats is not None else platforms_for_conditions(conditions)
        if not plats:
            return
        if not os.path.exists(path):
            self.missing.append(os.path.relpath(path, ROOT))
            return
        relp = rel_to_root(path)
        for p in plats:
            self.sources[p].add(relp)


def defines_main(path):
    """True if a source file defines a C/C++ `main` entry point.

    abseil ships a few standalone tools (print_hash_of, the gaussian-distribution
    table generator, ...) that each carry their own `main`; they are not part of
    the library and would otherwise collide as duplicate `main` symbols.
    """
    try:
        with open(path, encoding="utf-8", errors="ignore") as fh:
            text = fh.read()
    except OSError:
        return False
    return bool(re.search(r'^(?:int|W32API\s+INT_PTR|APIENTRY)\s+main\s*\(', text, re.M))


def uses_gtest(path):
    """True if a source file includes gtest/gmock (a test or test-support file).

    abseil's test-support units (matchers, test_util, test_common, ...) are not
    named *_test.cc but do include gtest/gmock, so we detect the include
    directly rather than relying on the filename.
    """
    try:
        with open(path, encoding="utf-8", errors="ignore") as fh:
            text = fh.read()
    except OSError:
        return False
    return bool(re.search(r'#include\s+[<\"](?:[^><\"]*/)?(gtest|gmock)/', text))


def collect():
    c = Collector()
    native_dir = os.path.join(TREE, "src", "dawn", "native")

    # --- src/dawn/native: parse the GN source lists. ------------------------
    for conditions, files in parse_gn(os.path.join(native_dir, "BUILD.gn")):
        for f in files:
            if "${" in f or not re.match(r"^[\w./-]+\.(cpp|cc|h|mm)$", f):
                continue  # generated outputs / non-source entries.
            if f.startswith("vulkan/"):
                # Vulkan device backend excluded (see DAWN_ENABLE_BACKEND_VULKAN note).
                continue
            c.add(os.path.join(native_dir, f), conditions)

    # --- src/dawn/common -----------------------------------------------------
    # Platform-specific compilation units (per src/dawn/common/BUILD.gn).
    common_platform_files = {
        "SystemUtils_mac.mm": ("macos",),
        "WindowsUtils.cpp": ("win",),
        "IOSurfaceUtils.cpp": ("macos",),
        "DRMUtils.cpp": ("linux",),
    }
    common_dir = os.path.join(TREE, "src", "dawn", "common")
    for f in sorted(os.listdir(common_dir)):
        fp = os.path.join(common_dir, f)
        if os.path.isfile(fp):
            c.add(fp, force_plats=common_platform_files.get(f))

    # --- src/dawn/platform ----------------------------------------------------
    platform_dir = os.path.join(TREE, "src", "dawn", "platform")
    for name in ("DawnPlatform.cpp", "WorkerThread.cpp", "metrics/HistogramMacros.cpp"):
        c.add(os.path.join(platform_dir, name))

    # --- src/utils -------------------------------------------------------------
    utils_dir = os.path.join(TREE, "src", "utils")
    for f in ("assert.cc", "log.cc", "placeholder.cc"):
        c.add(os.path.join(utils_dir, f))

    # --- Tint library (api + lang + utils; cmd/ and tests excluded). ----------
    for sub in ("api", "lang", "utils"):
        base = os.path.join(TREE, "src", "tint", sub)
        for dirpath, _dirs, filenames in os.walk(base):
            low = os.path.basename(dirpath).lower()
            if "bench" in low or "fuzz" in low:
                continue
            # IR binary is disabled (TINT_BUILD_IR_BINARY=0); its sources need
            # protoc-generated headers we don't build, so exclude the dir.
            # The GLSL validator is disabled (TINT_BUILD_GLSL_VALIDATOR=0) and
            # needs the glslang library, which we don't vendor. The HLSL validator
            # needs the DXC headers at compile time (the D3D12 backend only uses
            # DXC at runtime via dlopen), so it is excluded too.
            rel = os.path.relpath(dirpath, TREE).replace("\\", "/")
            if rel.startswith((
                "src/tint/lang/core/ir/binary",
                "src/tint/lang/glsl/validate",
                "src/tint/lang/hlsl/validate",
                # The whole SPIR-V tree (reader/writer/validate) pulls in
                # spirv-tools (not vendored); not needed for the D3D12-targeted
                # replacement.
                "src/tint/lang/spirv",
            )):
                continue
            for f in sorted(filenames):
                if not (f.endswith(".cc") or f.endswith(".cpp")):
                    continue
                # _test and _bench are excluded below; _fuzz files reference the
                # excluded fuzz Register() symbols (tint::fuzz::*), so drop them.
                if "_test" in f or "_bench" in f or "_fuzz" in f:
                    continue
                # Platform-specific compilation units, gated per their BUILD.gn.
                # "_posix" is linux+macOS, "_windows" is win, "_mac" is macOS.
                # "_other" is the fallback: built on none of our three platforms
                # except env_other.cc, which is the non-Windows env impl.
                if f in TINT_PLATFORM_FILES:
                    c.add(os.path.join(dirpath, f), force_plats=TINT_PLATFORM_FILES[f])
                else:
                    c.add(os.path.join(dirpath, f))

    # --- Generated sources (checked in under generated/). ---------------------
    # Only true autogen outputs live here; files that also exist in the source
    # tree are duplicates already added by the source walks above and would
    # cause duplicate-symbol link errors (e.g. tint/lang/core/enums.cc).
    for gen_dir in ("src/dawn/common", "src/dawn/native", "src/tint"):
        base = os.path.join(GENERATED, *gen_dir.split("/"))
        src_root = os.path.join(TREE, *gen_dir.split("/"))
        if not os.path.isdir(base):
            continue
        for dirpath, _dirs, filenames in os.walk(base):
            low = os.path.basename(dirpath).lower()
            if "bench" in low:
                continue
            src_dir = os.path.join(src_root, os.path.relpath(dirpath, base))
            for f in sorted(filenames):
                if not (f.endswith(".cc") or f.endswith(".cpp")):
                    continue
                if "_test" in f:
                    continue
                if os.path.exists(os.path.join(src_dir, f)):
                    continue  # duplicate of a source-tree file
                c.add(os.path.join(dirpath, f))

    # --- abseil-cpp ------------------------------------------------------------
    absl_dir = os.path.join(TREE, "third_party", "abseil-cpp")
    for dirpath, _dirs, filenames in os.walk(absl_dir):
        parts = os.path.relpath(dirpath, absl_dir).split(os.sep)
        if any(
            p.startswith("benchmarks")
            or p == "test"
            or p == "CMake"
            or p.startswith("install_test")
            for p in parts
        ):
            continue
        for f in sorted(filenames):
            if not f.endswith(".cc"):
                continue
            # distribution_test_util.cc is a real (gtest-free) utility that
            # defines InverseNormalSurvival, which the real chi_square.cc needs;
            # it is named like a test file but must be built.
            if f == "distribution_test_util.cc":
                c.add(os.path.join(dirpath, f))
                continue
            # _test and benchmark files need gtest/Google-Benchmark, which we
            # don't build; the dedicated benchmarks/ dirs are already skipped.
            if "_test" in f or "benchmark" in f.lower():
                continue
            # Test-support files (matchers, test_util, test_common, ...) that
            # aren't named *_test include gtest/gmock and must not be built.
            if uses_gtest(os.path.join(dirpath, f)):
                continue
            # Standalone abseil tools carry their own main(); they are not part
            # of the library and would collide as duplicate main symbols.
            if defines_main(os.path.join(dirpath, f)):
                continue
            c.add(os.path.join(dirpath, f))

    # --- The Firefox-owned FFI wrapper -------------------------------------
    # A thin extern "C" surface (dawn_ffi_*) that the Rust bindings crate
    # links against. It lives in its own directory (dawn_ffi/) so the
    # generated per-directory manifest for it carries the same include roots
    # as the rest of Dawn, and is part of the dawn shared library.
    c.add(os.path.join(ROOT, "dawn_ffi", "dawn_ffi.cpp"), force_plats=PLATFORMS)

    return {p: sorted(v) for p, v in c.sources.items()}, c.missing


# ---------------------------------------------------------------------------
# moz.build emission.
# ---------------------------------------------------------------------------

HEADER = (
    "# This file is auto-generated by generate_mozbuild.py. Do not edit.\n"
    "# Regenerate with: python3 gfx/dawn/generate_mozbuild.py\n"
)

LOCAL_INCLUDES = [
    "dawn",
    "dawn/include",
    "dawn/src",
    "dawn/src/dawn/partition_alloc",
    "dawn/third_party/abseil-cpp",
    "dawn/third_party/spirv-headers/include",
    "dawn/third_party/vulkan-headers/include",
    "dawn/third_party/vulkan-utility-libraries/include",
    "generated",
    "generated/include",
    "generated/src",
    "generated/webgpu-headers",
]

COMMON_DEFINES = [
    ("DAWN_ENABLE_BACKEND_NULL", True),
    ("DAWN_HAVE_UTILS_BUILD_CONFIG", 1),
    # The Vulkan *device* backend is not built: D3D12 is the target Windows
    # backend for the WebGPU replacement, and the Vulkan backend's Stream
    # specializations are ill-formed under unified translation units.
    ("TINT_BUILD_FUZZER_VULKAN_SUPPORT", 0),
    # GLSL validator needs the glslang third-party library (not vendored); not
    # required for the WebGPU replacement (WGSL is the primary language).
    ("TINT_BUILD_GLSL_VALIDATOR", 0),
    ("TINT_BUILD_GLSL_WRITER", 1),
    ("TINT_BUILD_HLSL_WRITER", 1),
    ("TINT_BUILD_IR_BINARY", 0),
    ("TINT_BUILD_MSL_WRITER", 1),
    ("TINT_BUILD_NULL_WRITER", 1),
    # SPIR-V import/export is not needed for the D3D12-targeted WebGPU
    # replacement (WGSL->HLSL is the path); the reader/writer pull in the
    # spirv-tools library, which we don't vendor.
    ("TINT_BUILD_SPV_READER", 0),
    ("TINT_BUILD_SPV_WRITER", 0),
    ("TINT_BUILD_WGSL_READER", 1),
    ("TINT_BUILD_WGSL_WRITER", 1),
    ("TINT_ENABLE_IR_DUMPING", 0),
    ("TINT_ENABLE_IR_VALIDATION_ASSERTS", 0),
]


def platform_defines(plat):
    d = {
        "TINT_BUILD_IS_LINUX": int(plat == "linux"),
        "TINT_BUILD_IS_MAC": int(plat == "macos"),
        "TINT_BUILD_IS_WIN": int(plat == "win"),
    }
    if plat == "win":
        d["DAWN_ENABLE_BACKEND_D3D12"] = True
        d["DAWN_USE_WINDOWS_UI"] = True
        # Dawn calls Win32 APIs (CreateEvent etc.) that Firefox's windows.h
        # wrapper marks deleted in non-UNICODE builds; openvr and cairo use
        # the same opt-out for vendored code.
        d["MOZ_DISABLE_WINDOWS_WRAPPER"] = True
        # Load the FXC shader compiler from System32; Firefox does not ship d3dcompiler_47.dll.
        d["DAWN_FORCE_SYSTEM_COMPONENT_LOAD"] = True
        # Compile with DXC (loaded at runtime from dxcompiler.dll, validated
        # with dxil.dll); without this Dawn forces FXC, which is much slower.
        d["DAWN_USE_BUILT_DXC"] = True
    if plat == "macos":
        d["DAWN_ENABLE_BACKEND_METAL"] = True
    return d


def write_defines(f, defines, indent=0):
    pad = "  " * indent
    for name, value in sorted(defines.items()):
        f.write("%sDEFINES['%s'] = %s\n" % (pad, name, "True" if value is True else value))


# NOTE: sources are emitted as plain SOURCES (one translation unit per file),
# not UNIFIED_SOURCES. Dawn/Tint make heavy use of explicit template
# specializations (stream::Stream<T>::Write, tint::core::TypeInfo<T>::info,
# ...); combining several such files into a single unified translation unit
# puts a specialization after its first implicit instantiation, which is
# ill-formed C++ and fails the build. Upstream compiles each file separately.
def write_sources(f, files, var="SOURCES", indent=0):
    pad = "  " * indent
    f.write(pad + "%s += [\n" % var)
    for v in sorted(files, key=lambda s: s.lower()):
        f.write('%s    "%s",\n' % (pad, v))
    f.write(pad + "]\n")


def write_manifest(path, files_by_plat, mandir):
    """Emit one moz.build for a single source directory.

    files_by_plat maps platform -> [filenames in this directory].
    mandir is the manifest's directory relative to gfx/ (include roots are
    resolved relative to it).
    """
    with open(path, "w", encoding="utf-8", newline="\r\n") as f:
        f.write(HEADER + "\n")

        for inc in sorted(LOCAL_INCLUDES, key=lambda s: s.lower()):
            rel = os.path.relpath(os.path.join(ROOT, inc), os.path.join(ROOT, mandir)).replace("\\", "/")
            f.write("LOCAL_INCLUDES += ['%s']\n" % rel)

        write_defines(f, dict(COMMON_DEFINES))

        # src/utils requires DAWN_ENABLE_ASSERTS unless NDEBUG is defined;
        # Firefox only defines NDEBUG in optimized builds.
        f.write("if CONFIG['MOZ_DEBUG']:\n")
        f.write("  DEFINES['DAWN_ENABLE_ASSERTS'] = 1\n")

        for plat in PLATFORMS:
            defs = platform_defines(plat)
            if not defs:
                continue
            f.write("if CONFIG['MOZ_WIDGET_TOOLKIT'] == '%s':\n" % TOOLKIT[plat])
            write_defines(f, defs, indent=1)

        f.write("if CONFIG['MOZ_WIDGET_TOOLKIT'] == 'windows':\n")
        f.write("  CXXFLAGS += ['/wd4063', '/wd4715', '/Zc:preprocessor']\n")
        f.write("  OS_LIBS += ['delayimp', 'dxguid', 'onecore', 'user32']\n")

        # Per-platform sources. Files built on every platform are
        # unconditional; the rest go under their toolkit branch (only one
        # branch is true per build). .mm (ObjC++) files use plain SOURCES
        # because they cannot be unified.
        plats_with_files = [p for p in PLATFORMS if files_by_plat.get(p)]
        common3 = set.intersection(*[set(files_by_plat[p]) for p in plats_with_files]) if len(plats_with_files) == 3 else set()
        if common3:
            mm = [x for x in common3 if x.endswith(".mm")]
            cc = [x for x in common3 if not x.endswith(".mm")]
            if cc:
                write_sources(f, cc)
            if mm:
                write_sources(f, mm, var="SOURCES")

        for plat in PLATFORMS:
            own = sorted(set(files_by_plat.get(plat, ())) - common3, key=lambda s: s.lower())
            if not own:
                continue
            f.write("if CONFIG['MOZ_WIDGET_TOOLKIT'] == '%s':\n" % TOOLKIT[plat])
            mm = [x for x in own if x.endswith(".mm")]
            cc = [x for x in own if not x.endswith(".mm")]
            if cc:
                write_sources(f, cc, indent=1)
            if mm:
                write_sources(f, mm, var="SOURCES", indent=1)

        f.write("\nFINAL_LIBRARY = 'dawn'\n")


def main():
    sources, missing = collect()

    if missing:
        print("WARNING: source files referenced by GN but absent from the "
              "vendored tree:")
        for m in sorted(missing):
            print("  %s" % m)

    # Group compilation units by directory.
    dirs = {}
    for plat in PLATFORMS:
        for f in sources[plat]:
            d = os.path.dirname(f)
            dirs.setdefault(d, {}).setdefault(plat, []).append(os.path.basename(f))

    # Remove stale per-directory manifests from previous runs.
    import glob
    for old in glob.glob(os.path.join(ROOT, "**", "moz.build"), recursive=True):
        if old != MOZ_BUILD and os.path.dirname(old) not in dirs:
            os.remove(old)

    for d in sorted(dirs):
        write_manifest(os.path.join(ROOT, d, "moz.build"), dirs[d], d)

    # Top-level manifest linking all source directories together and
    # declaring the dawn shared library (GeckoSharedLibrary). All per-dir
    # manifests target FINAL_LIBRARY = 'dawn', so their objects link into
    # this shared library (dawn.dll on Windows), keeping Dawn's newer abseil
    # copy self-contained and out of xul.
    #
    # xul reaches the `dawn_ffi_*` C-FFI by linking the import library
    # dawn.lib in (see toolkit/library/moz.build). That is a one-way import
    # (xul -> dawn.dll); the async-completion trampoline calls back through
    # a function pointer registered at init, so dawn.dll never hard-references
    # an xul symbol and no circular import arises.
    with open(MOZ_BUILD, "w", encoding="utf-8", newline="\r\n") as f:
        f.write(HEADER + "\n")
        f.write("with Files('**'):\n")
        f.write('    BUG_COMPONENT = ("Core", "Graphics")\n\n')
        f.write('GeckoSharedLibrary("dawn")\n')
        f.write('SHARED_LIBRARY_NAME = "dawn"\n')
        f.write('SYMBOLS_FILE = "dawn.symbols"\n\n')
        write_sources(f, sorted(dirs, key=lambda s: s.lower()), var="DIRS")

    print("Wrote %d per-directory manifests + top-level %s" % (len(dirs), MOZ_BUILD))
    for plat in PLATFORMS:
        print("%-6s %4d sources" % (plat, len(sources[plat])))


if __name__ == "__main__":
    main()
