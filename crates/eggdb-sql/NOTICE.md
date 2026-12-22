# Notices for eggdb-sql

The character set tables in `src/copy/single_byte.rs` and `src/copy/multi_byte.bin` are generated
from the Unicode Consortium's mapping tables, as Python's codecs carry them, and from ICU's
`euc-tw-2014.ucm`, by `scripts/legacy-encodings/generate.py`. The code is our own. The data is
used under the Unicode License, whose text is in [`../eggdb-text/NOTICE.md`](../eggdb-text/NOTICE.md).
