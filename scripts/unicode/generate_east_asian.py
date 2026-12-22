import re
import sys
from pathlib import Path

MAGIC = b"EGGCJK46"
BLOCKS = [
    0x2E80, 0x3400, 0x4E00, 0xF900, 0x20000, 0x2A700, 0x2B740, 0x2B820, 0x2CEB0, 0x2EBF0, 0x2F800, 0x30000, 0x31350,
    0xE000,
]
BLOCK_ORDER = sorted(range(len(BLOCKS)), key=lambda block: BLOCKS[block])
SYLLABLE = 15
FIRST_HANGUL_SYLLABLE = 0xAC00
PINYIN_COMPOUNDS = {"虫": "\uE001", "弞": "\uE002", "銺": "\uE003"}
COMPOUND_RULES = {"&虫<重庆/庆", "&弞<沈阳/阳", "&銺<藏文/文"}


def rules(path, kind, short):
    text = Path(path).read_text(encoding="utf-8")
    alternative = r"\s+alt=['\"]short['\"]" if short else ""
    found = re.search(rf"<collation type=['\"]{kind}['\"]{alternative}\s*>(.*?)</collation>", text, re.S)
    if found is None:
        raise ValueError(f"{path} has no {kind} collation")
    return [line.strip() for line in found.group(1).split("\n")]


def listed_characters(lines):
    order = {}
    for line in lines:
        line = line.removeprefix("&[last regular]")
        found = re.match(r"<(?:\*)?([^<'&\[!/]+?)(?:\s+#.*)?$", line)
        if found is None or "CDATA" in line:
            continue
        for character in found.group(1):
            order.pop(character, None)
            order[character] = True
    return list(order)


def block_of(code):
    return max((block for block in BLOCK_ORDER if BLOCKS[block] <= code), key=lambda block: BLOCKS[block])


def variable_length(value):
    out = bytearray()
    while value >= 0x80:
        out.append((value & 0x7F) | 0x80)
        value >>= 7
    out.append(value)
    return bytes(out)


class Stream:
    def __init__(self):
        self.last = list(BLOCKS)
        self.out = bytearray()

    def character(self, character):
        code = ord(character)
        block = block_of(code)
        delta = code - self.last[block]
        self.last[block] = code
        folded = delta * 2 if delta >= 0 else -delta * 2 - 1
        self.out += variable_length(folded * 16 + block)

    def syllable(self, syllable):
        self.out += variable_length((ord(syllable) - FIRST_HANGUL_SYLLABLE) * 16 + SYLLABLE)


def characters(order):
    stream = Stream()
    for character in order:
        stream.character(character)
    return stream.out


def pinyin(lines):
    compounds = {line.split("#")[0].strip() for line in lines if re.match(r"&.<[^<]", line)}
    if compounds != COMPOUND_RULES:
        raise ValueError(f"the pinyin compounds changed: {compounds}")
    order = []
    for character in listed_characters(lines):
        order.append(character)
        if character in PINYIN_COMPOUNDS:
            order.append(PINYIN_COMPOUNDS[character])
    return order


def korean(lines):
    stream = Stream()
    seen = set()
    for line in lines:
        found = re.match(r"&([가-힣])<<\*?([^<\s#]+)$", line)
        if found is None:
            continue
        stream.syllable(found.group(1))
        for character in found.group(2):
            if character in seen:
                raise ValueError(f"{character} is listed under two syllables")
            seen.add(character)
            stream.character(character)
    return stream.out, len(seen)


def main(chinese, japanese, korean_path, output):
    lists = {
        "pinyin": pinyin(rules(chinese, "pinyin", True)),
        "stroke": listed_characters(rules(chinese, "stroke", True)),
        "zhuyin": listed_characters(rules(chinese, "zhuyin", True)),
        "gb2312han": listed_characters(rules(chinese, "gb2312han", False)),
        "big5han": listed_characters(rules(chinese, "big5han", False)),
        "japanese": listed_characters(rules(japanese, "standard", False)),
    }
    streams = [(name, len(order), characters(order)) for name, order in lists.items()]
    hanja, count = korean(rules(korean_path, "standard", False))
    streams.append(("korean", count, hanja))
    out = bytearray(MAGIC)
    for name, count, stream in streams:
        if count >= 0x7FFF:
            raise ValueError(f"{name} has too many characters")
        print(f"{name}: {count} characters in {len(stream)} bytes")
        out += len(stream).to_bytes(4, "little")
    for _, _, stream in streams:
        out += stream
    Path(output).write_bytes(out)


if __name__ == "__main__":
    main(*sys.argv[1:5])
