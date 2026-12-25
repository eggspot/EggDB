#ifndef EGGDB_SQLITE3_H
#define EGGDB_SQLITE3_H

#include <stdarg.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SQLITE_VERSION "3.51.0-eggdb"
#define SQLITE_VERSION_NUMBER 3051000
#define SQLITE_SOURCE_ID "eggdb sqlite3 interface"

#define SQLITE_OK 0
#define SQLITE_ERROR 1
#define SQLITE_INTERNAL 2
#define SQLITE_PERM 3
#define SQLITE_ABORT 4
#define SQLITE_BUSY 5
#define SQLITE_LOCKED 6
#define SQLITE_NOMEM 7
#define SQLITE_READONLY 8
#define SQLITE_INTERRUPT 9
#define SQLITE_IOERR 10
#define SQLITE_CORRUPT 11
#define SQLITE_NOTFOUND 12
#define SQLITE_FULL 13
#define SQLITE_CANTOPEN 14
#define SQLITE_PROTOCOL 15
#define SQLITE_EMPTY 16
#define SQLITE_SCHEMA 17
#define SQLITE_TOOBIG 18
#define SQLITE_CONSTRAINT 19
#define SQLITE_MISMATCH 20
#define SQLITE_MISUSE 21
#define SQLITE_NOLFS 22
#define SQLITE_AUTH 23
#define SQLITE_FORMAT 24
#define SQLITE_RANGE 25
#define SQLITE_NOTADB 26
#define SQLITE_NOTICE 27
#define SQLITE_WARNING 28
#define SQLITE_MOVED 29
#define SQLITE_ROW 100
#define SQLITE_DONE 101
#define SQLITE_ERROR_MISSING_COLLSEQ 257
#define SQLITE_ERROR_RETRY 513
#define SQLITE_ERROR_SNAPSHOT 769
#define SQLITE_ERROR_RESERVESIZE 1025
#define SQLITE_ERROR_KEY 1281
#define SQLITE_ERROR_UNABLE 1537
#define SQLITE_IOERR_READ 266
#define SQLITE_IOERR_SHORT_READ 522
#define SQLITE_IOERR_WRITE 778
#define SQLITE_IOERR_FSYNC 1034
#define SQLITE_IOERR_DIR_FSYNC 1290
#define SQLITE_IOERR_TRUNCATE 1546
#define SQLITE_IOERR_FSTAT 1802
#define SQLITE_IOERR_UNLOCK 2058
#define SQLITE_IOERR_RDLOCK 2314
#define SQLITE_IOERR_DELETE 2570
#define SQLITE_IOERR_BLOCKED 2826
#define SQLITE_IOERR_NOMEM 3082
#define SQLITE_IOERR_ACCESS 3338
#define SQLITE_IOERR_CHECKRESERVEDLOCK 3594
#define SQLITE_IOERR_LOCK 3850
#define SQLITE_IOERR_CLOSE 4106
#define SQLITE_IOERR_DIR_CLOSE 4362
#define SQLITE_IOERR_SHMOPEN 4618
#define SQLITE_IOERR_SHMSIZE 4874
#define SQLITE_IOERR_SHMLOCK 5130
#define SQLITE_IOERR_SHMMAP 5386
#define SQLITE_IOERR_SEEK 5642
#define SQLITE_IOERR_DELETE_NOENT 5898
#define SQLITE_IOERR_MMAP 6154
#define SQLITE_IOERR_GETTEMPPATH 6410
#define SQLITE_IOERR_CONVPATH 6666
#define SQLITE_IOERR_VNODE 6922
#define SQLITE_IOERR_AUTH 7178
#define SQLITE_IOERR_BEGIN_ATOMIC 7434
#define SQLITE_IOERR_COMMIT_ATOMIC 7690
#define SQLITE_IOERR_ROLLBACK_ATOMIC 7946
#define SQLITE_IOERR_DATA 8202
#define SQLITE_IOERR_CORRUPTFS 8458
#define SQLITE_IOERR_IN_PAGE 8714
#define SQLITE_IOERR_BADKEY 8970
#define SQLITE_IOERR_CODEC 9226
#define SQLITE_LOCKED_SHAREDCACHE 262
#define SQLITE_LOCKED_VTAB 518
#define SQLITE_BUSY_RECOVERY 261
#define SQLITE_BUSY_SNAPSHOT 517
#define SQLITE_BUSY_TIMEOUT 773
#define SQLITE_CANTOPEN_NOTEMPDIR 270
#define SQLITE_CANTOPEN_ISDIR 526
#define SQLITE_CANTOPEN_FULLPATH 782
#define SQLITE_CANTOPEN_CONVPATH 1038
#define SQLITE_CANTOPEN_DIRTYWAL 1294
#define SQLITE_CANTOPEN_SYMLINK 1550
#define SQLITE_CORRUPT_VTAB 267
#define SQLITE_CORRUPT_SEQUENCE 523
#define SQLITE_CORRUPT_INDEX 779
#define SQLITE_READONLY_RECOVERY 264
#define SQLITE_READONLY_CANTLOCK 520
#define SQLITE_READONLY_ROLLBACK 776
#define SQLITE_READONLY_DBMOVED 1032
#define SQLITE_READONLY_CANTINIT 1288
#define SQLITE_READONLY_DIRECTORY 1544
#define SQLITE_ABORT_ROLLBACK 516
#define SQLITE_CONSTRAINT_CHECK 275
#define SQLITE_CONSTRAINT_COMMITHOOK 531
#define SQLITE_CONSTRAINT_FOREIGNKEY 787
#define SQLITE_CONSTRAINT_FUNCTION 1043
#define SQLITE_CONSTRAINT_NOTNULL 1299
#define SQLITE_CONSTRAINT_PRIMARYKEY 1555
#define SQLITE_CONSTRAINT_TRIGGER 1811
#define SQLITE_CONSTRAINT_UNIQUE 2067
#define SQLITE_CONSTRAINT_VTAB 2323
#define SQLITE_CONSTRAINT_ROWID 2579
#define SQLITE_CONSTRAINT_PINNED 2835
#define SQLITE_CONSTRAINT_DATATYPE 3091
#define SQLITE_NOTICE_RECOVER_WAL 283
#define SQLITE_NOTICE_RECOVER_ROLLBACK 539
#define SQLITE_NOTICE_RBU 795
#define SQLITE_WARNING_AUTOINDEX 284
#define SQLITE_AUTH_USER 279
#define SQLITE_OK_LOAD_PERMANENTLY 256
#define SQLITE_OK_SYMLINK 512
#define SQLITE_OPEN_READONLY 1
#define SQLITE_OPEN_READWRITE 2
#define SQLITE_OPEN_CREATE 4
#define SQLITE_OPEN_DELETEONCLOSE 8
#define SQLITE_OPEN_EXCLUSIVE 16
#define SQLITE_OPEN_AUTOPROXY 32
#define SQLITE_OPEN_URI 64
#define SQLITE_OPEN_MEMORY 128
#define SQLITE_OPEN_MAIN_DB 256
#define SQLITE_OPEN_TEMP_DB 512
#define SQLITE_OPEN_TRANSIENT_DB 1024
#define SQLITE_OPEN_MAIN_JOURNAL 2048
#define SQLITE_OPEN_TEMP_JOURNAL 4096
#define SQLITE_OPEN_SUBJOURNAL 8192
#define SQLITE_OPEN_SUPER_JOURNAL 16384
#define SQLITE_OPEN_NOMUTEX 32768
#define SQLITE_OPEN_FULLMUTEX 65536
#define SQLITE_OPEN_SHAREDCACHE 131072
#define SQLITE_OPEN_PRIVATECACHE 262144
#define SQLITE_OPEN_WAL 524288
#define SQLITE_OPEN_NOFOLLOW 16777216
#define SQLITE_OPEN_EXRESCODE 33554432
#define SQLITE_OPEN_MASTER_JOURNAL 16384
#define SQLITE_IOCAP_ATOMIC 1
#define SQLITE_IOCAP_ATOMIC512 2
#define SQLITE_IOCAP_ATOMIC1K 4
#define SQLITE_IOCAP_ATOMIC2K 8
#define SQLITE_IOCAP_ATOMIC4K 16
#define SQLITE_IOCAP_ATOMIC8K 32
#define SQLITE_IOCAP_ATOMIC16K 64
#define SQLITE_IOCAP_ATOMIC32K 128
#define SQLITE_IOCAP_ATOMIC64K 256
#define SQLITE_IOCAP_SAFE_APPEND 512
#define SQLITE_IOCAP_SEQUENTIAL 1024
#define SQLITE_IOCAP_UNDELETABLE_WHEN_OPEN 2048
#define SQLITE_IOCAP_POWERSAFE_OVERWRITE 4096
#define SQLITE_IOCAP_IMMUTABLE 8192
#define SQLITE_IOCAP_BATCH_ATOMIC 16384
#define SQLITE_IOCAP_SUBPAGE_READ 32768
#define SQLITE_LOCK_NONE 0
#define SQLITE_LOCK_SHARED 1
#define SQLITE_LOCK_RESERVED 2
#define SQLITE_LOCK_PENDING 3
#define SQLITE_LOCK_EXCLUSIVE 4
#define SQLITE_SYNC_NORMAL 2
#define SQLITE_SYNC_FULL 3
#define SQLITE_SYNC_DATAONLY 16
#define SQLITE_FCNTL_LOCKSTATE 1
#define SQLITE_FCNTL_GET_LOCKPROXYFILE 2
#define SQLITE_FCNTL_SET_LOCKPROXYFILE 3
#define SQLITE_FCNTL_LAST_ERRNO 4
#define SQLITE_FCNTL_SIZE_HINT 5
#define SQLITE_FCNTL_CHUNK_SIZE 6
#define SQLITE_FCNTL_FILE_POINTER 7
#define SQLITE_FCNTL_SYNC_OMITTED 8
#define SQLITE_FCNTL_WIN32_AV_RETRY 9
#define SQLITE_FCNTL_PERSIST_WAL 10
#define SQLITE_FCNTL_OVERWRITE 11
#define SQLITE_FCNTL_VFSNAME 12
#define SQLITE_FCNTL_POWERSAFE_OVERWRITE 13
#define SQLITE_FCNTL_PRAGMA 14
#define SQLITE_FCNTL_BUSYHANDLER 15
#define SQLITE_FCNTL_TEMPFILENAME 16
#define SQLITE_FCNTL_MMAP_SIZE 18
#define SQLITE_FCNTL_TRACE 19
#define SQLITE_FCNTL_HAS_MOVED 20
#define SQLITE_FCNTL_SYNC 21
#define SQLITE_FCNTL_COMMIT_PHASETWO 22
#define SQLITE_FCNTL_WIN32_SET_HANDLE 23
#define SQLITE_FCNTL_WAL_BLOCK 24
#define SQLITE_FCNTL_ZIPVFS 25
#define SQLITE_FCNTL_RBU 26
#define SQLITE_FCNTL_VFS_POINTER 27
#define SQLITE_FCNTL_JOURNAL_POINTER 28
#define SQLITE_FCNTL_WIN32_GET_HANDLE 29
#define SQLITE_FCNTL_PDB 30
#define SQLITE_FCNTL_BEGIN_ATOMIC_WRITE 31
#define SQLITE_FCNTL_COMMIT_ATOMIC_WRITE 32
#define SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE 33
#define SQLITE_FCNTL_LOCK_TIMEOUT 34
#define SQLITE_FCNTL_DATA_VERSION 35
#define SQLITE_FCNTL_SIZE_LIMIT 36
#define SQLITE_FCNTL_CKPT_DONE 37
#define SQLITE_FCNTL_RESERVE_BYTES 38
#define SQLITE_FCNTL_CKPT_START 39
#define SQLITE_FCNTL_EXTERNAL_READER 40
#define SQLITE_FCNTL_CKSM_FILE 41
#define SQLITE_FCNTL_RESET_CACHE 42
#define SQLITE_FCNTL_NULL_IO 43
#define SQLITE_FCNTL_BLOCK_ON_CONNECT 44
#define SQLITE_FCNTL_FILESTAT 45
#define SQLITE_GET_LOCKPROXYFILE 2
#define SQLITE_SET_LOCKPROXYFILE 3
#define SQLITE_LAST_ERRNO 4
#define SQLITE_ACCESS_EXISTS 0
#define SQLITE_ACCESS_READWRITE 1
#define SQLITE_ACCESS_READ 2
#define SQLITE_SHM_UNLOCK 1
#define SQLITE_SHM_LOCK 2
#define SQLITE_SHM_SHARED 4
#define SQLITE_SHM_EXCLUSIVE 8
#define SQLITE_SHM_NLOCK 8
#define SQLITE_CONFIG_SINGLETHREAD 1
#define SQLITE_CONFIG_MULTITHREAD 2
#define SQLITE_CONFIG_SERIALIZED 3
#define SQLITE_CONFIG_MALLOC 4
#define SQLITE_CONFIG_GETMALLOC 5
#define SQLITE_CONFIG_SCRATCH 6
#define SQLITE_CONFIG_PAGECACHE 7
#define SQLITE_CONFIG_HEAP 8
#define SQLITE_CONFIG_MEMSTATUS 9
#define SQLITE_CONFIG_MUTEX 10
#define SQLITE_CONFIG_GETMUTEX 11
#define SQLITE_CONFIG_LOOKASIDE 13
#define SQLITE_CONFIG_PCACHE 14
#define SQLITE_CONFIG_GETPCACHE 15
#define SQLITE_CONFIG_LOG 16
#define SQLITE_CONFIG_URI 17
#define SQLITE_CONFIG_PCACHE2 18
#define SQLITE_CONFIG_GETPCACHE2 19
#define SQLITE_CONFIG_COVERING_INDEX_SCAN 20
#define SQLITE_CONFIG_SQLLOG 21
#define SQLITE_CONFIG_MMAP_SIZE 22
#define SQLITE_CONFIG_WIN32_HEAPSIZE 23
#define SQLITE_CONFIG_PCACHE_HDRSZ 24
#define SQLITE_CONFIG_PMASZ 25
#define SQLITE_CONFIG_STMTJRNL_SPILL 26
#define SQLITE_CONFIG_SMALL_MALLOC 27
#define SQLITE_CONFIG_SORTERREF_SIZE 28
#define SQLITE_CONFIG_MEMDB_MAXSIZE 29
#define SQLITE_CONFIG_ROWID_IN_VIEW 30
#define SQLITE_DBCONFIG_MAINDBNAME 1000
#define SQLITE_DBCONFIG_LOOKASIDE 1001
#define SQLITE_DBCONFIG_ENABLE_FKEY 1002
#define SQLITE_DBCONFIG_ENABLE_TRIGGER 1003
#define SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER 1004
#define SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION 1005
#define SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE 1006
#define SQLITE_DBCONFIG_ENABLE_QPSG 1007
#define SQLITE_DBCONFIG_TRIGGER_EQP 1008
#define SQLITE_DBCONFIG_RESET_DATABASE 1009
#define SQLITE_DBCONFIG_DEFENSIVE 1010
#define SQLITE_DBCONFIG_WRITABLE_SCHEMA 1011
#define SQLITE_DBCONFIG_LEGACY_ALTER_TABLE 1012
#define SQLITE_DBCONFIG_DQS_DML 1013
#define SQLITE_DBCONFIG_DQS_DDL 1014
#define SQLITE_DBCONFIG_ENABLE_VIEW 1015
#define SQLITE_DBCONFIG_LEGACY_FILE_FORMAT 1016
#define SQLITE_DBCONFIG_TRUSTED_SCHEMA 1017
#define SQLITE_DBCONFIG_STMT_SCANSTATUS 1018
#define SQLITE_DBCONFIG_REVERSE_SCANORDER 1019
#define SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE 1020
#define SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE 1021
#define SQLITE_DBCONFIG_ENABLE_COMMENTS 1022
#define SQLITE_DBCONFIG_FP_DIGITS 1023
#define SQLITE_DBCONFIG_VDBE_TRACE 1024
#define SQLITE_DBCONFIG_MAX 1024
#define SQLITE_SETLK_BLOCK_ON_CONNECT 1
#define SQLITE_DENY 1
#define SQLITE_IGNORE 2
#define SQLITE_CREATE_INDEX 1
#define SQLITE_CREATE_TABLE 2
#define SQLITE_CREATE_TEMP_INDEX 3
#define SQLITE_CREATE_TEMP_TABLE 4
#define SQLITE_CREATE_TEMP_TRIGGER 5
#define SQLITE_CREATE_TEMP_VIEW 6
#define SQLITE_CREATE_TRIGGER 7
#define SQLITE_CREATE_VIEW 8
#define SQLITE_DELETE 9
#define SQLITE_DROP_INDEX 10
#define SQLITE_DROP_TABLE 11
#define SQLITE_DROP_TEMP_INDEX 12
#define SQLITE_DROP_TEMP_TABLE 13
#define SQLITE_DROP_TEMP_TRIGGER 14
#define SQLITE_DROP_TEMP_VIEW 15
#define SQLITE_DROP_TRIGGER 16
#define SQLITE_DROP_VIEW 17
#define SQLITE_INSERT 18
#define SQLITE_PRAGMA 19
#define SQLITE_READ 20
#define SQLITE_SELECT 21
#define SQLITE_TRANSACTION 22
#define SQLITE_UPDATE 23
#define SQLITE_ATTACH 24
#define SQLITE_DETACH 25
#define SQLITE_ALTER_TABLE 26
#define SQLITE_REINDEX 27
#define SQLITE_ANALYZE 28
#define SQLITE_CREATE_VTABLE 29
#define SQLITE_DROP_VTABLE 30
#define SQLITE_FUNCTION 31
#define SQLITE_SAVEPOINT 32
#define SQLITE_RECURSIVE 33
#define SQLITE_TRACE_STMT 1
#define SQLITE_TRACE_PROFILE 2
#define SQLITE_TRACE_ROW 4
#define SQLITE_TRACE_CLOSE 8
#define SQLITE_LIMIT_LENGTH 0
#define SQLITE_LIMIT_SQL_LENGTH 1
#define SQLITE_LIMIT_COLUMN 2
#define SQLITE_LIMIT_EXPR_DEPTH 3
#define SQLITE_LIMIT_COMPOUND_SELECT 4
#define SQLITE_LIMIT_VDBE_OP 5
#define SQLITE_LIMIT_FUNCTION_ARG 6
#define SQLITE_LIMIT_ATTACHED 7
#define SQLITE_LIMIT_LIKE_PATTERN_LENGTH 8
#define SQLITE_LIMIT_VARIABLE_NUMBER 9
#define SQLITE_LIMIT_TRIGGER_DEPTH 10
#define SQLITE_LIMIT_WORKER_THREADS 11
#define SQLITE_LIMIT_PARSER_DEPTH 12
#define SQLITE_LIMIT_SCHEMA 13
#define SQLITE_LIMIT_TRIGGER_STEPS 14
#define SQLITE_LIMIT_CTES 15
#define SQLITE_LIMIT_RECURSION 16
#define SQLITE_PREPARE_PERSISTENT 1
#define SQLITE_PREPARE_NORMALIZE 2
#define SQLITE_PREPARE_NO_VTAB 4
#define SQLITE_PREPARE_DONT_LOG 16
#define SQLITE_PREPARE_FROM_DDL 32
#define SQLITE_INTEGER 1
#define SQLITE_FLOAT 2
#define SQLITE_TEXT 3
#define SQLITE_BLOB 4
#define SQLITE_NULL 5
#define SQLITE_UTF8 1
#define SQLITE_UTF16LE 2
#define SQLITE_UTF16BE 3
#define SQLITE_UTF16 4
#define SQLITE_ANY 5
#define SQLITE_UTF16_ALIGNED 8
#define SQLITE_UTF8_ZT 16
#define SQLITE_DETERMINISTIC 2048
#define SQLITE_DIRECTONLY 524288
#define SQLITE_SUBTYPE 1048576
#define SQLITE_INNOCUOUS 2097152
#define SQLITE_RESULT_SUBTYPE 16777216
#define SQLITE_SELFORDER1 33554432
#define SQLITE_WIN32_DATA_DIRECTORY_TYPE 1
#define SQLITE_WIN32_TEMP_DIRECTORY_TYPE 2
#define SQLITE_TXN_NONE 0
#define SQLITE_TXN_READ 1
#define SQLITE_TXN_WRITE 2
#define SQLITE_INDEX_SCAN_UNIQUE 1
#define SQLITE_INDEX_SCAN_HEX 2
#define SQLITE_INDEX_CONSTRAINT_EQ 2
#define SQLITE_INDEX_CONSTRAINT_GT 4
#define SQLITE_INDEX_CONSTRAINT_LE 8
#define SQLITE_INDEX_CONSTRAINT_LT 16
#define SQLITE_INDEX_CONSTRAINT_GE 32
#define SQLITE_INDEX_CONSTRAINT_MATCH 64
#define SQLITE_INDEX_CONSTRAINT_LIKE 65
#define SQLITE_INDEX_CONSTRAINT_GLOB 66
#define SQLITE_INDEX_CONSTRAINT_REGEXP 67
#define SQLITE_INDEX_CONSTRAINT_NE 68
#define SQLITE_INDEX_CONSTRAINT_ISNOT 69
#define SQLITE_INDEX_CONSTRAINT_ISNOTNULL 70
#define SQLITE_INDEX_CONSTRAINT_ISNULL 71
#define SQLITE_INDEX_CONSTRAINT_IS 72
#define SQLITE_INDEX_CONSTRAINT_LIMIT 73
#define SQLITE_INDEX_CONSTRAINT_OFFSET 74
#define SQLITE_INDEX_CONSTRAINT_FUNCTION 150
#define SQLITE_MUTEX_FAST 0
#define SQLITE_MUTEX_RECURSIVE 1
#define SQLITE_MUTEX_STATIC_MAIN 2
#define SQLITE_MUTEX_STATIC_MEM 3
#define SQLITE_MUTEX_STATIC_MEM2 4
#define SQLITE_MUTEX_STATIC_OPEN 4
#define SQLITE_MUTEX_STATIC_PRNG 5
#define SQLITE_MUTEX_STATIC_LRU 6
#define SQLITE_MUTEX_STATIC_LRU2 7
#define SQLITE_MUTEX_STATIC_PMEM 7
#define SQLITE_MUTEX_STATIC_APP1 8
#define SQLITE_MUTEX_STATIC_APP2 9
#define SQLITE_MUTEX_STATIC_APP3 10
#define SQLITE_MUTEX_STATIC_VFS1 11
#define SQLITE_MUTEX_STATIC_VFS2 12
#define SQLITE_MUTEX_STATIC_VFS3 13
#define SQLITE_MUTEX_STATIC_MASTER 2
#define SQLITE_TESTCTRL_FIRST 5
#define SQLITE_TESTCTRL_PRNG_SAVE 5
#define SQLITE_TESTCTRL_PRNG_RESTORE 6
#define SQLITE_TESTCTRL_PRNG_RESET 7
#define SQLITE_TESTCTRL_FK_NO_ACTION 7
#define SQLITE_TESTCTRL_BITVEC_TEST 8
#define SQLITE_TESTCTRL_FAULT_INSTALL 9
#define SQLITE_TESTCTRL_BENIGN_MALLOC_HOOKS 10
#define SQLITE_TESTCTRL_PENDING_BYTE 11
#define SQLITE_TESTCTRL_ASSERT 12
#define SQLITE_TESTCTRL_ALWAYS 13
#define SQLITE_TESTCTRL_RESERVE 14
#define SQLITE_TESTCTRL_JSON_SELFCHECK 14
#define SQLITE_TESTCTRL_OPTIMIZATIONS 15
#define SQLITE_TESTCTRL_ISKEYWORD 16
#define SQLITE_TESTCTRL_GETOPT 16
#define SQLITE_TESTCTRL_SCRATCHMALLOC 17
#define SQLITE_TESTCTRL_INTERNAL_FUNCTIONS 17
#define SQLITE_TESTCTRL_LOCALTIME_FAULT 18
#define SQLITE_TESTCTRL_EXPLAIN_STMT 19
#define SQLITE_TESTCTRL_ONCE_RESET_THRESHOLD 19
#define SQLITE_TESTCTRL_NEVER_CORRUPT 20
#define SQLITE_TESTCTRL_VDBE_COVERAGE 21
#define SQLITE_TESTCTRL_BYTEORDER 22
#define SQLITE_TESTCTRL_ISINIT 23
#define SQLITE_TESTCTRL_SORTER_MMAP 24
#define SQLITE_TESTCTRL_IMPOSTER 25
#define SQLITE_TESTCTRL_PARSER_COVERAGE 26
#define SQLITE_TESTCTRL_RESULT_INTREAL 27
#define SQLITE_TESTCTRL_PRNG_SEED 28
#define SQLITE_TESTCTRL_EXTRA_SCHEMA_CHECKS 29
#define SQLITE_TESTCTRL_SEEK_COUNT 30
#define SQLITE_TESTCTRL_TRACEFLAGS 31
#define SQLITE_TESTCTRL_TUNE 32
#define SQLITE_TESTCTRL_LOGEST 33
#define SQLITE_TESTCTRL_USELONGDOUBLE 34
#define SQLITE_TESTCTRL_ATOF 34
#define SQLITE_TESTCTRL_EXPIRE_STMTS 35
#define SQLITE_TESTCTRL_FP_DIGITS 36
#define SQLITE_TESTCTRL_MXHASH 37
#define SQLITE_TESTCTRL_LAST 37
#define SQLITE_COPY 0
#define SQLITE_XFER 1
#define SQLITE_FINISH 2
#define SQLITE_STATUS_MEMORY_USED 0
#define SQLITE_STATUS_PAGECACHE_USED 1
#define SQLITE_STATUS_PAGECACHE_OVERFLOW 2
#define SQLITE_STATUS_SCRATCH_USED 3
#define SQLITE_STATUS_SCRATCH_OVERFLOW 4
#define SQLITE_STATUS_MALLOC_SIZE 5
#define SQLITE_STATUS_PARSER_STACK 6
#define SQLITE_STATUS_PAGECACHE_SIZE 7
#define SQLITE_STATUS_SCRATCH_SIZE 8
#define SQLITE_STATUS_MALLOC_COUNT 9
#define SQLITE_DBSTATUS_LOOKASIDE_USED 0
#define SQLITE_DBSTATUS_CACHE_USED 1
#define SQLITE_DBSTATUS_SCHEMA_USED 2
#define SQLITE_DBSTATUS_STMT_USED 3
#define SQLITE_DBSTATUS_LOOKASIDE_HIT 4
#define SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE 5
#define SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL 6
#define SQLITE_DBSTATUS_CACHE_HIT 7
#define SQLITE_DBSTATUS_CACHE_MISS 8
#define SQLITE_DBSTATUS_CACHE_WRITE 9
#define SQLITE_DBSTATUS_DEFERRED_FKS 10
#define SQLITE_DBSTATUS_CACHE_USED_SHARED 11
#define SQLITE_DBSTATUS_CACHE_SPILL 12
#define SQLITE_DBSTATUS_TEMPBUF_SPILL 13
#define SQLITE_DBSTATUS_RECURSION 14
#define SQLITE_DBSTATUS_MAX 14
#define SQLITE_STMTSTATUS_FULLSCAN_STEP 1
#define SQLITE_STMTSTATUS_SORT 2
#define SQLITE_STMTSTATUS_AUTOINDEX 3
#define SQLITE_STMTSTATUS_VM_STEP 4
#define SQLITE_STMTSTATUS_REPREPARE 5
#define SQLITE_STMTSTATUS_RUN 6
#define SQLITE_STMTSTATUS_FILTER_MISS 7
#define SQLITE_STMTSTATUS_FILTER_HIT 8
#define SQLITE_STMTSTATUS_MEMUSED 99
#define SQLITE_CHECKPOINT_NOOP (-1)
#define SQLITE_CHECKPOINT_PASSIVE 0
#define SQLITE_CHECKPOINT_FULL 1
#define SQLITE_CHECKPOINT_RESTART 2
#define SQLITE_CHECKPOINT_TRUNCATE 3
#define SQLITE_VTAB_CONSTRAINT_SUPPORT 1
#define SQLITE_VTAB_INNOCUOUS 2
#define SQLITE_VTAB_DIRECTONLY 3
#define SQLITE_VTAB_USES_ALL_SCHEMAS 4
#define SQLITE_ROLLBACK 1
#define SQLITE_FAIL 3
#define SQLITE_REPLACE 5
#define SQLITE_SCANSTAT_NLOOP 0
#define SQLITE_SCANSTAT_NVISIT 1
#define SQLITE_SCANSTAT_EST 2
#define SQLITE_SCANSTAT_NAME 3
#define SQLITE_SCANSTAT_EXPLAIN 4
#define SQLITE_SCANSTAT_SELECTID 5
#define SQLITE_SCANSTAT_PARENTID 6
#define SQLITE_SCANSTAT_NCYCLE 7
#define SQLITE_SCANSTAT_COMPLEX 1
#define SQLITE_SERIALIZE_NOCOPY 1
#define SQLITE_DESERIALIZE_FREEONCLOSE 1
#define SQLITE_DESERIALIZE_RESIZEABLE 2
#define SQLITE_DESERIALIZE_READONLY 4
#define SQLITE_CARRAY_INT32 0
#define SQLITE_CARRAY_INT64 1
#define SQLITE_CARRAY_DOUBLE 2
#define SQLITE_CARRAY_TEXT 3
#define SQLITE_CARRAY_BLOB 4
#define SQLITE_SESSION_OBJCONFIG_SIZE 1
#define SQLITE_SESSION_OBJCONFIG_ROWID 2
#define SQLITE_CHANGESETSTART_INVERT 2
#define SQLITE_CHANGESETAPPLY_NOSAVEPOINT 1
#define SQLITE_CHANGESETAPPLY_INVERT 2
#define SQLITE_CHANGESETAPPLY_IGNORENOOP 4
#define SQLITE_CHANGESETAPPLY_FKNOACTION 8
#define SQLITE_CHANGESETAPPLY_NOUPDATELOOP 16
#define SQLITE_CHANGESET_DATA 1
#define SQLITE_CHANGESET_NOTFOUND 2
#define SQLITE_CHANGESET_CONFLICT 3
#define SQLITE_CHANGESET_CONSTRAINT 4
#define SQLITE_CHANGESET_FOREIGN_KEY 5
#define SQLITE_CHANGESET_OMIT 0
#define SQLITE_CHANGESET_REPLACE 1
#define SQLITE_CHANGESET_ABORT 2
#define SQLITE_SESSION_CONFIG_STRMSIZE 1
#define SQLITE_CHANGEGROUP_CONFIG_PATCHSET 1
#define SQLITE_CONFIG_EGGDB_SQLITE_FILES 10000
#define SQLITE_STATIC ((sqlite3_destructor_type)0)
#define SQLITE_TRANSIENT ((sqlite3_destructor_type)-1)

typedef struct sqlite3 sqlite3;
typedef struct sqlite3_stmt sqlite3_stmt;
typedef struct sqlite3_value sqlite3_value;
typedef struct sqlite3_context sqlite3_context;
typedef struct sqlite3_str sqlite3_str;
typedef struct sqlite3_mutex sqlite3_mutex;
typedef struct sqlite3_backup sqlite3_backup;
typedef struct sqlite3_blob sqlite3_blob;
typedef struct sqlite3_session sqlite3_session;
typedef struct sqlite3_changeset_iter sqlite3_changeset_iter;
typedef struct sqlite3_changegroup sqlite3_changegroup;
typedef struct sqlite3_rebaser sqlite3_rebaser;
typedef struct sqlite3_file sqlite3_file;
typedef struct sqlite3_io_methods sqlite3_io_methods;
typedef struct sqlite3_vfs sqlite3_vfs;
typedef struct sqlite3_vtab sqlite3_vtab;
typedef struct sqlite3_vtab_cursor sqlite3_vtab_cursor;
typedef struct sqlite3_module sqlite3_module;
typedef struct sqlite3_index_info sqlite3_index_info;
typedef struct sqlite3_api_routines sqlite3_api_routines;
typedef struct sqlite3_snapshot {
    uint64_t stamp;
} sqlite3_snapshot;
typedef int64_t sqlite3_int64;
typedef uint64_t sqlite3_uint64;
typedef sqlite3_int64 sqlite_int64;
typedef sqlite3_uint64 sqlite_uint64;
typedef const char *sqlite3_filename;
typedef int (*sqlite3_callback)(void *, int, char **, char **);
typedef void (*sqlite3_destructor_type)(void *);
typedef void (*sqlite3_syscall_ptr)(void);

struct sqlite3_file {
    const sqlite3_io_methods *pMethods;
};

struct sqlite3_io_methods {
    int iVersion;
    int (*xClose)(sqlite3_file *);
    int (*xRead)(sqlite3_file *, void *, int, sqlite3_int64);
    int (*xWrite)(sqlite3_file *, const void *, int, sqlite3_int64);
    int (*xTruncate)(sqlite3_file *, sqlite3_int64);
    int (*xSync)(sqlite3_file *, int);
    int (*xFileSize)(sqlite3_file *, sqlite3_int64 *);
    int (*xLock)(sqlite3_file *, int);
    int (*xUnlock)(sqlite3_file *, int);
    int (*xCheckReservedLock)(sqlite3_file *, int *);
    int (*xFileControl)(sqlite3_file *, int, void *);
    int (*xSectorSize)(sqlite3_file *);
    int (*xDeviceCharacteristics)(sqlite3_file *);
    int (*xShmMap)(sqlite3_file *, int, int, int, void volatile **);
    int (*xShmLock)(sqlite3_file *, int, int, int);
    void (*xShmBarrier)(sqlite3_file *);
    int (*xShmUnmap)(sqlite3_file *, int);
    int (*xFetch)(sqlite3_file *, sqlite3_int64, int, void **);
    int (*xUnfetch)(sqlite3_file *, sqlite3_int64, void *);
};

struct sqlite3_vfs {
    int iVersion;
    int szOsFile;
    int mxPathname;
    sqlite3_vfs *pNext;
    const char *zName;
    void *pAppData;
    int (*xOpen)(sqlite3_vfs *, sqlite3_filename, sqlite3_file *, int, int *);
    int (*xDelete)(sqlite3_vfs *, const char *, int);
    int (*xAccess)(sqlite3_vfs *, const char *, int, int *);
    int (*xFullPathname)(sqlite3_vfs *, const char *, int, char *);
    void *(*xDlOpen)(sqlite3_vfs *, const char *);
    void (*xDlError)(sqlite3_vfs *, int, char *);
    void (*(*xDlSym)(sqlite3_vfs *, void *, const char *))(void);
    void (*xDlClose)(sqlite3_vfs *, void *);
    int (*xRandomness)(sqlite3_vfs *, int, char *);
    int (*xSleep)(sqlite3_vfs *, int);
    int (*xCurrentTime)(sqlite3_vfs *, double *);
    int (*xGetLastError)(sqlite3_vfs *, int, char *);
    int (*xCurrentTimeInt64)(sqlite3_vfs *, sqlite3_int64 *);
    int (*xSetSystemCall)(sqlite3_vfs *, const char *, sqlite3_syscall_ptr);
    sqlite3_syscall_ptr (*xGetSystemCall)(sqlite3_vfs *, const char *);
    const char *(*xNextSystemCall)(sqlite3_vfs *, const char *);
};

struct sqlite3_vtab {
    const sqlite3_module *pModule;
    int nRef;
    char *zErrMsg;
};

struct sqlite3_vtab_cursor {
    sqlite3_vtab *pVtab;
};

struct sqlite3_index_info {
    int nConstraint;
    struct sqlite3_index_constraint {
        int iColumn;
        unsigned char op;
        unsigned char usable;
        int iTermOffset;
    } *aConstraint;
    int nOrderBy;
    struct sqlite3_index_orderby {
        int iColumn;
        unsigned char desc;
    } *aOrderBy;
    struct sqlite3_index_constraint_usage {
        int argvIndex;
        unsigned char omit;
    } *aConstraintUsage;
    int idxNum;
    char *idxStr;
    int needToFreeIdxStr;
    int orderByConsumed;
    double estimatedCost;
    sqlite3_int64 estimatedRows;
    int idxFlags;
    sqlite3_uint64 colUsed;
};

struct sqlite3_module {
    int iVersion;
    int (*xCreate)(sqlite3 *, void *, int, const char *const *, sqlite3_vtab **, char **);
    int (*xConnect)(sqlite3 *, void *, int, const char *const *, sqlite3_vtab **, char **);
    int (*xBestIndex)(sqlite3_vtab *, sqlite3_index_info *);
    int (*xDisconnect)(sqlite3_vtab *);
    int (*xDestroy)(sqlite3_vtab *);
    int (*xOpen)(sqlite3_vtab *, sqlite3_vtab_cursor **);
    int (*xClose)(sqlite3_vtab_cursor *);
    int (*xFilter)(sqlite3_vtab_cursor *, int, const char *, int, sqlite3_value **);
    int (*xNext)(sqlite3_vtab_cursor *);
    int (*xEof)(sqlite3_vtab_cursor *);
    int (*xColumn)(sqlite3_vtab_cursor *, sqlite3_context *, int);
    int (*xRowid)(sqlite3_vtab_cursor *, sqlite3_int64 *);
    int (*xUpdate)(sqlite3_vtab *, int, sqlite3_value **, sqlite3_int64 *);
    int (*xBegin)(sqlite3_vtab *);
    int (*xSync)(sqlite3_vtab *);
    int (*xCommit)(sqlite3_vtab *);
    int (*xRollback)(sqlite3_vtab *);
    int (*xFindFunction)(
        sqlite3_vtab *, int, const char *,
        void (**)(sqlite3_context *, int, sqlite3_value **), void **);
    int (*xRename)(sqlite3_vtab *, const char *);
    int (*xSavepoint)(sqlite3_vtab *, int);
    int (*xRelease)(sqlite3_vtab *, int);
    int (*xRollbackTo)(sqlite3_vtab *, int);
    int (*xShadowName)(const char *);
    int (*xIntegrity)(sqlite3_vtab *, const char *, const char *, int, char **);
};

int sqlite3_open_v2(const char *filename, sqlite3 **db, int flags, const char *system);
int sqlite3_open(const char *filename, sqlite3 **db);
int sqlite3_open16(const void *filename, sqlite3 **db);
int sqlite3_close(sqlite3 *db);
int sqlite3_close_v2(sqlite3 *db);
const char *sqlite3_errmsg(sqlite3 *db);
const void *sqlite3_errmsg16(sqlite3 *db);
int sqlite3_errcode(sqlite3 *db);
int sqlite3_extended_errcode(sqlite3 *db);
int sqlite3_extended_result_codes(sqlite3 *db, int on);
int sqlite3_error_offset(sqlite3 *db);
int sqlite3_set_errmsg(sqlite3 *db, int code, const char *message);
int sqlite3_system_errno(sqlite3 *db);
int sqlite3_changes(sqlite3 *db);
sqlite3_int64 sqlite3_changes64(sqlite3 *db);
int sqlite3_total_changes(sqlite3 *db);
sqlite3_int64 sqlite3_total_changes64(sqlite3 *db);
sqlite3_int64 sqlite3_last_insert_rowid(sqlite3 *db);
void sqlite3_set_last_insert_rowid(sqlite3 *db, sqlite3_int64 rowid);
int sqlite3_get_autocommit(sqlite3 *db);
int sqlite3_txn_state(sqlite3 *db, const char *schema);
void sqlite3_interrupt(sqlite3 *db);
int sqlite3_is_interrupted(sqlite3 *db);
sqlite3_mutex *sqlite3_db_mutex(sqlite3 *db);
int sqlite3_limit(sqlite3 *db, int kind, int value);
const char *sqlite3_db_filename(sqlite3 *db, const char *name);
int sqlite3_db_readonly(sqlite3 *db, const char *name);
const char *sqlite3_db_name(sqlite3 *db, int place);
int sqlite3_set_clientdata(sqlite3 *db, const char *name, void *data, void (*destroy)(void *));
void *sqlite3_get_clientdata(sqlite3 *db, const char *name);
const char *sqlite3_uri_parameter(const char *name, const char *parameter);
int sqlite3_uri_boolean(const char *name, const char *parameter, int otherwise);
sqlite3_int64 sqlite3_uri_int64(const char *name, const char *parameter, sqlite3_int64 otherwise);
const char *sqlite3_uri_key(const char *name, int place);
const char *sqlite3_filename_database(const char *name);
const char *sqlite3_filename_journal(const char *name);
const char *sqlite3_filename_wal(const char *name);
const char *sqlite3_create_filename(
    const char *path, const char *journal, const char *log, int count, const char **pairs);
void sqlite3_free_filename(const char *name);
int sqlite3_exec(
    sqlite3 *db, const char *sql, int (*callback)(void *, int, char **, char **), void *argument,
    char **errmsg);
int sqlite3_get_table(
    sqlite3 *db, const char *sql, char ***result, int *rows, int *columns, char **errmsg);
void sqlite3_free_table(char **result);
int sqlite3_prepare_v2(
    sqlite3 *db, const char *sql, int length, sqlite3_stmt **statement, const char **tail);
int sqlite3_prepare(
    sqlite3 *db, const char *sql, int length, sqlite3_stmt **statement, const char **tail);
int sqlite3_prepare_v3(
    sqlite3 *db, const char *sql, int length, unsigned int flags, sqlite3_stmt **statement,
    const char **tail);
int sqlite3_prepare16_v2(
    sqlite3 *db, const void *sql, int length, sqlite3_stmt **statement, const void **tail);
int sqlite3_prepare16(
    sqlite3 *db, const void *sql, int length, sqlite3_stmt **statement, const void **tail);
int sqlite3_prepare16_v3(
    sqlite3 *db, const void *sql, int length, unsigned int flags, sqlite3_stmt **statement,
    const void **tail);
int sqlite3_step(sqlite3_stmt *statement);
int sqlite3_reset(sqlite3_stmt *statement);
int sqlite3_finalize(sqlite3_stmt *statement);
int sqlite3_clear_bindings(sqlite3_stmt *statement);
int sqlite3_transfer_bindings(sqlite3_stmt *from, sqlite3_stmt *to);
int sqlite3_bind_int(sqlite3_stmt *statement, int index, int value);
int sqlite3_bind_int64(sqlite3_stmt *statement, int index, sqlite3_int64 value);
int sqlite3_bind_double(sqlite3_stmt *statement, int index, double value);
int sqlite3_bind_null(sqlite3_stmt *statement, int index);
int sqlite3_bind_text(
    sqlite3_stmt *statement, int index, const char *text, int length, void (*destructor)(void *));
int sqlite3_bind_text64(
    sqlite3_stmt *statement, int index, const char *text, sqlite3_uint64 length,
    void (*destructor)(void *), unsigned char encoding);
int sqlite3_bind_text16(
    sqlite3_stmt *statement, int index, const void *text, int length, void (*destructor)(void *));
int sqlite3_bind_blob(
    sqlite3_stmt *statement, int index, const void *blob, int length, void (*destructor)(void *));
int sqlite3_bind_blob64(
    sqlite3_stmt *statement, int index, const void *blob, sqlite3_uint64 length,
    void (*destructor)(void *));
int sqlite3_bind_zeroblob(sqlite3_stmt *statement, int index, int length);
int sqlite3_bind_zeroblob64(sqlite3_stmt *statement, int index, sqlite3_uint64 length);
int sqlite3_bind_value(sqlite3_stmt *statement, int index, const sqlite3_value *value);
int sqlite3_bind_pointer(
    sqlite3_stmt *statement, int index, void *pointer, const char *kind,
    void (*destructor)(void *));
int sqlite3_bind_parameter_count(sqlite3_stmt *statement);
const char *sqlite3_bind_parameter_name(sqlite3_stmt *statement, int index);
int sqlite3_bind_parameter_index(sqlite3_stmt *statement, const char *name);
int sqlite3_column_count(sqlite3_stmt *statement);
int sqlite3_data_count(sqlite3_stmt *statement);
const char *sqlite3_column_name(sqlite3_stmt *statement, int column);
const void *sqlite3_column_name16(sqlite3_stmt *statement, int column);
const char *sqlite3_column_database_name(sqlite3_stmt *statement, int column);
const void *sqlite3_column_database_name16(sqlite3_stmt *statement, int column);
const char *sqlite3_column_table_name(sqlite3_stmt *statement, int column);
const void *sqlite3_column_table_name16(sqlite3_stmt *statement, int column);
const char *sqlite3_column_origin_name(sqlite3_stmt *statement, int column);
const void *sqlite3_column_origin_name16(sqlite3_stmt *statement, int column);
const char *sqlite3_column_decltype(sqlite3_stmt *statement, int column);
const void *sqlite3_column_decltype16(sqlite3_stmt *statement, int column);
int sqlite3_column_type(sqlite3_stmt *statement, int column);
sqlite3_int64 sqlite3_column_int64(sqlite3_stmt *statement, int column);
int sqlite3_column_int(sqlite3_stmt *statement, int column);
double sqlite3_column_double(sqlite3_stmt *statement, int column);
const unsigned char *sqlite3_column_text(sqlite3_stmt *statement, int column);
const void *sqlite3_column_text16(sqlite3_stmt *statement, int column);
const void *sqlite3_column_blob(sqlite3_stmt *statement, int column);
int sqlite3_column_bytes(sqlite3_stmt *statement, int column);
int sqlite3_column_bytes16(sqlite3_stmt *statement, int column);
sqlite3_value *sqlite3_column_value(sqlite3_stmt *statement, int column);
const char *sqlite3_sql(sqlite3_stmt *statement);
char *sqlite3_expanded_sql(sqlite3_stmt *statement);
const char *sqlite3_normalized_sql(sqlite3_stmt *statement);
int sqlite3_stmt_readonly(sqlite3_stmt *statement);
int sqlite3_stmt_isexplain(sqlite3_stmt *statement);
int sqlite3_stmt_explain(sqlite3_stmt *statement, int mode);
int sqlite3_stmt_busy(sqlite3_stmt *statement);
int sqlite3_expired(sqlite3_stmt *statement);
sqlite3 *sqlite3_db_handle(sqlite3_stmt *statement);
sqlite3_stmt *sqlite3_next_stmt(sqlite3 *db, sqlite3_stmt *statement);
int sqlite3_stmt_status(sqlite3_stmt *statement, int kind, int reset);
int sqlite3_stmt_scanstatus(sqlite3_stmt *statement, int loop_at, int kind, void *answer);
int sqlite3_stmt_scanstatus_v2(
    sqlite3_stmt *statement, int loop_at, int kind, int flags, void *answer);
void sqlite3_stmt_scanstatus_reset(sqlite3_stmt *statement);
int sqlite3_table_column_metadata(
    sqlite3 *db, const char *schema, const char *table, const char *column,
    const char **declared_type, const char **collation, int *not_null, int *primary_key,
    int *auto_increment);
int sqlite3_value_type(sqlite3_value *value);
int sqlite3_value_numeric_type(sqlite3_value *value);
sqlite3_int64 sqlite3_value_int64(sqlite3_value *value);
int sqlite3_value_int(sqlite3_value *value);
double sqlite3_value_double(sqlite3_value *value);
const unsigned char *sqlite3_value_text(sqlite3_value *value);
const void *sqlite3_value_text16(sqlite3_value *value);
const void *sqlite3_value_text16le(sqlite3_value *value);
const void *sqlite3_value_text16be(sqlite3_value *value);
const void *sqlite3_value_blob(sqlite3_value *value);
int sqlite3_value_bytes(sqlite3_value *value);
int sqlite3_value_bytes16(sqlite3_value *value);
void *sqlite3_value_pointer(sqlite3_value *value, const char *kind);
unsigned int sqlite3_value_subtype(sqlite3_value *value);
int sqlite3_value_nochange(sqlite3_value *value);
int sqlite3_value_frombind(sqlite3_value *value);
int sqlite3_value_encoding(sqlite3_value *value);
sqlite3_value *sqlite3_value_dup(const sqlite3_value *value);
void sqlite3_value_free(sqlite3_value *value);
int sqlite3_create_function_v2(
    sqlite3 *db, const char *name, int arguments, int representation, void *data,
    void (*function)(sqlite3_context *, int, sqlite3_value **),
    void (*step)(sqlite3_context *, int, sqlite3_value **), void (*last)(sqlite3_context *),
    void (*destroy)(void *));
int sqlite3_create_function(
    sqlite3 *db, const char *name, int arguments, int representation, void *data,
    void (*function)(sqlite3_context *, int, sqlite3_value **),
    void (*step)(sqlite3_context *, int, sqlite3_value **), void (*last)(sqlite3_context *));
int sqlite3_create_function16(
    sqlite3 *db, const void *name, int arguments, int representation, void *data,
    void (*function)(sqlite3_context *, int, sqlite3_value **),
    void (*step)(sqlite3_context *, int, sqlite3_value **), void (*last)(sqlite3_context *));
int sqlite3_create_window_function(
    sqlite3 *db, const char *name, int arguments, int representation, void *data,
    void (*step)(sqlite3_context *, int, sqlite3_value **), void (*last)(sqlite3_context *),
    void (*value)(sqlite3_context *), void (*inverse)(sqlite3_context *, int, sqlite3_value **),
    void (*destroy)(void *));
int sqlite3_overload_function(sqlite3 *db, const char *name, int arguments);
int sqlite3_create_collation_v2(
    sqlite3 *db, const char *name, int encoding, void *data,
    int (*compare)(void *, int, const void *, int, const void *), void (*destroy)(void *));
int sqlite3_create_collation(
    sqlite3 *db, const char *name, int encoding, void *data,
    int (*compare)(void *, int, const void *, int, const void *));
int sqlite3_create_collation16(
    sqlite3 *db, const void *name, int encoding, void *data,
    int (*compare)(void *, int, const void *, int, const void *));
int sqlite3_collation_needed(
    sqlite3 *db, void *argument, void (*function)(void *, sqlite3 *, int, const char *));
int sqlite3_collation_needed16(
    sqlite3 *db, void *argument, void (*function)(void *, sqlite3 *, int, const void *));
void sqlite3_result_null(sqlite3_context *context);
void sqlite3_result_int(sqlite3_context *context, int value);
void sqlite3_result_int64(sqlite3_context *context, sqlite3_int64 value);
void sqlite3_result_double(sqlite3_context *context, double value);
void sqlite3_result_text(
    sqlite3_context *context, const char *text, int length, void (*destructor)(void *));
void sqlite3_result_text64(
    sqlite3_context *context, const char *text, sqlite3_uint64 length, void (*destructor)(void *),
    unsigned char encoding);
void sqlite3_result_text16(
    sqlite3_context *context, const void *text, int length, void (*destructor)(void *));
void sqlite3_result_text16le(
    sqlite3_context *context, const void *text, int length, void (*destructor)(void *));
void sqlite3_result_text16be(
    sqlite3_context *context, const void *text, int length, void (*destructor)(void *));
void sqlite3_result_str(sqlite3_context *context, sqlite3_str *text, int flags);
void sqlite3_result_blob(
    sqlite3_context *context, const void *blob, int length, void (*destructor)(void *));
void sqlite3_result_blob64(
    sqlite3_context *context, const void *blob, sqlite3_uint64 length,
    void (*destructor)(void *));
void sqlite3_result_zeroblob(sqlite3_context *context, int length);
int sqlite3_result_zeroblob64(sqlite3_context *context, sqlite3_uint64 length);
void sqlite3_result_value(sqlite3_context *context, sqlite3_value *value);
void sqlite3_result_pointer(
    sqlite3_context *context, void *pointer, const char *kind, void (*destructor)(void *));
void sqlite3_result_subtype(sqlite3_context *context, unsigned int subtype);
void sqlite3_result_error(sqlite3_context *context, const char *message, int length);
void sqlite3_result_error16(sqlite3_context *context, const void *message, int length);
void sqlite3_result_error_code(sqlite3_context *context, int code);
void sqlite3_result_error_toobig(sqlite3_context *context);
void sqlite3_result_error_nomem(sqlite3_context *context);
void *sqlite3_user_data(sqlite3_context *context);
sqlite3 *sqlite3_context_db_handle(sqlite3_context *context);
void *sqlite3_aggregate_context(sqlite3_context *context, int bytes);
int sqlite3_aggregate_count(sqlite3_context *context);
void sqlite3_set_auxdata(sqlite3_context *context, int place, void *data, void (*destroy)(void *));
void *sqlite3_get_auxdata(sqlite3_context *context, int place);
void *sqlite3_commit_hook(sqlite3 *db, int (*function)(void *), void *argument);
void *sqlite3_rollback_hook(sqlite3 *db, void (*function)(void *), void *argument);
void *sqlite3_update_hook(
    sqlite3 *db, void (*function)(void *, int, const char *, const char *, sqlite3_int64),
    void *argument);
void *sqlite3_preupdate_hook(
    sqlite3 *db,
    void (*function)(void *, sqlite3 *, int, const char *, const char *, sqlite3_int64, sqlite3_int64),
    void *argument);
int sqlite3_preupdate_old(sqlite3 *db, int column, sqlite3_value **answer);
int sqlite3_preupdate_new(sqlite3 *db, int column, sqlite3_value **answer);
int sqlite3_preupdate_count(sqlite3 *db);
int sqlite3_preupdate_depth(sqlite3 *db);
int sqlite3_preupdate_blobwrite(sqlite3 *db);
void *sqlite3_wal_hook(
    sqlite3 *db, int (*function)(void *, sqlite3 *, const char *, int), void *argument);
int sqlite3_set_authorizer(
    sqlite3 *db,
    int (*function)(void *, int, const char *, const char *, const char *, const char *),
    void *argument);
int sqlite3_trace_v2(
    sqlite3 *db, unsigned int mask, int (*function)(unsigned int, void *, void *, void *),
    void *argument);
void *sqlite3_trace(sqlite3 *db, void (*function)(void *, const char *), void *argument);
void *sqlite3_profile(
    sqlite3 *db, void (*function)(void *, const char *, sqlite3_uint64), void *argument);
void sqlite3_progress_handler(sqlite3 *db, int steps, int (*function)(void *), void *argument);
int sqlite3_busy_handler(sqlite3 *db, int (*function)(void *, int), void *argument);
int sqlite3_busy_timeout(sqlite3 *db, int milliseconds);
int sqlite3_setlk_timeout(sqlite3 *db, int milliseconds, int flags);
int sqlite3_autovacuum_pages(
    sqlite3 *db,
    unsigned int (*function)(void *, const char *, unsigned int, unsigned int, unsigned int),
    void *argument, void (*destroy)(void *));
int sqlite3_unlock_notify(sqlite3 *db, void (*function)(void **, int), void *argument);
int sqlite3_blob_open(
    sqlite3 *db, const char *schema, const char *table, const char *column, sqlite3_int64 rowid,
    int writes, sqlite3_blob **answer);
int sqlite3_blob_reopen(sqlite3_blob *blob, sqlite3_int64 rowid);
int sqlite3_blob_close(sqlite3_blob *blob);
int sqlite3_blob_bytes(sqlite3_blob *blob);
int sqlite3_blob_read(sqlite3_blob *blob, void *buffer, int length, int offset);
int sqlite3_blob_write(sqlite3_blob *blob, const void *bytes, int length, int offset);
sqlite3_backup *sqlite3_backup_init(
    sqlite3 *destination, const char *destination_name, sqlite3 *source, const char *source_name);
int sqlite3_backup_step(sqlite3_backup *backup, int pages);
int sqlite3_backup_finish(sqlite3_backup *backup);
int sqlite3_backup_remaining(sqlite3_backup *backup);
int sqlite3_backup_pagecount(sqlite3_backup *backup);
unsigned char *sqlite3_serialize(
    sqlite3 *db, const char *schema, sqlite3_int64 *size, unsigned int flags);
int sqlite3_deserialize(
    sqlite3 *db, const char *schema, unsigned char *bytes, sqlite3_int64 length,
    sqlite3_int64 room, unsigned int flags);
int sqlite3_wal_checkpoint_v2(sqlite3 *db, const char *schema, int mode, int *log, int *copied);
int sqlite3_wal_checkpoint(sqlite3 *db, const char *schema);
int sqlite3_wal_autocheckpoint(sqlite3 *db, int pages);
int sqlite3_snapshot_get(sqlite3 *db, const char *schema, sqlite3_snapshot **answer);
int sqlite3_snapshot_open(sqlite3 *db, const char *schema, sqlite3_snapshot *snapshot);
void sqlite3_snapshot_free(sqlite3_snapshot *snapshot);
int sqlite3_snapshot_cmp(sqlite3_snapshot *first, sqlite3_snapshot *second);
int sqlite3_snapshot_recover(sqlite3 *db, const char *schema);
int sqlite3_db_cacheflush(sqlite3 *db);
int sqlite3_db_release_memory(sqlite3 *db);
int sqlite3_vtab_config(sqlite3 *db, int setting, ...);
int sqlite3_create_module_v2(
    sqlite3 *db, const char *name, const sqlite3_module *module, void *data,
    void (*destroy)(void *));
int sqlite3_create_module(sqlite3 *db, const char *name, const sqlite3_module *module, void *data);
int sqlite3_drop_modules(sqlite3 *db, const char **keep);
int sqlite3_declare_vtab(sqlite3 *db, const char *sql);
int sqlite3_vtab_on_conflict(sqlite3 *db);
int sqlite3_vtab_nochange(sqlite3_context *context);
const char *sqlite3_vtab_collation(sqlite3_index_info *info, int constraint);
int sqlite3_vtab_distinct(sqlite3_index_info *info);
int sqlite3_vtab_in(sqlite3_index_info *info, int constraint, int handle);
int sqlite3_vtab_in_first(sqlite3_value *list, sqlite3_value **answer);
int sqlite3_vtab_in_next(sqlite3_value *list, sqlite3_value **answer);
int sqlite3_vtab_rhs_value(sqlite3_index_info *info, int constraint, sqlite3_value **answer);
int sqlite3_carray_bind_v2(
    sqlite3_stmt *statement, int index, void *items, int count, int kind, void (*destroy)(void *),
    void *argument);
int sqlite3_carray_bind(
    sqlite3_stmt *statement, int index, void *items, int count, int kind,
    void (*destroy)(void *));
sqlite3_vfs *sqlite3_vfs_find(const char *name);
int sqlite3_vfs_register(sqlite3_vfs *vfs, int is_default);
int sqlite3_vfs_unregister(sqlite3_vfs *vfs);
sqlite3_file *sqlite3_database_file_object(const char *name);
sqlite3_mutex *sqlite3_mutex_alloc(int kind);
void sqlite3_mutex_free(sqlite3_mutex *mutex);
void sqlite3_mutex_enter(sqlite3_mutex *mutex);
int sqlite3_mutex_try(sqlite3_mutex *mutex);
void sqlite3_mutex_leave(sqlite3_mutex *mutex);
int sqlite3_mutex_held(sqlite3_mutex *mutex);
int sqlite3_mutex_notheld(sqlite3_mutex *mutex);
void *sqlite3_malloc(int bytes);
void *sqlite3_malloc64(sqlite3_uint64 bytes);
void *sqlite3_realloc(void *memory, int bytes);
void *sqlite3_realloc64(void *memory, sqlite3_uint64 bytes);
void sqlite3_free(void *memory);
sqlite3_uint64 sqlite3_msize(void *memory);
sqlite3_int64 sqlite3_memory_used(void);
sqlite3_int64 sqlite3_memory_highwater(int reset);
sqlite3_int64 sqlite3_soft_heap_limit64(sqlite3_int64 bytes);
sqlite3_int64 sqlite3_hard_heap_limit64(sqlite3_int64 bytes);
void sqlite3_soft_heap_limit(int bytes);
int sqlite3_release_memory(int bytes);
int sqlite3_memory_alarm(
    void (*alarm)(void *, sqlite3_int64, int), void *argument, sqlite3_int64 threshold);
void sqlite3_str_appendf(sqlite3_str *text, const char *format, ...);
void sqlite3_str_vappendf(sqlite3_str *text, const char *format, va_list arguments);
char *sqlite3_mprintf(const char *format, ...);
char *sqlite3_vmprintf(const char *format, va_list arguments);
char *sqlite3_snprintf(int size, char *buffer, const char *format, ...);
char *sqlite3_vsnprintf(int size, char *buffer, const char *format, va_list arguments);
sqlite3_str *sqlite3_str_new(sqlite3 *db);
char *sqlite3_str_finish(sqlite3_str *text);
void sqlite3_str_free(sqlite3_str *text);
void sqlite3_str_append(sqlite3_str *text, const char *more, int length);
void sqlite3_str_appendall(sqlite3_str *text, const char *more);
void sqlite3_str_appendchar(sqlite3_str *text, int times, char byte);
void sqlite3_str_reset(sqlite3_str *text);
void sqlite3_str_truncate(sqlite3_str *text, int length);
int sqlite3_str_errcode(sqlite3_str *text);
int sqlite3_str_length(sqlite3_str *text);
char *sqlite3_str_value(sqlite3_str *text);
void sqlite3_log(int code, const char *format, ...);
const char *sqlite3_libversion(void);
int sqlite3_libversion_number(void);
const char *sqlite3_sourceid(void);
int sqlite3_threadsafe(void);
const char *sqlite3_errstr(int code);
int sqlite3_initialize(void);
int sqlite3_shutdown(void);
int sqlite3_os_init(void);
int sqlite3_os_end(void);
int sqlite3_sleep(int milliseconds);
const char *sqlite3_compileoption_get(int place);
int sqlite3_keyword_count(void);
int sqlite3_global_recover(void);
void sqlite3_thread_cleanup(void);
int sqlite3_stricmp(const char *first, const char *second);
int sqlite3_strnicmp(const char *first, const char *second, int length);
int sqlite3_strglob(const char *pattern, const char *text);
int sqlite3_strlike(const char *pattern, const char *text, unsigned int escape);
void sqlite3_randomness(int length, void *buffer);
int sqlite3_compileoption_used(const char *name);
int sqlite3_keyword_name(int place, const char **name, int *length);
int sqlite3_keyword_check(const char *name, int length);
int sqlite3_complete(const char *sql);
int sqlite3_complete16(const void *sql);
sqlite3_int64 sqlite3_incomplete(const char *sql);
void sqlite3_activate_cerod(const char *passphrase);
int sqlite3_config(int setting, ...);
int sqlite3_db_config(sqlite3 *db, int setting, ...);
int sqlite3_test_control(int request, ...);
int sqlite3_enable_shared_cache(int on);
int sqlite3_status64(int kind, sqlite3_int64 *now, sqlite3_int64 *most, int reset);
int sqlite3_status(int kind, int *now, int *most, int reset);
int sqlite3_db_status64(sqlite3 *db, int kind, sqlite3_int64 *now, sqlite3_int64 *most, int reset);
int sqlite3_db_status(sqlite3 *db, int kind, int *now, int *most, int reset);
int sqlite3_file_control(sqlite3 *db, const char *schema, int request, void *argument);
int sqlite3_enable_load_extension(sqlite3 *db, int on);
int sqlite3_load_extension(sqlite3 *db, const char *path, const char *entry, char **errmsg);
int sqlite3_auto_extension(void (*entry)(void));
int sqlite3_cancel_auto_extension(void (*entry)(void));
void sqlite3_reset_auto_extension(void);
int sqlite3session_create(sqlite3 *db, const char *schema, sqlite3_session **answer);
void sqlite3session_delete(sqlite3_session *session);
int sqlite3session_object_config(sqlite3_session *session, int setting, void *argument);
int sqlite3session_enable(sqlite3_session *session, int on);
int sqlite3session_indirect(sqlite3_session *session, int on);
int sqlite3session_attach(sqlite3_session *session, const char *table);
void sqlite3session_table_filter(
    sqlite3_session *session, int (*filter)(void *, const char *), void *argument);
int sqlite3session_changeset(sqlite3_session *session, int *length, void **answer);
int sqlite3session_changeset_strm(
    sqlite3_session *session, int (*output)(void *, const void *, int), void *argument);
int sqlite3session_patchset(sqlite3_session *session, int *length, void **answer);
int sqlite3session_patchset_strm(
    sqlite3_session *session, int (*output)(void *, const void *, int), void *argument);
sqlite3_int64 sqlite3session_changeset_size(sqlite3_session *session);
int sqlite3session_diff(
    sqlite3_session *session, const char *from, const char *table, char **errmsg);
int sqlite3session_isempty(sqlite3_session *session);
sqlite3_int64 sqlite3session_memory_used(sqlite3_session *session);
int sqlite3session_config(int setting, void *argument);
int sqlite3changeset_start(sqlite3_changeset_iter **answer, int length, void *bytes);
int sqlite3changeset_start_v2(sqlite3_changeset_iter **answer, int length, void *bytes, int flags);
int sqlite3changeset_start_strm(
    sqlite3_changeset_iter **answer, int (*input)(void *, void *, int *), void *argument);
int sqlite3changeset_start_v2_strm(
    sqlite3_changeset_iter **answer, int (*input)(void *, void *, int *), void *argument,
    int flags);
int sqlite3changeset_next(sqlite3_changeset_iter *iterator);
int sqlite3changeset_op(
    sqlite3_changeset_iter *iterator, const char **table, int *columns, int *operation,
    int *indirect);
int sqlite3changeset_pk(sqlite3_changeset_iter *iterator, unsigned char **key, int *columns);
int sqlite3changeset_old(sqlite3_changeset_iter *iterator, int column, sqlite3_value **answer);
int sqlite3changeset_new(sqlite3_changeset_iter *iterator, int column, sqlite3_value **answer);
int sqlite3changeset_conflict(sqlite3_changeset_iter *iterator, int column, sqlite3_value **answer);
int sqlite3changeset_fk_conflicts(sqlite3_changeset_iter *iterator, int *answer);
int sqlite3changeset_finalize(sqlite3_changeset_iter *iterator);
int sqlite3changeset_invert(int length, const void *bytes, int *answer_length, void **answer);
int sqlite3changeset_invert_strm(
    int (*input)(void *, void *, int *), void *input_argument,
    int (*output)(void *, const void *, int), void *argument);
int sqlite3changeset_concat(
    int first_length, void *first, int second_length, void *second, int *answer_length,
    void **answer);
int sqlite3changeset_concat_strm(
    int (*first)(void *, void *, int *), void *first_argument,
    int (*second)(void *, void *, int *), void *second_argument,
    int (*output)(void *, const void *, int), void *argument);
int sqlite3changeset_apply(
    sqlite3 *db, int length, void *bytes, int (*filter)(void *, const char *),
    int (*conflict)(void *, int, sqlite3_changeset_iter *), void *argument);
int sqlite3changeset_apply_v2(
    sqlite3 *db, int length, void *bytes, int (*filter)(void *, const char *),
    int (*conflict)(void *, int, sqlite3_changeset_iter *), void *argument, void **rebase,
    int *rebase_length, int flags);
int sqlite3changeset_apply_v3(
    sqlite3 *db, int length, void *bytes, int (*filter)(void *, sqlite3_changeset_iter *),
    int (*conflict)(void *, int, sqlite3_changeset_iter *), void *argument, void **rebase,
    int *rebase_length, int flags);
int sqlite3changeset_apply_strm(
    sqlite3 *db, int (*input)(void *, void *, int *), void *input_argument,
    int (*filter)(void *, const char *), int (*conflict)(void *, int, sqlite3_changeset_iter *),
    void *argument);
int sqlite3changeset_apply_v2_strm(
    sqlite3 *db, int (*input)(void *, void *, int *), void *input_argument,
    int (*filter)(void *, const char *), int (*conflict)(void *, int, sqlite3_changeset_iter *),
    void *argument, void **rebase, int *rebase_length, int flags);
int sqlite3changeset_apply_v3_strm(
    sqlite3 *db, int (*input)(void *, void *, int *), void *input_argument,
    int (*filter)(void *, sqlite3_changeset_iter *),
    int (*conflict)(void *, int, sqlite3_changeset_iter *), void *argument, void **rebase,
    int *rebase_length, int flags);
int sqlite3changegroup_new(sqlite3_changegroup **answer);
void sqlite3changegroup_delete(sqlite3_changegroup *group);
int sqlite3changegroup_schema(sqlite3_changegroup *group, sqlite3 *db, const char *schema);
int sqlite3changegroup_config(sqlite3_changegroup *group, int setting, void *argument);
int sqlite3changegroup_add(sqlite3_changegroup *group, int length, void *bytes);
int sqlite3changegroup_add_strm(
    sqlite3_changegroup *group, int (*input)(void *, void *, int *), void *argument);
int sqlite3changegroup_add_change(sqlite3_changegroup *group, sqlite3_changeset_iter *iterator);
int sqlite3changegroup_output(sqlite3_changegroup *group, int *length, void **answer);
int sqlite3changegroup_output_strm(
    sqlite3_changegroup *group, int (*output)(void *, const void *, int), void *argument);
int sqlite3changegroup_change_begin(
    sqlite3_changegroup *group, int operation, const char *table, int indirect, char **errmsg);
int sqlite3changegroup_change_int64(
    sqlite3_changegroup *group, int is_new, int column, sqlite3_int64 value);
int sqlite3changegroup_change_null(sqlite3_changegroup *group, int is_new, int column);
int sqlite3changegroup_change_double(
    sqlite3_changegroup *group, int is_new, int column, double value);
int sqlite3changegroup_change_text(
    sqlite3_changegroup *group, int is_new, int column, const char *text, int length);
int sqlite3changegroup_change_blob(
    sqlite3_changegroup *group, int is_new, int column, const void *bytes, int length);
int sqlite3changegroup_change_finish(sqlite3_changegroup *group, int discards, char **errmsg);
int sqlite3rebaser_create(sqlite3_rebaser **answer);
int sqlite3rebaser_configure(sqlite3_rebaser *rebaser, int length, const void *bytes);
int sqlite3rebaser_rebase(
    sqlite3_rebaser *rebaser, int length, const void *bytes, int *answer_length, void **answer);
int sqlite3rebaser_rebase_strm(
    sqlite3_rebaser *rebaser, int (*input)(void *, void *, int *), void *input_argument,
    int (*output)(void *, const void *, int), void *argument);
void sqlite3rebaser_delete(sqlite3_rebaser *rebaser);

#ifdef _WIN32
int sqlite3_win32_set_directory8(unsigned long kind, const char *path);
int sqlite3_win32_set_directory16(unsigned long kind, const void *path);
int sqlite3_win32_set_directory(unsigned long kind, void *path);
#endif

extern const char sqlite3_version[];
extern char *sqlite3_temp_directory;
extern char *sqlite3_data_directory;

#ifdef __cplusplus
}
#endif

#endif
