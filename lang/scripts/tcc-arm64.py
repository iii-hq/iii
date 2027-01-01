"""The linker of tcc on arm64 learns the relocations that clang writes: python3 tcc-arm64.py <tcc source folder>"""
import re, sys
p = sys.argv[1] + '/arm64-link.c'; s = open(p).read()
new = {'LDST8': (278, '0xfff', 10), 'LDST16': (284, '0xffe', 9), 'LDST32': (285, '0xffc', 8), 'LDST128': (299, '0xff0', 6)}
names = {k: f'R_AARCH64_{k}_ABS_LO12_NC' for k in new}
new = {k: v for k, v in new.items() if names[k] not in s}
if new:
    at = '        case R_AARCH64_LDST64_ABS_LO12_NC:\n'
    assert s.count(at) == 3
    a, b, c, d = s.split(at); cases = ''.join(f'        case {new[k][0]}: /* {names[k]} */\n' for k in new)
    put = ''.join(f'        case {n}: /* {names[k]} */\n            write32le(ptr, ((read32le(ptr) & 0xffc003ff) | (uint32_t)(val & {mask}) << {shift}));\n            return;\n' for k, (n, mask, shift) in new.items())
    s = a + cases + at + b + cases + at + c + put + at + d
if 'R_AARCH64_PREL32' not in s: print('no PREL32', file=sys.stderr)
open(p, 'w').write(s)
