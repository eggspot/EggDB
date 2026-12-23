# Notices for eggdb-sql

The character set tables in `src/copy/single_byte.rs` and `src/copy/multi_byte.bin` are generated
from the Unicode Consortium's mapping tables, as Python's codecs carry them, and from ICU's
`euc-tw-2014.ucm`, by `scripts/legacy-encodings/generate.py`. The code is our own. The data is
used under the Unicode License, whose text is in [`../eggdb-text/NOTICE.md`](../eggdb-text/NOTICE.md).

The object numbers in `src/pg_catalog/operators.rs` are the ones PostgreSQL gives its built-in
operators, so that clients that know them by number work unchanged. They were checked against
PostgreSQL 17's `pg_operator.dat` (PostgreSQL License). The code is our own.

The parameters in `src/postgresql_settings.txt` carry the names, types, units, ranges, choices and
defaults PostgreSQL 18 gives its settings (`src/backend/utils/misc/guc_tables.c`, PostgreSQL
License), so that `SET`, `SHOW` and `pg_settings` answer as it does. Its descriptions were not
copied. The code is our own.
