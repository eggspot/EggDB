"""Writes crates/eggdb-sql/src/copy/multi_byte.bin, the tables of the East Asian encodings.

Usage: python3 -I generate.py euc-tw-2014.ucm multi_byte.bin

The code points come from the Unicode Consortium's mapping tables as Python's codecs carry
them, and for EUC-TW from ICU's euc-tw-2014.ucm. The layout is described in multi_byte.rs.
"""
import re
import struct
import sys


def decoded(codec, code):
    try:
        text = bytes(code).decode(codec)
    except UnicodeDecodeError:
        return None
    return tuple(map(ord, text))


def encoded(codec, code_point):
    try:
        return chr(code_point).encode(codec)
    except UnicodeEncodeError:
        return None


def single(points):
    return points[0] if points and len(points) == 1 else 0


def shift_jis_of(row, cell):
    lead = row // 2 + (0x81 if row < 62 else 0xC1)
    if row % 2:
        return lead, cell + 0x9F
    return lead, cell + (0x40 if cell < 63 else 0x41)


def packed_table(rows):
    directory, data = b"", b""
    for row in rows:
        used = [at for at, value in enumerate(row) if value]
        if not used:
            directory += struct.pack("<BBHI", 0, 0, 0, 0)
            continue
        first, last = used[0], used[-1]
        cells = row[first:last + 1]
        high = any(value > 0xFFFF for value in cells)
        directory += struct.pack("<BBHI", first, len(cells), int(high), len(data))
        data += b"".join(struct.pack("<H", value & 0xFFFF) for value in cells)
        if high:
            bits = bytearray((len(cells) + 15) // 16 * 2)
            for at, value in enumerate(cells):
                assert value <= 0xFFFF or value >> 16 == 2, hex(value)
                if value > 0xFFFF:
                    bits[at // 8] |= 1 << (at % 8)
            data += bytes(bits)
    return struct.pack("<I", len(rows)) + directory + data


def packed_pairs(pairs):
    return b"".join(struct.pack("<II", left, right) for left, right in pairs)


def number(code):
    return int.from_bytes(bytes(code), "big")


def preferred(codes, codec):
    first = {}
    for code, value in codes:
        first.setdefault(value, number(code))
    chosen = []
    known = {(number(code), value) for code, value in codes}
    for value, code in sorted(first.items()):
        wanted = encoded(codec, value)
        if wanted and number(wanted) != code and (number(wanted), value) in known:
            chosen.append((number(wanted), value))
    return chosen


def main(tw_path, out_path):
    windows_japanese = [[single(decoded("cp932", shift_jis_of(row, cell))) for cell in range(94)] for row in range(120)]
    supplement = [
        [single(decoded("euc_jp", (0x8F, 0xA1 + row, 0xA1 + cell))) for cell in range(94)] for row in range(94)
    ]
    supplement[1][0x43 - 0x21] = 0xFFE4
    basic = {value for row in windows_japanese[:88] for value in row}
    known = basic | {value for row in supplement for value in row}
    extension = []
    for row in range(114, 120):
        for value in windows_japanese[row]:
            if value and value not in extension and (value not in known or value in range(0x2160, 0x2170)):
                extension.append(value)
    roman_small = [value for value in range(0x2170, 0x217A)]
    roman_large = [value for value in range(0x2160, 0x216A)]
    signs = [0xFF07, 0xFF02, 0x3231, 0x2116, 0x2121]
    ideographs = [value for value in extension if value not in roman_small + roman_large + signs and value > 0x33FF]
    ordered = roman_small + roman_large + signs + ideographs
    assert len(ordered) <= 106 and ordered[28 - 2] == 0x4EFC, [hex(value) for value in ordered[24:30]] + [len(ordered)]
    for at, value in enumerate(ordered):
        cell = 82 + at
        supplement[82 + cell // 94][cell % 94] = value

    pairs = []

    def new_japanese(prefix):
        table = []
        for row in range(94):
            cells = []
            for cell in range(94):
                points = decoded("euc_jis_2004", prefix + (0xA1 + row, 0xA1 + cell))
                if points and len(points) == 2:
                    pairs.append(points)
                    cells.append(0xE000 + len(pairs) - 1)
                else:
                    cells.append(single(points))
            table.append(cells)
        return table

    first_plane, second_plane = new_japanese(()), new_japanese((0x8F,))
    chinese = [[single(decoded("gb18030", (lead, trail))) for trail in range(0x40, 0xFF)] for lead in range(0x81, 0xFF)]
    korean = [[single(decoded("cp949", (lead, trail))) for trail in range(0x41, 0xFF)] for lead in range(0x81, 0xFF)]
    taiwanese = [[single(decoded("cp950", (lead, trail))) for trail in range(0x40, 0xFF)] for lead in range(0x81, 0xFF)]

    planes = {}
    for line in open(tw_path, encoding="ascii", errors="replace"):
        found = re.match(r"<U([0-9A-F]+)>\s+((?:\\x[0-9A-F]{2})+)\s+\|([013])", line)
        if not found or found.group(3) == "1":
            continue
        code = bytes.fromhex(found.group(2).replace("\\x", ""))
        if len(code) == 2 and min(code) >= 0xA1:
            plane, row, cell = 1, code[0] - 0xA1, code[1] - 0xA1
        elif len(code) == 4 and code[0] == 0x8E and min(code[1:]) >= 0xA1:
            plane, row, cell = code[1] - 0xA0, code[2] - 0xA1, code[3] - 0xA1
        else:
            continue
        if plane == 1 and len(code) == 4:
            continue
        planes.setdefault(plane, [[0] * 94 for _ in range(94)])[row][cell] = int(found.group(1), 16)
    print("EUC-TW planes", {plane: sum(1 for row in rows for value in row if value) for plane, rows in sorted(planes.items())})

    ranges = []
    for linear in range(39420):
        code = (0x81 + linear // 12600, 0x30 + linear // 1260 % 10, 0x81 + linear // 10 % 126, 0x30 + linear % 10)
        value = single(decoded("gb18030", code))
        if value and ranges and ranges[-1][0] + ranges[-1][2] == linear and ranges[-1][1] + ranges[-1][2] == value:
            ranges[-1][2] += 1
        elif value:
            ranges.append([linear, value, 1])

    def differences(codec, table, first_trail, least):
        found = []
        for row, cells in enumerate(table):
            for cell, value in enumerate(cells):
                code = (0x81 + row, first_trail + cell)
                if min(code) < least:
                    continue
                wanted = single(decoded(codec, code))
                if wanted != value:
                    found.append((number(code), wanted))
        return found

    gbk = differences("gbk", chinese, 0x40, 0x40)
    gb2312 = differences("gb2312", chinese, 0x40, 0xA1)
    euc_kr = [found for found in differences("euc_kr", korean, 0x41, 0xA1) if found[0] != 0xA4D4]

    def table_codes(table, first_trail, changes, least=0x40):
        changed = dict(changes)
        codes = []
        for row, cells in enumerate(table):
            for cell, value in enumerate(cells):
                code = (0x81 + row, first_trail + cell)
                value = changed.get(number(code), value)
                if value and min(code) >= least:
                    codes.append((code, value))
        return codes

    shift_jis_codes = sorted((shift_jis_of(row, cell), value) for row, cells in enumerate(windows_japanese) for cell, value in enumerate(cells) if value)
    euc_jp_codes = [((0xA1 + row, 0xA1 + cell), value) for row, cells in enumerate(windows_japanese[:94]) for cell, value in enumerate(cells) if value]
    euc_jp_codes = [((0x8F, 0xA1 + row, 0xA1 + cell), value) for row, cells in enumerate(supplement) for cell, value in enumerate(cells) if value] + euc_jp_codes
    euc_jp_codes.sort()
    preferences = [
        preferred(shift_jis_codes, "cp932"),
        preferred(euc_jp_codes, "euc_jp"),
        preferred(table_codes(chinese, 0x40, []), "gb18030"),
        preferred(table_codes(chinese, 0x40, gbk), "gbk"),
        preferred(table_codes(chinese, 0x40, gb2312, 0xA1), "gb2312"),
        preferred(table_codes(korean, 0x41, []), "cp949"),
        preferred(table_codes(korean, 0x41, euc_kr, 0xA1), "euc_kr"),
        preferred(table_codes(taiwanese, 0x40, []), "cp950"),
    ]
    johab = []
    for lead in range(0x84, 0xFA):
        for trail in range(0x31, 0xFF):
            value = single(decoded("johab", (lead, trail)))
            if value:
                johab.append(((lead, trail), value))
    print("johab", len(johab))
    jamo = [(number(code), value) for code, value in johab if 0x3130 <= value <= 0x318F and code[0] < 0xD8]
    print("sizes", "gbk", len(gbk), "gb2312", len(gb2312), "euc_kr", len(euc_kr), "ranges", len(ranges), "pairs", len(pairs), "jamo", len(jamo), "preferred", [len(found) for found in preferences])

    sections = [packed_table(table) for table in (windows_japanese, supplement, first_plane, second_plane, chinese, korean, taiwanese)]
    sections += [packed_table(planes.get(plane, [[0] * 94])) for plane in range(1, 17)]
    sections += [packed_pairs(gbk), packed_pairs(gb2312), packed_pairs(euc_kr), packed_pairs(jamo), packed_pairs(pairs)]
    sections.append(b"".join(struct.pack("<III", *found) for found in ranges))
    sections += [packed_pairs(found) for found in preferences]
    header, offset = struct.pack("<I", len(sections)), 4 + 8 * len(sections)
    for section in sections:
        assert len(section) % 4 in (0, 2)
        padded = len(section) + (-len(section)) % 4
        header += struct.pack("<II", offset, len(section))
        offset += padded
    body = b"".join(section + b"\0" * ((-len(section)) % 4) for section in sections)
    with open(out_path, "wb") as out:
        out.write(header + body)
    print("bytes", len(header) + len(body), "sections", len(sections), [len(section) for section in sections])


main(*sys.argv[1:3])
