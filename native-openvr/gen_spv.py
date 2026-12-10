#!/usr/bin/env python3
import pathlib
import struct
import sys
code = pathlib.Path(sys.argv[1]).read_bytes()
words = struct.unpack(f"<{len(code)//4}I", code)
assert words[0] == 0x07230203
print("#pragma once\n#include <cstdint>\nstatic constexpr uint32_t kNativeNv12Spv[] = {")
for i in range(0, len(words), 8):
    print("    " + ", ".join(f"0x{w:08x}u" for w in words[i:i+8]) + ",")
print("};")
