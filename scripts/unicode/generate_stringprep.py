import stringprep
import sys
from pathlib import Path

LAST_CODE_POINT = 0x10FFFF


def is_surrogate(code):
    return 0xD800 <= code <= 0xDFFF


def is_prohibited(character):
    return (
        stringprep.in_table_c12(character)
        or stringprep.in_table_c21_c22(character)
        or stringprep.in_table_c3(character)
        or stringprep.in_table_c4(character)
        or stringprep.in_table_c6(character)
        or stringprep.in_table_c7(character)
        or stringprep.in_table_c8(character)
        or stringprep.in_table_c9(character)
    )


TABLES = [
    ("UNASSIGNED", "Table A.1: code points Unicode 3.2 does not assign.", stringprep.in_table_a1),
    ("MAPPED_TO_NOTHING", "Table B.1: characters a password leaves out.", stringprep.in_table_b1),
    ("OTHER_SPACES", "Table C.1.2: spaces outside ASCII.", stringprep.in_table_c12),
    ("PROHIBITED", "Tables C.1.2, C.2.1, C.2.2, C.3, C.4 and C.6 to C.9.", is_prohibited),
    ("RIGHT_TO_LEFT", "Table D.1: characters written from right to left.", stringprep.in_table_d1),
    ("LEFT_TO_RIGHT", "Table D.2: characters written from left to right.", stringprep.in_table_d2),
]


def ranges(belongs):
    found = []
    for code in range(LAST_CODE_POINT + 1):
        if is_surrogate(code) or not belongs(chr(code)):
            continue
        if found and found[-1][1] == code - 1:
            found[-1][1] = code
        else:
            found.append([code, code])
    return found


def main(output):
    lines = ["//! Tables of RFC 3454, written by `scripts/unicode/generate_stringprep.py`.", ""]
    for name, about, belongs in TABLES:
        rows = ranges(belongs)
        lines.append(f"/// {about}")
        lines.append(f"pub(crate) static {name}: [(u32, u32); {len(rows)}] = [")
        lines.extend(f"    (0x{first:X}, 0x{last:X})," for first, last in rows)
        lines.append("];")
        lines.append("")
    Path(output).write_text("\n".join(lines).rstrip() + "\n", encoding="utf-8")


main(sys.argv[1])
