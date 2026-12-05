-- ferroping 0003: what the job said when it failed.
--
-- A status change caused by a `fail` or non-zero exit-code ping keeps the end of
-- that ping's body (at most 500 characters), so its alert can show it even after
-- the ping itself is trimmed from history. NULL for every other status change and
-- for rows written before this migration. Adding a nullable column rewrites
-- nothing, so this is instant on any size of database.
ALTER TABLE flips ADD COLUMN detail TEXT;
