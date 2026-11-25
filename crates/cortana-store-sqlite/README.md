# cortana-store-sqlite

`SqliteTapeStore::open` opens a SQLite database on a local filesystem and creates the tape schema in an empty database. Use it as a `cortana_core::TapeStore` to append and read named tapes. Its async methods use Tokio's blocking pool.

`SqliteTapeStore::import_jsonl` imports a directory of legacy tapes in one transaction and returns the counts of inserted, extended, and skipped tapes and imported entries. You can repeat the import with the same directory. A divergent tape aborts the import.

Open the database with `sqlite3 -readonly PATH` to query the `transcript` view. For example, this lists the most recent failed tool calls.

```sql
SELECT local_time, tape, id, name, substr(text, 1, 80) FROM transcript
WHERE role = 'tool' AND is_error = 1 ORDER BY seq DESC LIMIT 20;
```
