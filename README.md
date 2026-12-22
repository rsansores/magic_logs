# magic_logs

One PostgreSQL + TimescaleDB time-series table, and the questions a log
explorer asks of it — a page of rows, a histogram, facets with counts,
grouped counts — each answered from the cheapest table that can.

```rust
use magic_logs::{histogram, migration, Bucket, Filter, MagicLog};

// A row says what each of its columns is to an explorer.
#[derive(MagicLog, sqlx::FromRow)]
#[log(name = "events", schema = "fleet", view_schema = "api")]
pub struct Event {
    #[log(id)]
    pub id: Uuid,
    #[log(time)]
    pub at: DateTime<Utc>,
    #[log(scope)]
    pub zone: String,
    #[log(level)]
    pub level: String,
    #[log(facet, per_top, indexed)]
    pub kind: String,
    #[log(top)]
    pub unit: String,
    #[log(search)]
    pub message: String,
}

// Once, in a migration: the table becomes a hypertable, compressed as it
// ages and counted by hour and by day, every relation read through a view
// your authorization writes.
let sql = migration(&Event::SPEC, govern);

// In a handler: a week of one kind, by day — read from the daily counts.
let filter = Filter::new(from, to).with("kind", ["door_opened"]);
let bars: Vec<Bucket> = histogram(&Event::SPEC, &filter, Duration::days(1))?
    .build_query_as()
    .fetch_all(&mut *tx)
    .await?;
```

And [`magic_logs_explorer`](https://github.com/rsansores/magic_logs/tree/main/explorer/), the Vue 3 side without its looks:
the window, the facets, the histogram's geometry and its brush, the pages
— state in your URL, drawn by your own components.

![The explorer's demo: a day of a fleet's events, an incident in the harbor](https://github.com/rsansores/magic_logs/raw/main/explorer/images/explorer.png)

Brushed to the incident and narrowed to errors, grouped by truck:

![The same, brushed to the incident and narrowed to errors, grouped by truck](https://github.com/rsansores/magic_logs/raw/main/explorer/images/explorer-zoomed.png)

Every pixel above is the demo's own markup and stylesheet
([`explorer/demo`](https://github.com/rsansores/magic_logs/tree/main/explorer/demo/)): the package draws
nothing, so it looks like whatever your design system makes of it.

## Requirements

- PostgreSQL 15 or later, with TimescaleDB 2.21 or later — not 2.22.0 —
  under its community license (the columnstore and continuous aggregates
  are not in the Apache-2.0-only build), preloaded. The migration refuses
  any other. The sparse indexes a field declares are made from 2.22.1 on;
  2.21 keeps only those TimescaleDB makes of itself.
- Rust 1.85 or later; sqlx 0.8.
- The table, already there — a plain table, not yet a hypertable — with
  its columns and a primary key that holds the time column (a
  hypertable's unique keys must). Rows it already holds are moved into
  chunks by the migration, which holds the table locked for as long as
  that takes and needs room for a second copy while it does;
  [operating it](https://github.com/rsansores/magic_logs/blob/main/HOW_IT_WORKS.md#operating-it) says what follows.

## Why

A table of events grows by millions of rows a day and is read as an
explorer reads it: how many, of what, when, then the rows themselves. Read
from the rows, every one of those counts scans the window; a month is
hundreds of millions of rows, and a dashboard that counts them takes the
database with it. Paged by offset, the last page reads every page before
it. Kept forever, the table outgrows its disk.

magic_logs makes the table a TimescaleDB hypertable of one-day chunks,
compressed after two days (about twelve to one), with counts kept by hour,
by day, and by hour and by day per entity, refreshed as rows arrive — late ones
included. Each question reads the smallest table that answers it: a month's
histogram reads thirty rows per value, not a billion. A page is keyset,
newest first, from an index.

## What it does, and what it does not

- **One table, counts only.** No joins, no sums or percentiles, no query
  language, no alerting. A question names a window, values or a range of
  the table's own fields, and a search.
- **No authorization of its own, and every read governed.** Each relation —
  the rows and every count — is read through a view your SQL writes (the
  `govern` function the migration calls), in a schema of its own. Row-level
  security cannot sit on a table with a columnstore or under a continuous
  aggregate, so the views are where your rules go; the `scope` column (a
  tenant's district, a team, a zone) is kept in every count so a view can
  narrow each.
- **A histogram's bars are whole buckets.** `histogram` counts every bucket
  of its step the window touches, whole — the first and the last too —
  whether it reads the counts or the rows: each bar is exactly its bucket.
- **Facets and groups are exact.** The window is read in parts: its whole
  days from the daily counts, the whole hours beside them from the hourly
  ones, the minutes at either end from the rows. Each answers what the
  rows answer, for any window. A question that names a field the counts do
  not keep, or a search, reads the rows.
- **Late rows count.** The counts are refreshed over all of history: a
  refresh with nothing new costs milliseconds, and a row that arrives days
  late recounts only the buckets it fell in.
- **No retention of its own.** The counts are refreshed over all of
  history, so dropping old rows drops their counts at the next refresh:
  drop both, or neither. [Operating it](https://github.com/rsansores/magic_logs/blob/main/HOW_IT_WORKS.md#operating-it) has
  the rest.

## Defining a table

```rust
#[derive(MagicLog, sqlx::FromRow)]
#[log(
    name = "events",
    schema = "telemetry",
    view_schema = "api",
    chunk = "1 day",
    compress_after = "2 days",
    segment_by = "unit_id",
    search_with = "f_unaccent"
)]
pub struct Reading {
    #[log(id)]
    pub id: Uuid,
    #[log(time)]
    pub at: DateTime<Utc>,
    #[log(tenant)]
    pub tenant_id: Uuid,
    #[log(scope)]
    pub district_id: Uuid,
    #[log(level, sql = "severity")]
    pub severity: Severity,
    #[log(facet, per_top, indexed)]
    pub kind: String,
    #[log(top)]
    pub unit_id: Uuid,
    #[log(filter)]
    pub operator_id: Option<Uuid>,
    #[log(search)]
    pub description: String,
}
```

| on | key | means |
|---|---|---|
| struct | `name`, `schema` | the table, in a schema only your own work reads (required) |
| struct | `view_schema` | where the readable views live; `public` when left out |
| struct | `chunk`, `compress_after` | `1 day` and `2 days` when left out |
| struct | `segment_by` | the columns, comma-separated, a compressed chunk keeps rows together by: what most questions narrow to (an entity, a kind); a filter on them skips whole segments |
| struct | `stack` | the counted field the histogram is stacked by; the `level` when left out |
| struct | `search_with` | a function both sides of a search pass through (`f_unaccent`, `lower`) |
| struct | `crate` | the path to magic_logs, when you re-export it |
| field | `id`, `time` | the tie-breaker and the time (required) |
| field | `tenant`, `scope` | kept in every count, and filtered like a `facet`; `scope` is what your views narrow readers by. Alone they make no counts |
| field | `level` | counted, and what the histogram is stacked by unless `stack` names another |
| field | `facet` | counted by hour and by day; `per_top` also per `top`; `indexed` (of a `facet` or a `filter`) gets an index of its own |
| field | `top` | the entity counted on its own, by hour and by day: the grouped view's rows |
| field | `filter` | a filter the counts do not keep: naming it reads the rows |
| field | `minmax`, `bloom` | of a column a filter names: what a compressed batch keeps of it, so a filter skips the batches that cannot match — `minmax` its range, for ranges; `bloom` its values, for equality. Made on TimescaleDB 2.22.1 and later, beside those TimescaleDB would have made of each indexed column; those it makes of several columns of one index (the primary key's among them) and for an index of yours are lost. A bloom serves a filter of one value on every release, of several from 2.31 |
| field | `search` | searched as text, every such column |
| field | `sql = "…"` | the SQL type a filter's values are cast to, when the Rust type does not say (an enum): the type itself, not a domain over it, which the checks below cannot see through |

A field with no `#[log(…)]` is still read by a page (it is a column of the
row), and nothing else. The derive refuses what the migration could not
make: `schema` and `view_schema` the same (a view over itself), a counted
column named `bucket`, `events`, `first_at` or `last_at` (the counts' own),
a relation or index name past PostgreSQL's 63 bytes, a sparse index of a
segment_by column, of the time or of the id (a segment holds one value of
the first, and is ordered by the others), a `bloom` of a type with no hash
(`money`, a bit string, a text search type), either sparse index of a type
with neither order nor hash (`json`, `xml`, a geometric type), a `$` in
`name` or `schema`, a `facet` that is the tenant or the scope, and a
`stack` that is not counted.
A field named `r#type` is the column `type`.

A table that counts nothing — no `level`, no `facet`, no `top` — is stored
as its rows alone: the hypertable, its indexes, the columnstore and the
view, no counts. Every question reads its rows.

## Setting up

`migration` prints the SQL, one transaction's worth, for the table as it
stands: the hypertable, the indexes a page reads (`time DESC, id DESC`,
and one per `indexed` field and the `top`), the columnstore and its
policy, its sparse indexes, the four counts with their refresh and
compression policies — none for a table that counts nothing — and, for
each relation (the table and its counts), whatever `govern` writes. Run it from your own
migrations; the [golden copy](https://github.com/rsansores/magic_logs/blob/main/magic_logs/tests/golden/migration.sql) shows
what it writes. A released migration is never edited, so `drift` reads the
database against the declaration, to run in a test after your migrations:
one `Drift` for each way it differs — the chunks, the columnstore, an index,
a count, a policy, a view — and none for a table as declared.

```rust
use magic_logs::Governed;

/// Every relation readable through a view that keeps the reader's zones.
fn govern(g: &Governed) -> String {
    let scope = g.quoted_scope().unwrap_or_else(|| "zone".to_owned());
    format!(
        "CREATE VIEW {} AS SELECT * FROM {} \
          WHERE {scope} = ANY((SELECT string_to_array(current_setting('app.zones', true), ','))::text[]);",
        g.quoted_view(),
        g.quoted_relation(),
    )
}
```

Write the predicate so the planner evaluates it once per query and can run
it in parallel workers: a setting read as `(SELECT current_setting(…))`, a
function marked `STABLE PARALLEL SAFE`. Measured on a month of hourly
counts, four facets took 4.1 s through a predicate evaluated per row in one
worker, and 0.46 s through one evaluated once, in parallel
([how it works](https://github.com/rsansores/magic_logs/blob/main/HOW_IT_WORKS.md#governing)).

## Asking

Each question returns a `sqlx::QueryBuilder` for you to run in your own
transaction — where the settings your views read live.

```rust
use magic_logs::{facets, grouped, page, Cursor, FacetCount, Group};

let filter = Filter::new(from, to)
    .with("level", ["error", "critical"])
    .with("zone", zones)
    .search("seal");

// The newest rows, a page at a time; the next begins after the last row.
let rows: Vec<Event> = page(&Event::SPEC, &filter, after.as_ref(), 100)?
    .build_query_as()
    .fetch_all(&mut *tx)
    .await?;
let after = rows.last().map(|r| Cursor {
    time: r.at,
    id: r.id.to_string(),
});

// Each field's values, each counted under every other field's filter.
let counts: Vec<FacetCount> = facets(&Event::SPEC, &filter, &["level", "kind", "unit"])?
    .build_query_as()
    .fetch_all(&mut *tx)
    .await?;

// The fifty largest unit × kind groups, with their first and last row.
let groups: Vec<Group> = grouped(&Event::SPEC, &filter, "kind", 50)?
    .build_query_as()
    .fetch_all(&mut *tx)
    .await?;
```

A field filtered by a range is `with_condition(field, Condition::Between {
min, max })`, either bound left out; the counts answer it when they keep
the field. `histogram` stacks by the table's `stack`; `histogram_by` by any
field, or by none.

A cursor crosses a URL as text: `cursor.to_string()` writes it
(`1762000000123456.0190…`, the time in whole microseconds and the id, one
spelling) and `text.parse::<Cursor>()` reads it back, refusing any other
spelling, and a time PostgreSQL cannot hold, with a
[`ParseCursorError`](https://docs.rs/magic_logs/latest/magic_logs/struct.ParseCursorError.html).
A row's cursor reads back equal; a time finer than a microsecond is
written cut to it.

One row and what happened around it is two questions: `record(spec, id,
from, to)` finds the row by its id within a window of its time, and
`around(spec, &cursor, top, span, each)` reads up to `each` rows either side
of it within `span`, oldest first — of the row's `top` when given, so a
compressed chunk skips every other `top`'s segments.

| question | reads |
|---|---|
| `page` | the rows, from `(time DESC, id DESC)`, or a field's own index |
| `histogram`, `histogram_by` | the daily counts for a step of whole days, the hourly ones for whole hours (per `top` when it names the `top`); the rows for a finer step, or a stack no count keeps; each bar its bucket, whole |
| `facets` | exact, in parts: whole days from the daily counts, whole hours from the hourly, the edge minutes from the rows; the rows alone for what no count keeps |
| `grouped` | exact, in the same parts of the counts per `top`; the rows alone for what they do not keep |
| `record` | the rows of the chunks the window touches, by the id |
| `around` | the rows of the chunks between the row and each end of the span, from `(top, time DESC, id DESC)` when it names the `top`, from `(time DESC, id DESC)` otherwise |

A refused question — a window that ends before it begins, a field the table
does not have, one named twice, a search of a table that searches nothing,
a step shorter than a microsecond or not whole microseconds, a negative
limit or span, neighbours of a `top` the table does not have, a value a
`bit(n)` or `"char"` column cannot hold whole (a filter's, or a `top`'s) —
is an [`Error`](https://docs.rs/magic_logs/latest/magic_logs/enum.Error.html),
before any SQL is written: answer it as the caller's mistake. A value is
sent as text and cast by the database to the column's type: one that does
not read (`not-a-uuid` for a `uuid`, a number out of range, a date that is
not one) is refused there with a data exception, SQLSTATE class `22`
(`22P02`, `22003`, `22007`, …), which is the caller's mistake too. A search is words, as typed: a row
matches when every word is in one of its searched columns, in any order.
A facet counts its field under every other field's filter but its own,
a range of it included;
`%` and `_` match themselves.

With the `serde` feature, `Bucket`, `FacetCount` and `Group` serialize as
`magic_logs_explorer` reads them: return them as they are.

## Performance

Measured in the first host, 2026-10-26: 300 million events (2,000 units ×
5,000 events a day × 30 days), PostgreSQL 18.6 with TimescaleDB 2.31, in a
container of 8 CPUs and 10 GB; each read through a governed view, p50 of
five warm runs.

| question, 30 days | ms |
|---|---|
| a page of 100, newest first | 2 (8 for a reader of 2 % of the units) |
| the histogram, by day | 17 |
| four facets | 33 |
| the 50 largest groups | ~300 (~230 over a day) |
| a page narrowed to one kind and level | 2–70 |

A day of rows is 4.2 GB before compression; the thirty days hold 17 GB in
all, two uncompressed. What stays slow: a one-hour window at one-minute
bars reads the rows (~270 ms), and a page deep inside compressed history
decompresses its chunk (~2 s). [How it works](https://github.com/rsansores/magic_logs/blob/main/HOW_IT_WORKS.md#what-it-costs)
has the rest, and what each number was before the fix it measures.

## Learn more

- [How it works](https://github.com/rsansores/magic_logs/blob/main/HOW_IT_WORKS.md): the tables, the counts and their
  refresh, which question reads what, governing, what it costs.
- [`magic_logs_explorer`](https://github.com/rsansores/magic_logs/tree/main/explorer/): the Vue 3 explorer, without its looks,
  and its demo.
- [`examples/fleet`](https://github.com/rsansores/magic_logs/tree/main/examples/fleet/): a server over TimescaleDB, its reads
  governed by zone, that the demo reads.
- [The changelog](https://github.com/rsansores/magic_logs/blob/main/CHANGELOG.md), and [how to contribute](https://github.com/rsansores/magic_logs/blob/main/CONTRIBUTING.md).

## Status

0.2. Until 1.0 a minor version may break the API, and
the changelog says how; the SQL the migration writes changes only with a
version that says what to run on a table made by the one before.

## License

MIT or Apache-2.0, at your option.
