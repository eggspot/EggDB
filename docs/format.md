# EggDB file format, version 1

This is the specification of EggDB's own file format (D20). The design behind it is D77. Every
release reads every file an earlier release wrote. From v0.2.0 on, a committed sample file
checks that in CI.

Status: the checksum, the superblock, the page header, the free list, the write-ahead log with
checkpoints and recovery, the B+tree pages and the overflow pages are implemented in
`crates/eggdb-storage`. The other sections are specified here first and
implemented by the v0.2.0 items in [roadmap.md](roadmap.md). A section may still change until
v0.2.0 ships, because no file has been released before it. After that, changes follow
"Compatibility" below.

## Conventions
- Every integer is little-endian and unsigned unless stated otherwise.
- **Checksums detect accidental damage, not tampering.** A file crafted on purpose can pass
  them. Such a file must still only ever produce errors, never a crash or a hang (D9). Encrypted
  files detect tampering with their pages too (see "Encrypted pages").
- **Checksums** are CRC-32C (Castagnoli, the reflected polynomial `0x82F63B78`), as RFC 3720
  defines it. That means an initial value of `0xFFFFFFFF` and a final XOR of `0xFFFFFFFF`. The
  check value of `"123456789"` is `0xE3069283`. Processors with CRC instructions compute it
  in hardware: SSE 4.2 on x86-64, the CRC extension on AArch64.
- A **page number** is a `u64`. Its top 16 bits are reserved for a volume number. They are
  written as zero, and a reader refuses any other value. Page `n` starts at byte
  `n × page_size`.
- **Page 0 never names a data page**, because it always holds the first header slot. So `0`
  means "no page" (`NO_PAGE`) in every page pointer.

## File layout
| Bytes | Contents |
|-------|----------|
| 0 – 4095 | header slot 0 |
| 4096 – 8191 | header slot 1 |
| from page `first_data_page` | data pages, free-list pages and log segments, in any order |

- The two header slots always take the first 8 KiB, whatever the page size. With 4 KiB pages,
  pages 0 and 1 are the slots and data starts at page 2. With larger pages, page 0 holds both
  slots and data starts at page 1.
- The page size is a power of two from 4 KiB to 64 KiB (`page_size_log2` from 12 to 16). It is
  chosen at creation (default 4 KiB) and never changes.
- The write-ahead log lives **inside the same file**, as a chain of segments (see "Write-ahead
  log"). A database is one file, with no sidecar log or lock file (D3). One sync of that file
  makes both the log and the data durable.
- The file grows at its end, one page or one log segment at a time. Pages freed inside it go on
  the free list and are reused before it grows.

## Header slots and the superblock
Each slot holds a 512-byte superblock followed by zeros. Updating the header writes the slot
the current superblock is *not* in, with `generation` raised by one, and then syncs the file. A
superblock with an even generation belongs in slot 0, and one with an odd generation in
slot 1. A superblock found in the other slot is refused.

| Offset | Size | Field | Meaning |
|-------:|-----:|-------|---------|
| 0 | 8 | `magic` | `45 67 67 44 42 0D 1A 0A` ("EggDB\r\x1A\n"). The control bytes catch text-mode transfers, as PNG's signature does. |
| 8 | 4 | `checksum` | CRC-32C of bytes 0–7 followed by bytes 12–511 |
| 12 | 2 | `format_version` | 1. A reader refuses 0 and anything newer than it knows. |
| 14 | 1 | `page_size_log2` | 12 to 16 |
| 15 | 1 | `page_reserved_tail` | bytes reserved at the end of every page for its encryption tag: 16 in a file with `SEALED_PAGES`, 0 in every other. A reader refuses anything else. |
| 16 | 8 | `generation` | raised by one on every header update |
| 24 | 8 | `features_compatible` | see "Feature flags" |
| 32 | 8 | `features_read_only_compatible` | see "Feature flags" |
| 40 | 8 | `features_incompatible` | see "Feature flags" |
| 48 | 16 | `file_id` | random at creation. It seeds every page checksum. |
| 64 | 8 | `page_count` | pages in the file, header pages included. At least `first_data_page`. |
| 72 | 8 | `free_list_head` | first free-list page, or 0 |
| 80 | 8 | `free_page_count` | pages on the free list, the free-list pages themselves included. 0 exactly when `free_list_head` is 0. |
| 88 | 8 | `catalog_root` | root page of the catalog tree, or 0 in an empty file |
| 96 | 8 | `checkpoint_lsn` | the log position recovery replays from |
| 104 | 8 | `log_head_page` | first page of the oldest live log segment, or 0 |
| 112 | 8 | `log_head_sequence` | sequence number of that segment |
| 120 | 8 | `clock_high_water` | the highest hybrid-clock stamp handed out as of this header; every commit record carries it too, so after replay it is the last commit's stamp |
| 128 | 4 | `log_segment_pages` | pages per log segment: at least 1, at most 64 MiB of pages, and at least one page plus 8 KiB once the file has a log (default: 64 KiB of pages, at least two) |
| 132 | 4 | reserved | written as zero |
| 136 | 56 | `recycled_segments` | seven first pages of log segments emptied by checkpoints, kept for reuse before the file grows. 0 marks an unused entry. |
| 192 | 8 | `log_sequence_reserved` | the highest log segment sequence number a writer may have used (see "Segment sequences") |
| 200 | 32 | reserved; the consensus hard state lives under the engine's `raft` keys instead (D1036) | written as zero |
| 232 | 16 | `page_key_check` | for a file with `ENCRYPTED_PAGES`, the first 16 bytes of HMAC-SHA256(derived key, "EggDB page key check"); zero otherwise (D187) |
| 248 | 64 | `wrapped_page_key` | for a file with `SEALED_PAGES`, its page key encrypted with the user's key: a 12-byte nonce, the 32-byte key and a 16-byte tag, then 4 zero bytes (see "Encrypted pages"); zero otherwise |
| 312 | 200 | reserved | written as zero |

Every page pointer (`free_list_head`, `catalog_root`, `log_head_page` and the recycled
segments) must be 0 or lie between `first_data_page` and `page_count − 1`. A log segment
starting at `log_head_page` or at a recycled entry must also end within `page_count`, and the
segments at `log_head_page` and the recycled entries must not overlap one another, and
`catalog_root` and `free_list_head` must not lie in any of them. A file with a log needs
`log_sequence_reserved` at least `log_head_sequence`.
`page_count` must be below 2^48 (no volume bits). Opening a file also checks it against the
file's real length. Reserved fields are
written as zero and ignored on read, so a later version can use them behind a feature flag.

**Opening a file:**
1. Read both slots. A slot is *intact* when it has the magic and its checksum holds.
2. Take the intact slot with the higher generation. Two intact slots with the same generation
   refuse the file. If neither is intact, the error is "not a database" when neither slot has
   the magic, and "no valid header" otherwise.
3. Check that slot fully: version, page size, slot parity and pointers. A slot that is intact
   but refused (a newer version, or a superblock in the wrong slot) refuses the whole file.
   The reader never falls back to the older slot, because that would silently open an older
   state of a file a newer release wrote.
4. Check the feature flags against the access asked for.
5. If the other slot has the magic but fails its checksum, report it. A crash during a header
   update looks like that, and so does damage to a synced slot. In the second case the chosen
   superblock is older than the file. Recovery then either replays that older header's log all
   the way to the newest commit, or refuses the file, as "Damage to the newest header slot"
   below says.
6. Opening a file that has a log for writing makes the other slot a copy of the chosen one,
   unless it already is one (every field equal but `generation`): after recovery, it writes the
   chosen superblock with `generation` raised by one, which lands in the other slot, and the
   sync recovery already does before it writes replayed pages in place makes it durable. A
   read-only open writes nothing.

A crash while a slot is being written leaves that slot torn and the other one intact, so the
file opens in the old state or the new one. The superblock fits in the first 512 bytes, one
sector, so once a write has reached that far the slot holds the whole new superblock.

## Feature flags
There are three 64-bit sets, with ext4's rules for a bit a release doesn't know:
- **compatible:** ignored.
- **read-only compatible:** the file may be opened for reading, never for writing.
- **incompatible:** the file is refused.

Anything a later release adds that an older release would get wrong sets a bit in the right
set, so an older release never misreads a newer file. That includes new page types, key schemes
other than 0, compression and encryption. The bits defined so far:

| Set | Bit | Name | Set by |
|-----|----:|------|--------|
| read-only compatible | 0 | `EXPIRING_KEYS` | the first commit that gives a key a time to live (D140). A release without expiring keys would show expired keys and could write a key without removing its deadline, so it may only read the file. The bit stays set. |
| read-only compatible | 1 | `COLLECTION_COUNTS` | the first commit that writes a collection's kept count (D320), which every new collection has. A release without kept counts would write a collection's keys without changing its count, so it may only read the file. The bit stays set. |
| incompatible | 0 | `COMPRESSED_VALUES` | the first commit that writes a value compressed on overflow pages of layout 2 (D171). A release without them would refuse those pages as damaged, so it refuses the file at open instead. The bit stays set. |
| incompatible | 1 | `ENCRYPTED_PAGES` | the data pages are encrypted with AES-256-CTR under a key derived from the user's (D187); the file opens only with that key, checked against `page_key_check` |
| incompatible | 5 | `SEALED_PAGES` | an encrypted file whose pages end in a tag and whose page key is its own (see "Encrypted pages"). A release without it would read the tag as page contents. Set when the file is encrypted, always with `ENCRYPTED_PAGES`. |
| incompatible | 2 | `ZSTD_VALUES` | the first commit that writes a value compressed with Zstandard on overflow pages of layout 3 (D357). The bit stays set. |

## Encrypted pages
An encrypted file has a random 32-byte page key, drawn when the file is made; a copy, a compaction and
a backup draw their own. The header holds it as AES-256-GCM(HKDF-SHA256(user's key, salt "EggDB page
encryption", info "AES-256-GCM page key wrapping")) with the file's `file_id` as associated data, so
changing the user's key writes the two header slots and nothing else.

From the page key, HKDF-SHA256 with the same salt derives the key of AES-256-CTR (info "AES-256-CTR page
key") and the key of the tags (info "HMAC-SHA-256 page tag key"). The bytes between a page's header and
its tag are encrypted; the counter block is the page's `lsn`, its number and the block's index, so no two
page images share a keystream. The tag, a page's last 16 bytes, is HMAC-SHA-256 cut to 16 bytes over the
page's number (8 bytes, little-endian), its type, layout, flags and `lsn`, and the encrypted bytes. A page
whose tag does not fit is refused before it is decrypted, and so is a page without `PAGE_ENCRYPTED` other
than a free-list page, which holds page numbers only. The checksum covers the encrypted page and its tag,
so damage is found without the key. An old image of the same page, put back in its place, still fits: the
tags do not detect a rollback.

In a file with `ENCRYPTED_PAGES` alone, which releases before `SEALED_PAGES` wrote, the user's key takes the
page key's place and pages have no tag. Such a file opens as before; a key change or a compaction rewrites it.

## Pages
Every page except the header slots starts with a 16-byte header:

| Offset | Size | Field | Meaning |
|-------:|-----:|-------|---------|
| 0 | 4 | `checksum` | see below |
| 4 | 1 | `page_type` | see the table below. 0 is never valid, so a page that was never written is refused. |
| 5 | 1 | `layout` | the layout version of this page type |
| 6 | 2 | `flags` | bit 0 (`PAGE_ENCRYPTED`): the bytes after the header are encrypted (D187). A reader refuses any other bit. |
| 8 | 8 | `lsn` | the log position of the last change to the page |

**The checksum** is CRC-32C, computed as
`crc32c_append(crc32c_append(crc32c(file_id), page_number as 8 bytes), page[4..page_size])`.
Mixing the file's identity and the page number into the seed means a page written to the wrong
place, a page from another database, and a torn or damaged page all fail the same check. The
page doesn't store its own number. After the buffer's length, header-slot pages and page
numbers with volume bits set are refused before the checksum is computed.

Two kinds of damage the checksum can't see:
- a page from a copy of the same file (`cp`, a restored backup), which shares its `file_id`;
- a lost write that left an older, intact version of the same page.

The page's `lsn`, checked against the log during recovery, is what catches those.

| `page_type` | Page |
|------------:|------|
| 1 | free-list page: a count, then the numbers of free pages |
| 2 | B+tree inner page |
| 3 | B+tree leaf page |
| 4 | overflow page, holding part of a large value (see "Overflow pages") |
| 5 | first page of a log segment |
| 6 – 15 | reserved for version 1's later items |
| 16 – 255 | reserved for later structures, such as immutable sorted runs and columnar pages, each behind an incompatible feature flag |

The body of each page type is specified by the item that implements it.

### Free-list pages (type 1, layout 1)
| Offset | Size | Field |
|-------:|-----:|-------|
| 16 | 8 | `next`: the next free-list page, or 0 |
| 24 | 4 | `count`: the entries on this page, at most `(page_size − 32) / 8` |
| 28 | 4 | reserved, zero |
| 32 | 8 × `count` | the free pages, as page numbers |

**Validity.** Starting at `free_list_head` and following `next`, the list pages plus their
entries number exactly `free_page_count`. Every number is a data page of the file and appears
once. None is the catalog root or a page of a live or recycled log segment. A list that breaks
any of these rules refuses the open. That includes a list that loops, points outside the file
or disagrees with the count. A crafted list naming other pages in use can't be told apart from
a real one here. `eggdb check` finds it: it checks that every data page below `page_count` is
exactly one of a page reachable from the tree (its tree pages and its values' overflow pages),
a listed free page, a free-list page, or a page of a log segment (the live ones and the
recycled ones). A page with two of these uses refuses the check; a page with none is reported
as leaked, space the file lost track of, which does no harm but is never reused.

**Commits.** A commit never overwrites the committed list:
1. The new list is written to pages that are free in the committed state, or to new pages at
   the end of the file.
2. The old list pages join the new list as free pages.
3. A page freed since the last commit is handed out again only after the commit that frees it.

So a crash before the new superblock is durable finds the old state whole (D78).

## Write-ahead log (item 4 of the v0.2.0 plan)
The log is a chain of segments inside the file (D77, D81). A commit appends a whole image of
every page it writes and a commit record, makes the log durable as its durability mode says,
and only then writes the pages in place. Opening the file replays the committed records since
`checkpoint_lsn`, so a page torn while being overwritten in place is rebuilt from the log.

**Creating the log.** A file is created without a log, so a file that is never changed stays
8 KiB. The first change appends a segment at the end of the file, writes its header, syncs,
and then writes the next superblock with `log_head_page`, `log_head_sequence` (one more than
the larger of the old `log_head_sequence` and `log_sequence_reserved`), `log_sequence_reserved`
(that sequence plus 65,536), `checkpoint_lsn` (the segment's start) and `log_segment_pages`,
and syncs again. A file with no log, such as one written before the log existed, opens as it
is and gets its log the same way. After that the header is written only by checkpoints and by
sequence reservations.

**Segments.** A segment is `log_segment_pages` consecutive pages. A file with a log needs
segments of at least one page plus 8 KiB, so the largest record fits in one; the default is
64 KiB of pages and at least two pages. A file without a log may hold a smaller value, which is
replaced when the log is created. The first 4 KiB block of a segment is its header:

| Offset | Size | Field | Meaning |
|-------:|-----:|-------|---------|
| 0 | 4 | `checksum` | CRC-32C seeded like a page's (`file_id`, then the page number), over bytes 4–4095 only |
| 4 | 1 | `page_type` | 5 |
| 5 | 1 | `layout` | 1 |
| 6 | 2 | `flags` | 0 |
| 8 | 8 | `start_lsn` | the LSN of the segment's byte 4096 |
| 16 | 8 | `sequence` | above the previous segment's, and exactly the sequence the link to it names |
| 24 | 4072 | reserved | zero |

Records follow from byte 4096. The checksum covers only the header block, because records are
appended to the rest of the segment after it is written.

**Positions.** An LSN is a byte position in the logical log: byte `o` (from 4096) of a segment
is LSN `start_lsn + o − 4096`, and the next segment starts at `start_lsn + segment bytes −
4096`. A page's header `lsn` is the LSN of the record that logged it.

**Records.** Each record is a 10-byte frame and a payload:

| Offset | Size | Field |
|-------:|-----:|-------|
| 0 | 4 | CRC-32C of bytes 4 to the end of the payload, seeded with `crc32c_append(crc32c_append(crc32c(file_id), sequence), lsn)`: the segment's sequence and then the record's own LSN, 8 bytes each |
| 4 | 4 | payload length |
| 8 | 1 | type |
| 9 | 1 | flags: 0. Bit 0 is reserved for a consensus term and index as varints after the frame (M15), so they take no bytes when standalone. A reader refuses any other value. |

| Type | Record | Payload |
|-----:|--------|---------|
| 1 | batch | `durable_lsn` (8): the LSN up to which the log was known to be synced when this flush was written |
| 2 | pad | zeros up to the end of the 4 KiB block |
| 3 | page image | the page number (8) and the whole page as it is written in place, its own checksum included |
| 4 | commit | the commit stamp (8; 0 for a commit made below the transaction layer), then `page_count`, `free_list_head`, `free_page_count`, `catalog_root`, `clock_high_water` and the three feature sets (8 each) |
| 5 | link | the next segment's first page (8), the page count once it exists, or 0 for a recycled segment (8), and the next segment's sequence (8) |

- A record never spans segments, and never starts in the last 9 bytes of a 4 KiB block; those
  bytes are zero and skipped. A pad never crosses the end of its block.
- Mixing the LSN into the seed means a record copied or misdirected to another position, even
  within its segment, fails its check.
- A reader checks the type, the flags and the payload length the type requires (batch 8, page
  image 8 plus a page, commit 72, link 24, pad at most the rest of its block) before computing
  the checksum, so no crafted length makes it checksum more than one record's bytes.
- **Flushes:** each commit is one flush. It starts at a block boundary with a batch record, and
  ends with a pad to the end of its block, so a block that has been synced is never rewritten.
  The one exception is the first flush after opening a log whose last commit was not followed
  by its pad (see "Resuming"): that flush starts with a link record where the commit ended.
  The images of a transaction come before its commit record, and images after the last commit
  record belong to no commit.
- **Growing:** when a record would leave less room than a link record before the segment's
  end, a link record names the next segment, and the flush continues there after a batch
  record. A flush whose pad would reach the segment's end ends with a link instead. The next
  segment is an unused entry of `recycled_segments`, whose link carries a page count of 0, or a
  new segment at the end of the file, whose link carries the page count that ends it. The
  writer takes the first unused recycled entry, except while the records its flush still has to
  write might not fit in the unused recycled segments: then it takes a new segment at the end,
  so a flush longer than the recycled segments ends in one of them, and the checkpoint after it
  can cut the new segments off the file (see "Checkpoints"). Recovery accepts either kind at any
  link; it learns the file's growth from link records and needs no free list.
- **Torn tail or corruption:** the log ends at the first record that fails its checks. That is
  a torn tail, and the file opens at the last commit before it, unless a valid batch record at
  a later block boundary of the same segment carries a `durable_lsn` above the bad record's
  LSN. Then the bad record had been synced, and the open fails with "the log is damaged" and
  the segment and offset (Alagappan et al., FAST'18). A segment named by a link whose header
  is wrong ends the log the same way. These are damage too, and refuse the open the same way:
  - a page image whose own page checksum fails, or that names a header slot, a page outside
    the file or a page of the log;
  - a link whose sequence is not above its segment's or is above `log_sequence_reserved`, that
    names a segment overlapping one the log already went through, or whose page count is 0
    for a segment that is not an unused entry of `recycled_segments`, or otherwise is not
    exactly the end of the segment it names, starting at or after the header's `page_count`
    and overlapping no recycled segment;
  - a segment named by a link whose header carries a sequence above `log_sequence_reserved`;
  - a commit record whose fields the superblock would refuse, whose page count is below the
    header's, or whose page count is more than the file's real length in pages plus the number
    of committed page images. Every page a commit adds is logged as an image, so a valid log
    can't claim more; this stops a crafted record from growing the file.
- **Features:** the feature flags of the last commit record are checked against the access
  asked for before anything is written, so a release never changes a file it would refuse.
- **Resuming:** after replaying, appends continue at the block after the last commit. If any
  byte after that point in its segment is not zero (records of a flush that never completed),
  the next flush starts with a link to a fresh segment instead, so those records can never be
  read as part of the log. Opening for writing first sets the file to the replayed page count
  and always syncs, which also makes the replayed records durable before any page is written
  in place from them, and before a later batch record claims they are durable.
- **Truncation:** checkpoints truncate the head by moving `log_head_page` and
  `checkpoint_lsn` (see "Checkpoints"). Records a crash left after the end of the log are cut
  off by a link to a fresh segment, as above.
- **Failed syncs:** a failed sync is never retried. The database stops accepting writes and
  recovers from the durable state (D59).

**Segment sequences.** No segment sequence number is ever used twice, so a record left in a
recycled segment by an older use, or by a flush a crash cut off, never passes its checksum
under the segment's new sequence (D84):
- A writer that opens the file starts at `log_sequence_reserved + 1`, since any sequence up to
  it may have been written before a crash.
- Before it writes anything that uses a sequence above `log_sequence_reserved`, a link
  included, it writes the next superblock with only `generation` raised and
  `log_sequence_reserved` set to that sequence plus 65,536, and syncs.
- A checkpoint sets `log_sequence_reserved` to the larger of the old value and the highest
  sequence used so far, plus 65,536, and after it the writer continues above the old value. So
  every segment started after a header update carries a sequence the header before it never
  reserved.
- So every sequence in the file is at most the newest durable header's `log_sequence_reserved`,
  and a link or segment header above the header's value shows that the header is older than
  the log: the newer slot was damaged after it was synced. The open is refused.

**Damage to the newest header slot.** If the newest slot is damaged after it was synced, the
older slot is chosen (see "Opening a file"). Its log was not overwritten by anything it cannot
detect: a recycled segment reused since then, its own head included, carries a sequence above
its reservation or not its head sequence, and segments a checkpoint gave to the free list are
never left in an older slot's log, because such a checkpoint writes its superblock to both
slots (step 4 below).

The guarantee: when the newest slot is damaged after it was synced, the open either replays to
the newest commit or is refused, except in the one window left below. Two double faults, each a
crash followed later by that damage, used to break it; step 6 of "Opening a file" closes the first and narrows the second to the time
before the next open for writing (issue #39, D89):
1. A crash between a freeing checkpoint's two superblock writes left the older slot naming the
   old log, whose segments the newest superblock gives to the free list. Once they were reused
   as data, damage to the newest slot opened the older one, whose log broke at a reused segment
   without a trace: a mix of older and newer pages. Now the open after the crash copies the
   newest superblock to the older slot before any freed page is handed out.
2. A crash in the first flush into a recycled segment (its new header block lost while later
   blocks persist, with no later batch record to prove them durable) left pages newer than the
   older slot's log can explain. Damage to the newest slot before the next superblock write
   opened the older slot with no commits replayed over them. Now the open after the crash
   makes the older slot a copy, which replays the same log as the newest.

Checksums can't tell damage after a sync from a crash (Alagappan et al., FAST'18); detection
beyond this is best-effort. The first window is closed for good, since freed pages are only
reused after an open for writing. The second stays open from the crash to the next open for
writing: damage to the newest slot in that time still opens the older one over newer pages.

## Checkpoints (item 7)
A checkpoint bounds what recovery replays and lets the log's segments be reused. It needs no
uncommitted changes, writes nothing when no log was written since the last one, and runs in
this order:
1. Sync the log, then write every committed page still only in the log (durability `Normal`)
   to its place.
2. Choose the segments to recycle: every segment the log went through before the current one,
   and the unused recycled entries. The seven with the lowest page numbers become the next
   `recycled_segments`. When the others are exactly the last pages of the file, which is what
   a flush longer than the recycled segments leaves, they are cut off: the next superblock's
   `page_count` ends before them. Otherwise they go to the free list: a new free list holding
   them, the old entries and the old list pages is written in place, with page checksums and
   `lsn` set to the checkpoint position, to pages free in the committed state or to new pages at
   the end of the file, never over the committed list (as in "Free-list pages").
3. Sync, so every page in place, and the new list, is durable.
4. Write the next superblock: the committed state's fields (and the new free list, if any),
   `checkpoint_lsn` at the log's current append position, `log_head_page` and
   `log_head_sequence` naming the current segment, the new `recycled_segments` and
   `log_sequence_reserved` as "Segment sequences" says. Sync. When step 2 gave segments to the
   free list, write the same superblock again with `generation` raised by one, to the other
   slot, and sync, so no header slot names a log that runs through pages now free. When it cut
   segments off, the other slot still names a log through them, which is harmless while they
   hold log segments or nothing: a new segment written there carries a sequence above that
   slot's reservation, so the older slot is refused rather than misread. So the copy to the
   other slot waits until a page of the cut range is about to hold anything else (a data page
   handed out at the end of the file, or a free-list page), and is written and synced just
   before; any other superblock write in between, and the next open for writing, which always
   makes the older slot a copy, end the wait too. A checkpoint that cuts segments off writes one
   slot and syncs once (D168).
   A checkpoint that cut segments off leaves the file's length as it is: the pages after
   `page_count` hold nothing the header names, the next growth reuses their space, and the
   next open for writing shortens the file to `page_count` pages (a file longer than its
   `page_count` always opens).

The checkpoint position is where the next flush starts. It is usually at a block boundary, but
right after a recovery that found the records of a cut-off flush it is where the last commit
ended, and the next flush starts with a link to a fresh segment. It is never in the last 9
bytes of a block. Recovery starts there.

A crash before step 4's superblock is durable leaves the old header and the old log, which
nothing has overwritten: recycled segments are reused only after the header listing them is
synced. A commit checkpoints automatically after it once the log since the last checkpoint
reaches a configured size (1 MiB by default) or goes through more segments than
`recycled_segments` holds, or when a flush as long as the commit's own would no longer fit in
the rest of the current segment and the unused recycled ones. So the log keeps reusing its
segments instead of growing the file, and a commit whose flush is longer than them takes new
segments in the space the checkpoint after the previous such commit cut off, so the file stops
growing (issue #44, D97). Under
durability `Off` the checkpoint writes the same things without syncing.

## Recovery (item 7)
Recovery is analysis and redo from `checkpoint_lsn`, with no undo pass:
- **No uncommitted page reaches the file.** In v0.2.0 a write transaction's changed pages stay
  in the page cache until its commit record is in the log. A transaction that would need more
  changed pages than the cache holds fails with a readable error. M3's versions in the leaves
  lift that limit.
- **Redo:** the log is read from `checkpoint_lsn` through its links to the end of the last
  whole commit; the images of committed transactions are written in place (or served from the
  log when the file is opened read-only) and the last commit record's fields replace the
  header's. Every page of the log and of the recycled segments is off limits to images.
  Recovery holds two segment buffers and one entry per replayed image, checks the free list
  of the replayed state (reading replayed pages from the log), and writes nothing
  before the replayed state passes every check, so a crash during recovery leaves the same
  log to replay again.
- **A checkpoint** writes the changed pages, syncs, and then writes the next superblock (see
  "Checkpoints").
- **Torn pages:** every change logs the whole page, so a page torn by a crash is rebuilt from
  the log.

## Keys and trees (items 5 and 6)
- **The catalog tree** maps each tree's identity to its root page, its key scheme (a byte) and
  room for partition bounds. Until it exists, the superblock's `catalog_root` names the root
  of the one tree a file holds.
- **Key scheme 0**, the only scheme in v0.2.0, is the raw key compared as unsigned bytes. The
  empty key is a valid key, and the smallest.
- **LSM trees (D170)** are made of B+trees of the same file, so they add no page type. A
  manifest tree names the others: key `d` the delta, keys `r` and a 4-byte big-endian run
  number the runs (a larger number is newer), `n` the next run number (4 bytes, little-endian),
  and `m`, while one is under way, a merge: its target's root and entry count, a resume key (a
  byte `0`, or `1`, a 4-byte length and the key) and the run numbers it merges. A component
  entry is its root page and its entry count, 8 bytes each, little-endian. Each value in a
  component starts with a tag byte: `1` and the value, or `0` alone for a deleted key.
- **Tenant prefix (D20, D1047):** a tenant's key space is `FF 43 4F 4C 00 08`, the tenant's name
  length (2 bytes, big-endian) and its name (UTF-8, 1 to 255 bytes), then the key. The length
  keeps one tenant's range from running into another whose name it begins, and order within a
  tenant is the order of its keys. Files without tenant keys need no feature flag; a release
  before D1047 reads such keys as part of the reserved collections range and never shows them.
- **Prefix truncation:** B+tree pages keep low and high fence keys and store the prefix those
  keys share only once. So an unused prefix costs nothing, and a used one costs about nothing
  per entry.
- **Collections (D139)** are key prefixes in the same tree, not trees of their own. Every key
  that starts with the five bytes `0xff 'C' 'O' 'L' 0x00` belongs to them, and the default key
  space neither shows nor accepts such keys. Below that prefix:

  | Key | Value |
  |-----|-------|
  | prefix, `0x01` | the catalog: a version byte (1) and the next collection number (4 bytes, big-endian) |
  | prefix, `0x02`, name (UTF-8) | the collection: a version byte (1) and its number (4 bytes, big-endian) |
  | prefix, `0x03`, number (4 bytes, big-endian), key | the value stored under `key` in that collection |
  | prefix, `0x04`, stored key | the deadline of a key with a time to live (D140): a version byte (1) and the deadline in microseconds since the Unix epoch (8 bytes, big-endian) |
  | prefix, `0x05`, deadline (8 bytes, big-endian), stored key | empty: the index of keys by deadline, which commits sweep in order |
  | prefix, `0x06`, number (4 bytes, big-endian) | a collection being dropped in steps (D292): a version byte (1) and its last name (UTF-8), kept until every `0x03` key of that number is gone |
  | prefix, `0x07`, number (4 bytes, big-endian) | the collection's kept count (D320): a version byte (1), then its `0x03` keys, their bytes without the ten-byte prefix, and their values' bytes (8 bytes each, big-endian) |

  Numbers start at 1 and are never reused, so a key of a dropped collection can never be read
  as a key of a later one. A drop removes the name record and writes the `0x06` mark in one
  commit, then removes the collection's keys in commits of up to 512 and the mark with the last
  of them; every commit removes up to 32 keys of a marked number, so a crash between steps only
  delays the rest. A release before D292 ignores the mark and leaves the keys, which no read
  ever sees. The `0x07` count is written with the collection and changed by the commit of every
  write to its `0x03` keys, so it always equals what a scan of the stored keys (expired ones
  included, until the sweep removes them) would count; a drop removes it in its first commit.
  A collection made before D320 has none, and is counted once from its keys, then kept.
  `Database::check` (`eggdb check`) reads every kept count and compares it with a scan of the
  collection's stored keys in the same snapshot: a count that is damaged or differs is `Corrupt`,
  naming the collection and both figures. The first
  commit that writes a count sets the read-only-compatible feature `COLLECTION_COUNTS`, so a
  release before D320, which would change keys without their count, only reads the file. A count
  record with a version above 1 is refused as written by a newer release; one of any other
  length than 25 bytes is damage. The *stored key* of `0x04` and `0x05` is the key as the tree holds it:
  a default key space key as it is, a collection's key with its `0x03` prefix and number. A key
  is expired once the transaction's time, the clock or the last commit's stamp, whichever is
  later, has reached its deadline; the two records and the key are written and removed
  together. A deadline record with a version above 1 is refused as written by a newer release;
  any other that is not nine bytes is damage. A record with a version above 1 is refused as written by a newer
  release; any other record that is not five bytes is damage. Files without collections hold
  none of these keys, so the layout needs no feature flag: a v0.2.0 file opens unchanged and
  takes collections, and a release before collections reads such a file and shows these keys as
  ordinary keys of its one key space.
- **Consensus state** (D1036): a file that is a node of a cluster keeps its Raft state under the
  engine's reserved prefix `FF 43 4F 4C 00 7F` followed by `raft 00`: `state` holds the term
  (8 bytes, big-endian), a vote flag (1) and the vote (8); `snapshot` holds the last snapshot's
  index and term (8 each) and its configuration (the database itself is the snapshot's state);
  `log 00` followed by an index (8, big-endian) holds that entry's term (8), its kind (0 a
  command, 1 a configuration) and its command. A configuration is a voter count (4) and the
  voters (8 each), then the same for the outgoing voters of a joint configuration (D1037). They are written in one durable
  commit per batch of changes, the snapshot first, so the log after a snapshot is always
  contiguous; a reader refuses a gap as damage. A file that never joined a cluster holds none.
  These writes are the file's own: they are never captured as replication batches, archived or
  sent to change data capture.
- **Cluster metadata** (D1039): under the same prefix, `cluster 00 map` holds the shard map
  (version 1, the epoch, the strategy and every shard with its owner and pinned region),
  `cluster 00 next-transaction` the last cross-shard transaction id handed out (8 bytes,
  big-endian), `cluster 00 decision 00` followed by a transaction id (8) its decision (1
  commit, 2 abort), and `cluster 00 feature-level` the cluster's feature level (4 bytes,
  big-endian; 1 when absent, D1049). Unlike the consensus keys these are ordinary writes, replicated to every
  voter through the log.

### B+tree pages (types 2 and 3, layout 1)
A tree is a B+tree (D77, D82): values live in leaf pages (type 3), and inner pages (type 2)
hold separator keys and child page numbers. Both types share one layout. After the 16-byte
page header comes a 32-byte tree header:

| Offset | Size | Field | Meaning |
|-------:|-----:|-------|---------|
| 16 | 2 | `count` | entries on the page: slots in the slot array |
| 18 | 2 | `prefix_len` | bytes every key on the page starts with, stored once: exactly the longest common prefix of the two fence keys, and 0 without a high fence key |
| 20 | 2 | `low_len` | length of the low fence key |
| 22 | 2 | `high_len` | length of the high fence key; 0 means the page has no upper bound |
| 24 | 1 | `level` | 0 for a leaf; a child is exactly one level below its parent. Below 48. |
| 25 | 3 | reserved | zero |
| 28 | 4 | `cell_start` | byte offset where the cell area starts, at most the page size |
| 32 | 8 | `right_child` | inner pages: the child holding the keys from the last separator up to the high fence key. Leaves: 0. |
| 40 | 4 | `garbage` | bytes in the cell area that no slot points to, left by replaced values |
| 44 | 4 | reserved | zero |
| 48 | | fence keys | the prefix (`prefix_len` bytes), the rest of the low fence key (`low_len − prefix_len`), the rest of the high fence key (`high_len − prefix_len`, none without one) |
| after them | 2 × `count` | slot array | the byte offset of each entry's cell, in increasing key order |

Free space runs from the end of the slot array to `cell_start`; the cells fill the rest of the
page to its end, in any order. A cell stores its key without the page's prefix:

| Page | Cell |
|------|------|
| leaf | key length (2), value length (2), key, value |
| inner | key length (2), child page number (8), key |

- **Key ranges.** A page holds the keys from its low fence key (included) up to its high fence
  key (excluded). Inner entry *i* names the child for keys below its separator and at or
  above the previous separator (or the page's low fence key); `right_child` takes the rest.
  So a child's fence keys are exactly the bounds its parent gives it. The root has an empty
  low fence key and no high fence key, and its page number never changes: a root split moves
  its entries into two new pages and turns it into an inner page one level up.
- **Separators.** A leaf split separates the halves by the shortest key above the last key of
  the left half and at most the first key of the right half: the first key of the right
  half, cut one byte after where it first differs from the last key of the left. An inner
  split moves its middle separator up.
- **Limits.** A key is at most `page_size / 8` bytes, and a key and value stored together in a
  leaf at most `3 × page_size / 16 − 18` bytes, so four of the largest entries and two of the
  longest fence keys fill a leaf exactly (512 and 750 bytes with 4 KiB pages; 8,192 and 12,270
  with 64 KiB pages). A longer key is refused with an error. A value too long to be stored
  beside its key goes to overflow pages (see "Overflow pages"), and its cell holds a 16-byte
  reference instead: the value length field is then `0x8010`, its top bit set and its low 15
  bits the reference's length.
- **Validity.** A reader refuses a page that breaks any of these rules: a type that does not
  match its level (type 3 exactly at level 0), a layout other than 1, a level of 48 or more,
  reserved bytes that are not zero, `right_child` of 0 on an inner page or not 0 on a leaf,
  a fence key longer than the key limit, a `prefix_len` that is not the fence keys' common
  prefix, fence keys out of order, a slot array that overlaps the cells, a slot pointing
  outside the cell area, a cell running past the page end, cells that overlap, cell bytes and
  `garbage` that don't add up to the cell area, keys not strictly increasing, keys outside the
  fence keys (an inner page's separators must be strictly above its low fence key), sizes
  over the limits, a value length with its top bit set and any other low bits than 16, a
  reference whose value length is 0 or above 2^30 or whose first page is 0, and a child page
  number of 0. Each
  step down the tree also checks that the child is one level below its parent and that the
  key sought lies within the child's fence keys, which bounds every walk by the root's level.
  `eggdb check` also checks that every child's fence keys equal the bounds its parent gives
  it. Siblings' key ranges never overlap and are never empty, so no two children get the same
  bounds, and a page reached twice (a cycle or a shared child) fails that check.
- **An inner page may hold no separators**, only `right_child`: the fallback of an inner split
  can leave one, and the format allows it.
- **Deletes and merges (D83).** A page may hold any number of entries, none included: a
  delete removes the entry's slot and counts its cell as `garbage`, and a page left under a
  quarter full is merged with the page beside it under the same parent only when the two fit
  in one page with the prefix of their joined fence keys, which can be shorter than either
  page's. So an empty leaf can stay next to a full one. The root is the exception: an inner
  root always holds at least one separator, because a root left with a single child takes
  over that child's entries, and `eggdb check` refuses an inner root without one.

### Overflow pages (type 4, layout 1)
A value too long to be stored in a leaf beside its key (item 11, D88), so longer than
`3 × page_size / 16 − 18` bytes together with it, is stored whole on a chain of overflow
pages of its own. Its leaf cell holds the key and a 16-byte reference:

| Offset in the value | Size | Field | Meaning |
|--------------------:|-----:|-------|---------|
| 0 | 8 | `value_length` | the value's length in bytes: at least 1 and at most 2^30 (1 GiB) |
| 8 | 8 | `first_page` | the chain's first overflow page |

After the 16-byte page header, each overflow page holds:

| Offset | Size | Field | Meaning |
|-------:|-----:|-------|---------|
| 16 | 8 | `next` | the chain's next page, or 0 on its last page |
| 24 | 8 | `first` | the chain's first page, the one the reference names |
| 32 | 4 | `index` | the page's place in the chain, 0 for the first |
| 36 | 4 | `bytes_here` | the value's bytes on this page |
| 40 | `page_size − 40` | data | those bytes, then zeros to the end of the page |

- **The chain.** A value of `n` bytes takes `ceil(n / (page_size − 40))` pages (4,056 bytes
  each with 4 KiB pages, 65,496 with 64 KiB pages). Every page but the last holds a full
  page of data, and the last holds the rest. The pages need not be consecutive; a writer
  takes them from the free list, lowest page numbers first, then from the end of the file.
- **Write once.** A chain is never changed after its commit. A put that replaces a large value,
  or a delete, frees the old chain's pages, which go to the free list at the commit and are
  reused only after it (as "Free-list pages" says), and a new value gets a new chain. So a
  reader of an older snapshot reads the old chain as it was, and a crash leaves either chain
  whole.
- **Validity.** A reader refuses a chain that breaks any of these rules, as damage: a page
  that is not of type 4 or not of layout 1; a `first` other than the reference's
  `first_page`; an `index` other than the page's place in the chain; a `bytes_here` other than
  the value's bytes that place must hold; a page before the last whose `next` is 0, or a last
  page whose `next` is not; and a last page with bytes other than zero after the value's end.
  Each page is also read like any data page, so it must pass its checksum and lie inside the
  file, outside the free list and outside the log. A reader walks exactly the number of pages
  the length gives, so a chain cut short, made longer or bent into a cycle fails the `index`,
  `first` or `next` rules instead of looping, and it checks that the file holds at least that
  many pages before it reserves memory for the value, so a crafted length can't make it
  allocate more than the file could hold.
- **Shared chains.** A chain that passes these rules is well formed for the reference that
  names it; that does not prove that no other live reference names it too. Two references
  naming the same chain, or a reference naming a chain whose pages were freed, are found only by
  `eggdb check`, which remembers every page it reaches, tree and overflow pages alike, and
  refuses a page reached twice.
- **Freeing.** A put that replaces a large value, and a delete, read and check the old chain
  whole before freeing any of it, and before writing a new chain. A chain whose pages the same
  transaction wrote for another key is refused too. So a reference to a chain that breaks these
  rules (a wrong type, `first`, `index` or length), or to a chain another key wrote in the same
  transaction, makes the put or delete of that key fail, with the transaction rolled back. A
  shared reference, or one naming freed pages, left by earlier commits passes these rules:
  deleting or replacing one key frees pages the other still names, and a later value of the same
  length can then be read through the stale reference until `eggdb check` finds it. Only a
  damaged or crafted file holds such a reference; an ordinary workload cannot create one.
- **Compatibility.** Overflow pages and the reference's `0x8010` length field ship in format
  version 1 with no feature flag: no release before v0.2.0 wrote a database file (D88). A later
  kind of reference, such as one keeping part of the value in the leaf, uses another length in
  the low bits behind a feature flag; this layout refuses every length but 16.


**Compressed chains (layout 2, D171).** With value compression on, a value of at least 4 KiB
is compressed with an LZ4 block (the block format of LZ4's public format description: sequences
of a token, literals, a 2-byte little-endian offset and extra length bytes, the last five bytes
literals). When the block and a 4-byte little-endian length of the uncompressed value save at
least a sixteenth of the value, the chain holds those bytes instead, and every page of the chain
has layout 2. Everything else about the chain is as above: the reference's `value_bytes` is the
stored length, and pages, indexes, counts and the zero tail are checked the same way. A chain
mixing layouts, a length above 1 GiB, or a block that does not give exactly that many bytes is
damage. Writing one sets the incompatible feature `COMPRESSED_VALUES`.

**Zstandard chains (layout 3, D357).** The same as layout 2, except that the bytes after the
4-byte length are Zstandard frames of RFC 8878 (EggDB writes one single-segment frame with its
content size and checksum; dictionaries are damage). Writing one sets the incompatible feature
`ZSTD_VALUES`.
## Hybrid-clock stamps (item 9)
- A commit stamp is a `u64`: 52 bits of microseconds since **2026-01-01T00:00:00Z** (Unix time
  1767225600), followed by a 12-bit logical counter.
- It runs out around the year 2168.
- Stamp 0 means "none".
- The stamp never goes backwards: each new stamp is above the last one handed out and above
  `clock_high_water`, whatever the wall clock does (Kulkarni et al., "Logical Physical Clocks").
- A new stamp is the larger of the wall clock's stamp (counter 0) and the last stamp plus one, so
  more than 4,096 commits within one microsecond carry into the microseconds, and a wall clock
  that is set back, or reads before 2026, only counts up from the last stamp. A wall clock past
  the year 2168 saturates the physical part. The stamp after `2^64 − 1` is refused.
- A commit writes its stamp both as the commit record's stamp and as its `clock_high_water`, so
  the next writer to open the file starts above it with no extra write (D86).

## Durability modes (item 4)
| Mode | A commit returns after | A power loss can |
|------|------------------------|------------------|
| `Full` (default) | its log records are synced; then its pages are written in place | lose nothing that was committed |
| `Normal` | its log records are written. Its pages are served from the log and written in place only after the next sync: an explicit `sync`, a change of mode, a checkpoint, or a commit that would leave 1 MiB of log or more than 1024 pages waiting, which syncs before it returns. | lose the latest commits, never corrupt |
| `Off` | its records and pages are written; nothing is synced except a new file size, as below | corrupt the file (for bulk loads and tests) |

In every mode, a commit that grows the file by more pages than it logs images (pages allocated
and never written, or allocated and freed again in the same transaction) syncs the file's new
size before writing its records. Otherwise a power loss could keep the commit record but lose
the size, and the page count it claims would exceed what the file can prove (see "Torn tail
or corruption"), so the file would be refused instead of opening at the previous commit.

**Group commit.** A sync covers every commit written before it, and a sync of a log already
durable up to that point does nothing. With one writer, as in v0.2.0, commits under `Normal`
followed by one `sync` share it; the same "sync up to this LSN" step is where several writers
will wait for one leader later.

On Apple's systems, a sync that must reach the disk uses `F_FULLFSYNC`. The standard library's
`File::sync_data` and `File::sync_all` already do that on Apple targets (checked in the source
of the pinned toolchain, 1.99.1), so the platform layer adds nothing.

## Locking
- An open for writing takes an exclusive lock on the database file itself, through the platform
  layer:
  - `flock` on Linux, Apple's systems and the BSDs, whose locks belong to the open file
    description;
  - `LockFileEx` on Windows, on one byte at offset 2^62, past any data.
- A second open fails at once, even from the same process.
- A read-only open takes a shared lock.
- The lock disappears when the process ends, so there are no stale locks.
- Only on WASI, which has no file locks, does a file open unlocked.

## RESP values

A RESP key's stored value starts with format version `1`, a kind byte and the expiry (u64
little-endian milliseconds since 1970, `0` for none). Kinds: `0` string (the bytes follow),
`1` hash, `2` list, `3` set, `4` sorted set, `5` stream, and `6` a stream with consumer groups
(D512). Kind 6 is kind 5's layout (last id as two u64, a u32 entry count, each entry's id, u32
pair count and length-prefixed pairs) followed by a u32 group count (at least one) and, per group
in ascending name order: the length-prefixed name, the last delivered id (two u64), entries read
(u64, `u64::MAX` when unknown), a u32 pending count and per pending entry in ascending id order
its id, length-prefixed consumer, delivery time and delivery count (u64 each), then a u32
consumer count and per consumer in ascending name order its length-prefixed name, seen and
active times (u64 each). Every pending entry's consumer must be listed; anything else, short
or left over, is refused as damaged. A stream whose last group is destroyed goes back to kind 5.

## Change archive (D1019)
`Options::archive_changes_to` and `--archive-changes` keep, outside the database file, a
directory of segment files named `changes-<16 hex digits>.eggcl`, numbered in order and started
afresh at each open. A segment starts with the 8 bytes `EGGCHG01`; records follow, each:

| Size | Field |
|-----:|-------|
| 8 | payload length, little-endian |
| 4 | CRC-32C of the type byte and the payload, little-endian |
| 1 | type |
| n | payload |

| Type | Record | Payload |
|-----:|--------|---------|
| 1 | changes | the number of keys (8), then per key its length (8), the key, 1 and the new stored value's length (8) and bytes, or 0 for a deleted key |
| 2 | committed | the commit stamp (8) of the changes before it |
| 3 | aborted | nothing: the changes before it were not committed |
| 4 | base | the stamp (8) of the database's last commit when the archive began |
| 5 | gap | the stamp (8) up to which commits were made without the archive |

A commit appends its changes and syncs before it commits, and appends `committed` after. A
reader stops a segment at the first record that is cut short or fails its checksum. Opening the
database settles a `changes` record left without an answer: `committed` with the database's
last stamp when the database is past the last stamp the archive knows, `aborted` otherwise.
Stored values are kept exactly as the key space stores them, a time to live included.

## Compatibility
- Every later release reads version-1 files.
- A change that an older release would misread needs a feature flag (see "Feature flags").
  Within a page type, `layout` versions the body.
- `format_version` rises only for a change that feature flags can't express.
- The v0.2.0 sample files in `crates/eggdb/tests/data` (a checkpointed file, one with commits
  in its log, and an export) are opened, read, checked and written to by CI on every change
  (D20, D35, D96). They are frozen at the v0.2.0 tag; [testing.md](testing.md) says how they
  were made.
- The SQL layer's records are values in the trees, and table definitions and views are
  versioned by their own first byte; their layouts are in [sql.md](sql.md) "How SQL is stored"
  (D114, D116). They are part of the format from v0.2.0 on: after it, a new dialect code or
  default tag in them needs a new record version (D124). The newest table-definition version is
  9, written only for tables with an index method other than `btree`, a column order other than
  `ASC`, a unique index that is not a constraint or a recorded identity column (D146), a
  Transact-SQL `DEFAULT` kept as written or an `IDENTITY` seed and increment other than (1, 1)
  (D147). Version 10 (D152) is written only for tables with an array, enum, composite or range
  column, a column of a domain, a `NOT VALID` or `NOT ENFORCED` constraint, a `NOT NULL` constraint with a name of its own or `NO INHERIT`,
  or an `INITIALLY DEFERRED`, `MATCH FULL` or `PERIOD` foreign key;
  user-defined types are records of their own (catalog prefix, `0x0A`, the type's name), with
  record version 1. Both are described in [sql.md](sql.md) "How SQL is stored". What `ALTER TABLE ... SET` and
  `UNLOGGED` say of a table is one record per setting (catalog prefix, `0x25`, the table's internal
  name, a zero byte, the setting's name), with record version 1 and then the value as text, empty
  for `eggdb.unlogged`. Triggers are
  one record per table or view (catalog prefix, `0x0B`, the table's internal name) holding all
  its triggers in firing order, with record version 1 (D157); an Oracle trigger's action is
  its PL/SQL block as written plus the names `REFERENCING` gives the new and old rows (action
  code 4). Record version 2 is written only for a table with a constraint trigger: the trigger's
  flags byte then also has 16 (it is one), 32 (`DEFERRABLE`), 64 (`INITIALLY DEFERRED`) and 128
  (the internal name of the table its `FROM` names follows the transition tables' names). Functions and procedures are one
  record per name (catalog prefix, `0x0C`, the routine's internal name) holding every overload's
  dialect, kind, identity and `CREATE` text, with record version 1 (D158); Transact-SQL
  procedures and functions are the same records with SQL Server's dialect code, one per name
  (D159), and so are PL/SQL procedures and functions, with Oracle's dialect code, one per name,
  whose identity is their parameters' declared types as written (`EMPLOYEES.EMPLOYEE_ID%TYPE`).
  PL/SQL packages are one record per package (catalog prefix, `0x0D`, the package's internal
  name) with record version 1: a shape byte (0 specification only, 1 with a body), then the
  specification's `CREATE` text and, with a body, the body's `CREATE` text, each a varint
  length and UTF-8 bytes. Partitioning is one record per partitioned table or partition
  (catalog prefix, `0x0E`, the table's internal name) with record version 1 (D169): a flag byte
  (`1` the table is partitioned, `2` it is a partition), then, when partitioned, the strategy
  (`1` range, `2` list, `3` hash) and its key's column names, and, when a partition, its parent's
  internal name and bound (`1` range: two value lists; `2` list: one; `3` hash: modulus and
  remainder as varints; `4` default). Each bound value is a byte (`0` the value as text, `1`
  NULL, `2` MINVALUE, `3` MAXVALUE) and, for `0`, the text. Record version 2 (D316) is written
  only when a key has an expression or a partition has indexes attached to its parent's: each
  key part starts with a kind byte (`0` a column name; `1` an expression, then the dialect byte
  of the table definitions and the expression's text), and a partition's bound is followed by a
  count and that many pairs of varints, the partition's index id and the parent index id it is
  attached to (no id repeated on either side). Record version 3 (D361) is written only when a
  partitioned table has options: it reads as version 2, the flag byte may also carry `4`
  (options follow), and the record ends with an options byte (`1` Oracle's row movement is
  disabled, `2` interval partitioning (D362); no other bit, never zero, only on a partitioned
  table); with `2`, the interval expression's Oracle text and the transition point as one bound
  value list of length 1 follow (only on a range key of one column). An older EggDB reports
  version 3 as a newer format. Subpartitions are partitions that are themselves partitioned,
  as in PostgreSQL. Rows stay in each partition's own
  table; a partitioned table holds none. Table inheritance is one record per table that inherits,
  keeps a check to itself or has a type (catalog prefix, `0x29`, the table's internal name) with
  record version 1: four lists, each a varint count and that many names (a varint length and UTF-8
  bytes) - the parents in the order written, the columns the table declares itself, the inherited
  checks it declares too, and its checks marked `NO INHERIT` - then a byte (`0` no type, `1` the
  OID of the table's composite type follows as a varint). A table without such a record inherits
  nothing. Table-definition version 11 (D259) is written only for
  a table with a `citext` or `hstore` column (defined-type kind `5`, a built-in base type, with
  OID 9000 or 9002), whose values in rows are tags `27` (`citext`, its text) and `28` (`hstore`,
  its sorted pairs); a view with such a column starts with version byte 12, and a user-defined
  type with such a member is written with record version 2. Every other table, view and type
  keeps its version and bytes, so older releases refuse only what holds these types.
  Table-definition version 13 (D305) is written for a table with a SQLite column of `TEXT`,
  `NUMERIC` or `REAL` affinity (type tag `25` followed by the affinity's code) and for a table
  whose primary key or any index covers a dynamic column of any affinity; a `BLOB` or untyped
  column that no key covers keeps tag `24` in version 10 byte for byte (D153), and an older
  release refuses version 13 by name. Table-definition version 14 (D322) is written only for a
  table with generated columns: every section of version 13, then a varint count (at least 1)
  and, per generated column in increasing position, a varint position, a kind byte (`0`
  virtual, `1` stored), a dialect byte and the expression's text (varint length, UTF-8). Every
  other table keeps its version and bytes; an empty list, a position out of range or out of
  order, a generated column with a default or auto-increment, an unknown kind or dialect, or an
  empty expression is damage, and an older release refuses version 14 by name. Table-definition
  version 15 (D364) is written only for a table whose identity or auto-increment column is in
  its primary key but not first: every section of version 14, with the generated-column count
  allowed to be 0. A version 15 table whose identity column leads its key or is outside it, or
  an older version with the column after the first key column, is damage, and an older release
  refuses version 15 by name. For the version
  13 columns, keys and
  index entries of these columns use a class-ordered encoding (numbers by exact value, then
  text, then blobs, NULL last), and rows keep the four storage-class tags. A SQLite
  table's `CREATE TABLE` text as written is one record per table (catalog prefix, `0x15`, the
  table's internal name) with record version 1: the generated text's length (32-bit
  little-endian), the generated text and the original text (D273). A SQLite view's text is a
  record of the same layout under the view's internal name, and an index's under its table's
  internal name, `0xFF`, `i` and the index name (D294); a file without them shows generated
  text. All of these are in
  [sql.md](sql.md) "How SQL is stored".
- Overflow pages (type 4, layout 1) and the overflow reference arrive within version 1 before
  v0.2.0 ships, with no feature flag (D88). From the v0.2.0 sample file on, a change to their
  layout needs a new layout number behind a feature flag.

A view's flag byte has `64` when `ALTER VIEW ... ALTER COLUMN ... SET DEFAULT` gave columns defaults of their
own: their count, then each column's position and its SQL text, in column order, follow the names of
the relations it reads. An older release refuses such a view as damaged.

Rows keep a value of a contrib type (`ltree`, `isbn`, `cube` and the like) as tag `50`, the kind's
number and its text, and a value of a type an extension made as tag `51`, the type's number
(4 bytes, little-endian) and its text. A type made with `CREATE TYPE ... (INPUT = ..., OUTPUT = ...)`
is a type definition of kind 5: for its input and output function a byte `1` with the function's
name, module and export, or `0` for a shell type; then its category, whether it is preferred, and
its default. An index of an extension's method has kind `6` for its parts and, for each column, its
operator class and the class's two functions. An extension that came as a module has two entries in
key space `0x2D`: `h` and its name (its version, comment, schema, owner and the module's SHA-256,
then the statements that drop its objects), and `m` and its name (the module's bytes).
