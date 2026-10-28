# One-shot migration: rename Dawn/Tint/abseil headers whose basenames collide
# with C/C++ standard headers. On Windows (case-insensitive filesystem) each
# moz.build manifest's source directory is on the compiler include path, so
# e.g. `src/dawn/common/DawnMath.h` was found for `#include <math.h>` and broke
# the MSVC/UCRT system header chain. Renaming removes the shadow entirely.
import os
import re

ROOT = "gfx/dawn"
D = ROOT + "/dawn"

RENAME = [
    ("src/dawn/common/DawnMath.h", "DawnMath.h"),
    ("src/dawn/common/DawnTime.h", "DawnTime.h"),
    ("src/dawn/common/DawnAtomic.h", "DawnAtomic.h"),
    ("src/dawn/common/DawnMutex.h", "DawnMutex.h"),
    ("src/dawn/common/DawnNumeric.h", "DawnNumeric.h"),
    ("src/dawn/native/DawnLimits.h", "DawnLimits.h"),
    ("src/dawn/native/DawnFormat.h", "DawnFormat.h"),
    ("src/utils/dawn_assert.h", "dawn_assert.h"),
    ("src/utils/dawn_numeric.h", "dawn_numeric.h"),
    ("src/utils/dawn_span.h", "dawn_span.h"),
    ("src/tint/lang/core/constant/tint_string.h", "tint_string.h"),
    ("src/tint/lang/core/type/tint_array.h", "tint_array.h"),
    ("src/tint/lang/core/type/tint_atomic.h", "tint_atomic.h"),
    ("src/tint/lang/core/type/tint_string.h", "tint_string.h"),
    ("src/tint/lang/core/type/tint_vector.h", "tint_vector.h"),
    ("src/tint/lang/glsl/writer/common/tint_version.h", "tint_version.h"),
    ("src/tint/lang/wgsl/ast/tint_type_traits.h", "tint_type_traits.h"),
    ("src/tint/lang/wgsl/sem/tint_array.h", "tint_array.h"),
    ("src/tint/utils/containers/tint_map.h", "tint_map.h"),
    ("src/tint/utils/containers/tint_vector.h", "tint_vector.h"),
    ("src/tint/utils/math/tint_hash.h", "tint_hash.h"),
    ("src/tint/utils/math/tint_math.h", "tint_math.h"),
    ("src/tint/utils/text/tint_string.h", "tint_string.h"),
    (
        "third_party/abseil-cpp/absl/debugging/absl_stacktrace.h",
        "absl_stacktrace.h",
    ),
    ("third_party/abseil-cpp/absl/hash/absl_hash.h", "absl_hash.h"),
    ("third_party/abseil-cpp/absl/hash/internal/absl_hash.h", "absl_hash.h"),
    ("third_party/abseil-cpp/absl/strings/absl_charconv.h", "absl_charconv.h"),
    (
        "third_party/abseil-cpp/absl/strings/absl_numbers.h",
        "absl_numbers.h",
    ),
    (
        "third_party/abseil-cpp/absl/strings/absl_string_view.h",
        "absl_string_view.h",
    ),
    (
        "third_party/abseil-cpp/absl/synchronization/absl_mutex.h",
        "absl_mutex.h",
    ),
    ("third_party/abseil-cpp/absl/time/absl_time.h", "absl_time.h"),
    ("third_party/abseil-cpp/absl/types/absl_any.h", "absl_any.h"),
    (
        "third_party/abseil-cpp/absl/types/absl_compare.h",
        "absl_compare.h",
    ),
    (
        "third_party/abseil-cpp/absl/types/absl_optional.h",
        "absl_optional.h",
    ),
    ("third_party/abseil-cpp/absl/types/absl_span.h", "absl_span.h"),
    (
        "third_party/abseil-cpp/absl/types/absl_variant.h",
        "absl_variant.h",
    ),
]

EXTS = (
    ".h",
    ".hpp",
    ".cpp",
    ".cc",
    ".mm",
    ".inc",
    ".py",
    ".jinja",
    ".gn",
    ".gni",
    ".md",
    ".txt",
    ".json",
)


def main():
    # Restore pristine Math.h (drops the temporary UCRT force-include patch,
    # which is no longer needed once the shadow is gone).
    shutil_copy(
        r"C:\Users\build\dawn-staging-py\src\dawn\common\Math.h",
        os.path.join(D, "src/dawn/common/DawnMath.h"),
    )

    subs = []
    for old, new in RENAME:
        parent = os.path.basename(os.path.dirname(old))
        pattern = re.compile(re.escape(parent + "/" + os.path.basename(old)))
        repl = parent + "/" + new
        subs.append((pattern, repl))

    changed = {}
    for root, _dirs, files in os.walk(ROOT):
        for name in files:
            if not name.endswith(EXTS):
                continue
            path = os.path.join(root, name)
            with open(path, "r", encoding="utf-8", errors="surrogateescape") as f:
                text = f.read()
            new_text = text
            for pattern, repl in subs:
                new_text = pattern.sub(repl, new_text)
            if new_text != text:
                with open(
                    path, "w", encoding="utf-8", errors="surrogateescape"
                ) as f:
                    f.write(new_text)
                changed[path] = len(subs)

    for old, _new in RENAME:
        src = os.path.join(D, old)
        dst = os.path.join(os.path.dirname(src), _new)
        if not os.path.exists(src):
            raise SystemExit("missing " + src)
        if os.path.exists(dst):
            raise SystemExit("target exists " + dst)
        os.rename(src, dst)

    print("renamed %d headers" % len(RENAME))
    print("updated %d files" % len(changed))


def shutil_copy(a, b):
    with open(a, "rb") as f:
        data = f.read()
    with open(b, "wb") as f:
        f.write(data)


if __name__ == "__main__":
    main()
