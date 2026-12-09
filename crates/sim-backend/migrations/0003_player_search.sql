-- Player search (adding friends in game): names containing the query or spelled similarly.
-- pg_trgm provides trigram similarity and speeds up `LIKE '%...%'` searches with an index. It is
-- a trusted extension: the database owner (`dme`) can install it. It is installed into the
-- `public` schema and called by qualified name (tests each run in their own schema).
CREATE EXTENSION IF NOT EXISTS pg_trgm SCHEMA public;
CREATE INDEX player_profiles_name_trgm ON player_profiles USING gin (name_key public.gin_trgm_ops);

-- `name_key` drops the combining dot (U+0307) from the lowercase form of U+0130 (capital dotted
-- I): existing keys are updated (if another player already has the resulting key, the row is
-- left as is).
UPDATE player_profiles p SET name_key = replace(p.name_key, chr(775), '')
WHERE strpos(p.name_key, chr(775)) > 0
  AND NOT EXISTS (SELECT 1 FROM player_profiles q WHERE q.name_key = replace(p.name_key, chr(775), ''));
