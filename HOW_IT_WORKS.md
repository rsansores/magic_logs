# How it works

magic_logs writes SQL and nothing else: a migration, once, and a query per
question. It holds no connection, runs no task and keeps no state. What
runs in the background — compression, the counts' refresh — is
TimescaleDB's own job scheduler, set up by the migration. The
[golden files](magic_logs/tests/golden/) hold, word for word, what it
writes for a table with every attribute.

## The tables

The host's table becomes a hypertable: one chunk per `chunk` (a day), each
a table of its own with its own indexes. The migration creates its indexes
with `create_default_indexes => false`, and makes its own:

- `(time DESC, id DESC)`: a page, newest first. The id breaks ties between
  rows of one instant, so a page ends at one row and the next begins after
  it.
- `(field, time DESC, id DESC)` for the `top` and every `indexed` field: a
  page narrowed to one unit, or to a rare kind, walks only those rows.

A chunk older than `compress_after` (two days) is compressed into the
columnstore, ordered by `time DESC, id DESC` and segmented by `segment_by`
(the entity most pages narrow to): about twelve to one on the first host's
events, and a compressed chunk is read in that order without sorting.
`segment_by` may name several columns: a segment then holds one value of
each, and a filter on any of them skips the segments that hold another
without decompressing them. A table whose rows are of several kinds, most
questions asking about one, segments by the kind too (see
[what it costs](#ranges-sparse-indexes-and-segments)).

A field's `minmax` or `bloom` is its sparse index: per batch of a
compressed chunk (a thousand rows of a segment), its least and greatest
value, or a bloom filter of its values. A filter on the field skips the
batches that cannot hold a match: a bloom serves a filter of one value on
every release, and of several (`= ANY`) from 2.31. The migration declares
them from 2.22.1 on; on 2.21 the migration leaves them out, and a chunk keeps
only those TimescaleDB makes of itself, for a column with an index.

Declaring any replaces those TimescaleDB makes of itself for indexed
columns, so the migration declares them too: a `minmax` of an indexed time,
date, `numeric`, `smallint`, float, boolean, `money`, bit string, text
search type or `"char"`, a bloom of any other. What is
lost is what it makes for an index of the host's own, and the blooms it
makes of several columns of one index, the primary key's among them.

A table that counts nothing — no `level`, no `facet`, no `top` — stops
here: the hypertable, its indexes and its columnstore, read through its
view. It has no counts, and every question reads its rows.

Continuous aggregates — the counts — read it, two families of two:

| relation | bucket | kept by | read for |
|---|---|---|---|
| `<name>_hourly` | an hour | the tenant, the scope, the level, every `facet` | hours |
| `<name>_daily` | a day, from the hourly | the same | days |
| `<name>_hourly_<top>` | an hour | the tenant, the `top`, the scope, the level, every `per_top` facet; first and last time | a question naming the `top`, grouped |
| `<name>_daily_<top>` | a day, from the hourly per `top` | the same | the same, by day |

A `top` ending in `_id` names its counts without it: `unit_id` gives
`events_hourly_unit`. Each daily count is a continuous aggregate over its
hourly one, so a day is summed from 24 rows, not from its events.

## The refresh

Every count is refreshed over all of history (`start_offset => NULL`): the
hourly ones every five minutes up to an hour ago, the daily ones every
hour up to a day ago. TimescaleDB keeps a log of which buckets
changed since the last refresh, so a refresh with nothing new costs
milliseconds (about 30 ms on the first host's 300 million rows), and one
after a late row recounts only the buckets that row fell in, however old.
What lies past the counts' watermark — the end of the last refresh — is
read from the rows (`materialized_only = false`): a count always includes
the last hour. A policy refreshes a long history in batches, oldest first,
so the watermark only ever moves over what is counted (TimescaleDB's
default is newest first, which moved it past history still to count:
after a migration over existing rows, every answer came up short until
the last batch landed).

A refresh of your own (after a backfill, say) ends where the policy's
would: `CALL refresh_continuous_aggregate('…_hourly', NULL, now() -
interval '1 hour')`, the daily one at `now() - interval '1 day'` — each
hourly count before its daily one, the pair per `top` too. While a policy
job refreshes the same count, yours fails with SQLSTATE `55P03`: retry it
once the job is done. (Unscheduling the job with `alter_job` stops it
mid-batch, and on some releases refuses a hierarchical count's policy.)
One that ends later (`NULL`, or in the future) moves the watermark
past now: a row that arrives in a bucket already counted is not read from
the rows, and waits for the policy to reach that bucket — up to two days
for the daily counts.

What a late row costs, measured: 1,000 rows sixty days late, into a new
chunk, 30 ms; 1,000 rows into a compressed day twenty days back, 13 s, the
whole day recounted; a backlog of 105,000 rows spread over twenty-one
days, about six minutes. That runs in the background job, not in a reader's
request, and a fleet of devices that reconnect after weeks keeps the job
busy rather than the readers waiting. No window is cut off: a late row is
counted by the next refresh of each count — within five minutes for the
hourly and per-`top` counts, within the hour for the daily — and until then
the counts of its bucket are short of the rows by it. A row past the
watermark is counted at once (real-time aggregation).

## Which question reads what

A question names a window, what some fields must be — one of some values,
or between two bounds — and maybe a search. A search, or a field no count
keeps (a `filter`), reads the rows. A range of a counted field is answered
by the counts like its values are: a count keeps the field's value, so
`kind BETWEEN a AND m` is the same condition on either. Otherwise
the counts answer, from the family that keeps every field named: the
hourly and daily counts, or — when the question names the `top`, or
groups by it — those per `top`.

- A **histogram** (`histogram_tier`) reads the daily counts for a step of
  whole days, the hourly ones for whole hours, and the rows for a finer
  step. Its bars are stacked by a field: the table's `stack`, or its
  `level`, or any field a question names (`histogram_by`); a stack no count
  keeps reads the rows, as a filter on it would. It counts every bucket of its step the window touches, whole:
  `[time_bucket(step, from), time_bucket(step, to − 1µs) + step)`, the same
  bounds on the counts and on the rows, so each bar is exactly its
  bucket's count whichever it reads.
- A **facet** and a **group** are exact: the window is split into
  [`parts`](https://docs.rs/magic_logs/latest/magic_logs/fn.parts.html) —
  the whole days inside it from the daily counts, the whole hours beside
  them from the hourly ones, the minutes at either end from the rows — and
  the parts are summed. A window inside one hour is read from the rows
  alone. A group's first and last row are those of the window.
- A **page** always reads the rows.

A window from 10:20 on the 1st to 05:10 on the 3rd is read as 10:20–11:00
from the rows, 11:00–00:00 from the hourly counts, the 2nd from the daily
counts, 00:00–05:00 from the hourly counts and 05:00–05:10 from the rows:
what it costs is a day of daily rows, a day of hourly rows and at most two
hours of the rows themselves, whatever its length.

## Facets

A facet counts each value of one field under every other field's filter
but its own: with `kind = door` chosen, the `kind` facet still counts every
kind, so a reader sees what choosing a second would add. Each field is
summed over its own parts — its own filter left out, so its parts may read
other tables than its neighbours' — and the fields are one statement
(`UNION ALL`): one round trip.

## Pages

`page` is keyset: `WHERE time <= cursor.time AND (time, id) < (cursor)
ORDER BY time DESC, id DESC LIMIT n`. The first condition says the same as
the second, in the form TimescaleDB excludes chunks — and compressed
segments — by: without it, a page in history opens every chunk newer than
its cursor. Page fifty costs what page one costs. An id type the host's
column has (`uuid`, `bigint`) is cast from the cursor's text, so the cursor
crosses an HTTP boundary as a string. There is no total: the window's
count is any facet's sum (the level's, with nothing chosen of it — or the
chosen values' counts when something is). The histogram's sum counts the
whole buckets the window touches, which may reach past it.

A cursor is written as text — the time in whole microseconds since the
epoch, a `.`, the id — in one spelling, and read back the same (`Display`,
`FromStr`). A microsecond is what PostgreSQL keeps, so a row's cursor reads
back equal. Any other spelling (`+1…`, `01…`, `-0…`) is refused, and so is a
time before the earliest a `timestamptz` holds (4714 BC), before any
database sees it.

## Neighbours

`around` reads the rows either side of one row by the page's own order:
`(time, id) < (row)` newest first for those before, `(time, id) >= (row)`
oldest first for the row and those after, each `LIMIT`ed, then put oldest
first. TimescaleDB excludes chunks, and compressed batches, by a plain
comparison of the time, not by the row comparison, so each half is also
bounded on both sides in that form: `time >= row - span AND time <= row`
before, `time >= row AND time <= row + span` after. Without the bound at
the row, the half before would open every chunk newer than the row and the
half after every chunk older; with it, a row a month old reads the chunks
of its span alone (a test counts them in the plan). A span reaching past
what PostgreSQL holds is cut to its ends, so a huge span means every row
either side, not a refused timestamp. Two rows of one instant are each
other's neighbours, ordered by id, not lost. The `top` is a value bound into
both halves, not a sub-select of the row's: a compressed chunk segmented by
the `top` skips the other segments only for a value it knows when the plan
starts. So a host reads the row first — `record`, by its id within a window
of its time, which bounds the chunks read — and asks `around` with what the
row holds.

## Governing

magic_logs owns no authorization, and the tables cannot carry it:
TimescaleDB refuses a continuous aggregate over a table with row-level
security, and refuses a columnstore on one (in either order). So every
relation is read through a view, in `view_schema`, that the host writes —
the migration calls `govern` once per relation, and only those views are
granted to the roles a request runs as. The `scope` column is kept in
every count so a view can narrow each the same way: a reader of one
district sees its district's counts, not the tenant's.

A view's predicate runs on every query, and how it is written decides
what the query costs. On the first host, four facets over a month of
hourly counts:

| predicate | ms |
|---|---|
| per row, in a function the planner may not run in parallel | 4,109 |
| once per query (`(SELECT current_setting(…))`, an InitPlan), in parallel | 459 |
| the same, from the daily counts | 33 |

Two rules follow. A setting or a function of the session is wrapped in a
scalar subquery, so it is an InitPlan evaluated once, not a call per row.
A function the predicate calls is `STABLE PARALLEL SAFE` when it is (a read
of tables and settings is), or the whole query runs in one worker.

A view written `WITH CASCADED CHECK OPTION` also judges what is written
through it, as a row-level policy without a `TO` clause would.

## What it costs

The first host, 2026-10-26: 300 million events (2,000 units × 5,000 events
a day × 30 days, 25 kinds, levels 80/15/4/1 %), PostgreSQL 18.6 with
TimescaleDB 2.31, a container of 8 CPUs and 10 GB with 2.5 GB of shared
buffers; p50 of five warm runs, milliseconds, read through governed views.
"Scoped" is a reader of one district: 48 units, 2.4 % of the rows.

| question | 1 day | 7 days | 30 days | scoped, 30 days |
|---|---|---|---|---|
| a page of 100 | 0.5 | 1.1 | 2.0 | 8.4 |
| histogram (hourly, then daily from 7 days) | 14 | 46 | 17 | — |
| four facets (daily from 3 days) | 30 | — | 33 | — |
| grouped, top 50 | ~230¹ | 125 | 303 | 282 |
| a page of one kind and level, with the kind `indexed` | 2 | — | — | 66 |

¹ Exact since groups are counted in parts: from the counts per hour and
`top` and the rows at the window's edges, measured without the governed
view (whole days of the daily counts per `top` took 48 ms, and counted
outside the window).

Storage: an uncompressed day is 4.2 GB, of which 1.3 GB is index;
compressed, 0.4 GB. Thirty days, two of them uncompressed, are 17 GB. The
counts: 92,000 hourly rows a day, 183,000 per day and unit, and 2.2 million
per hour and unit — about a fifth of the rows, 275 MB a day before
compression. Every count has chunks as long as the table's and is
compressed after `compress_after`, as the rows are, in one run ordered by
its bucket: a late row's refresh rewrites only the compressed batches that
hold its bucket. One day's bucket of the counts per day and unit is still
183,000 rows, past the cap TimescaleDB puts on rows one statement may
decompress (100,000) — and before 2.21 that cap stopped the refresh, every
time, in the background. Hence the floor: the migration refuses an older
TimescaleDB by name. The late-row costs above were measured before the
counts were compressed or kept per hour and unit: a late row now
decompresses and recounts a day of those too.
Loading a
10-million-row day takes about 100 s; compressing it, 25 s. Ingesting
through the governed view with foreign keys checked: 58,000 rows a second.

What is still slow:

- a window of an hour at one-minute bars reads the rows: 272 ms, 547 ms
  scoped;
- a page entirely inside compressed history (ten days ending twenty days
  ago) decompresses its chunk to sort it: 960 ms from the table, 2.2 s
  through a governed view;
- grouped over a month counts every unit × kind of every day: about
  1.5 million rows of the per-`top` counts, ~300 ms. Over a day, exact
  from the counts per hour and `top` and the rows at its edges: ~230 ms
  (measured without the governed view; the rows alone took 516 ms).

Before the indexes above, a page of a month took 5–9 s: the newest chunk
had only TimescaleDB's default `(time DESC)` index, and the compressed
chunks were ordered by id, so every page sorted ten million rows.

### Ranges, sparse indexes and segments

The second host's activity table, 2026-11-07: 312 million rows over 30
days, 10.4 million a day — events (96 %), movements (3.8 %, 400,000 a day)
and shift summaries — on the same container as above. A movement's values
are typed columns (`movement_volume NUMERIC(15,3)`, `movement_folio
BIGINT`, a reception unit's `uuid`), each `filter`; reads as a reader of
all, then of one district, 7 days, milliseconds.

| question about movements | segment_by the equipment | and the kind | and sparse indexes |
|---|---|---|---|
| a page, folio = one value | 53 / 399 | 46 / 204 | 48 / 188 |
| a page, volume 5,000–5,010 | 1,473 / 1,479 | 355 / 335 | 256 / 260 |
| histogram, volume ≥ 1,000 | 375 / 362 | 501 / 418 | 505 / 418 |
| facets, one reception unit | 1,380 / 1,374 | 425 / 398 | 414 / 409 |
| the same three pages, ten days of compressed history | 266 / 294 / 3,308 | 36 / 64 / 256 | 21 / 3 / 110 |

- **Segment by what most questions narrow to.** Segmented by the
  equipment alone, every compressed batch mixed events with movements, and
  a question about movements decompressed all 10.4 million rows of a day to
  find 400,000. With the kind in `segment_by`, it skips the events'
  segments: three to fifteen times faster, and the table 8 % smaller.
- **A sparse index is cheap and helps selective filters.** `minmax` on the
  volume and the folio and `bloom` on the reception unit halved what was
  left in compressed history. It does nothing for the two uncompressed
  days, which their indexes serve.
- **What vectorizes.** On 2.31 a filter on a compressed `bigint`,
  `double precision` or `text` (equality) column runs vectorized; on a
  `NUMERIC` column it does not, though its `minmax` still skips batches.
  An expression over a JSONB column gets neither: the same values kept in
  one JSONB column instead of columns ran 1.5 to 8 times slower.
- **A filter matching most rows reads them.** "Volume ≥ 1,000" holds for
  two movements in three: its histogram over 7 days reads 2.8 million rows,
  about half a second whatever the storage, and over 30 days about two.
  No count keeps a range of a field it does not count.
- **Facets are one `GROUP BY` per field, under `UNION ALL`.** The same
  counts as one `GROUP BY GROUPING SETS` read every chunk of the table, not
  the window's: on 2.31 grouping sets lose chunk exclusion (55 s instead
  of 2.2 s).
- **Bound what reads a compressed hypertable by a value, not a subquery.**
  The rows before and after one row, on its equipment, took 2.3 s with the
  equipment read in a subquery and 1.2 ms with it passed as a value:
  TimescaleDB skips segments by a constant, not by what a subquery answers.

## Drift

A released migration file is never edited, so a test that compares the
migration's SQL with a file holds only until the first release. `drift`
asks the database instead: the hypertable's time column and chunk, its
columnstore's segments, order, sparse indexes and policy, every index the
migration makes, each count's columns, refresh, chunks and columnstore, a
count the table should not have, and a view of every relation. One
`Drift` for each difference; none for a table as declared. An index or a
view of the host's beyond these is not a difference, and what a view reads
is the host's. A host runs it in a test, against a database its migrations
made: the declaration changes with a new migration, and the test says
whether that migration did what the declaration now says.

## Operating it

What an operator meets, at the first host's volume (10 million rows a
day):

- **The first refresh.** Over rows the table already held, the policies
  count the whole history the first time they run, in batches of a
  bucket, oldest first: about 20 minutes for the hourly counts of a year
  and 50 for those per hour and unit, scaled from 6 million rows. Until
  they are through, a question over history not counted yet reads the
  rows: right, but slow. The daily counts may run before the hourly ones
  are through, reading what the hourly ones have not counted from the
  rows; they settle on their next run.
- **An interrupted refresh** (a restart, a failover) leaves the buckets of
  its unfinished batch short until the policy's next run or two count
  them again. On 2.22.0 they stayed short for good, which is why the
  migration refuses it.
- **Retuning a refresh** with `alter_job` is refused on 2.22 and 2.23 for
  a daily count (`multiple refresh policies are not supported for
  hierarchical continuous aggregates`); 2.21 and 2.24 or later take it.
- **Retention.** The counts are refreshed over all of history, so a
  refresh after `drop_chunks` on the rows recounts the dropped days from
  nothing: their counts are gone too. Drop rows and counts together
  (`drop_chunks` on each, or a retention policy on each). Counts kept
  longer than their rows need a refresh window shorter than the rows'
  retention (`alter_job(…, config => …)` with a `start_offset`), and a row
  arriving later than that window is then never counted.
- **Late rows** into compressed history insert fast — 300,000 new rows
  into ten compressed days took 5 s — and are recounted as above. Rows re-sent
  that the table already holds (`ON CONFLICT DO NOTHING`) are far slower
  into compressed days — about 1,300 a second, as each conflict check
  reads the compressed batches of every segment: a host whose devices
  re-send on reconnect does well to drop what it already holds before
  inserting.
- **Upgrading TimescaleDB** (`ALTER EXTENSION timescaledb UPDATE`) keeps
  the policies and their settings, and the counts as they were. A table
  migrated on 2.21 has no declared sparse indexes; on 2.22.1 or later,
  `drift` names them, and `ALTER TABLE … SET (timescaledb.sparse_index =
  …)` declares them for the chunks compressed from then on.

