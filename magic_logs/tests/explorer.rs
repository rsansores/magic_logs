//! The migration on a real TimescaleDB, and every question answered alike
//! from the counts and from the rows. Needs DATABASE_URL to a server with
//! the timescaledb extension preloaded.

use chrono::{DateTime, Duration, TimeZone, Utc};
use magic_logs::{
    around, drift, facets, grouped, histogram, histogram_by, migration, page, record, Bucket,
    Condition, Cursor, FacetCount, Filter, Governed, Group, MagicLog, Tier,
};
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

#[derive(MagicLog, sqlx::FromRow, Debug, Clone)]
#[log(
    name = "events",
    schema = "private",
    chunk = "1 day",
    compress_after = "2 days",
    segment_by = "unit_id, kind",
    search_with = "fold"
)]
struct Event {
    #[log(id)]
    id: Uuid,
    #[log(time)]
    at: DateTime<Utc>,
    #[log(tenant)]
    tenant_id: Uuid,
    #[log(scope)]
    zone_id: Uuid,
    #[log(level, sql = "level")]
    level: Level,
    #[log(facet, per_top, indexed)]
    kind: String,
    #[log(top)]
    unit_id: Uuid,
    #[log(filter, bloom)]
    operator: Option<String>,
    #[log(filter, indexed)]
    seen_at: Option<DateTime<Utc>>,
    #[log(search)]
    description: String,
}

#[derive(sqlx::Type, Debug, Clone, Copy, PartialEq, Eq)]
#[sqlx(type_name = "level")]
enum Level {
    Info,
    Warning,
    Error,
}

const TENANT: Uuid = Uuid::from_u128(1);

fn day() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap()
}

/// No authorization: every relation read as it is.
fn plain(g: &Governed) -> String {
    format!(
        "CREATE VIEW {} AS SELECT * FROM {};",
        g.quoted_view(),
        g.quoted_relation()
    )
}

async fn setup(pool: &PgPool) {
    setup_with(pool, plain).await
}

/// Each relation readable through a view that keeps one zone, when the
/// session names one: the scope narrowing every tier alike.
fn zoned(g: &Governed) -> String {
    format!(
        "CREATE VIEW {} AS SELECT * FROM {} \
          WHERE (SELECT coalesce(current_setting('test.zone', true), '')) = '' \
             OR {scope} = (SELECT current_setting('test.zone', true))::uuid;",
        g.quoted_view(),
        g.quoted_relation(),
        scope = g.quoted_scope().unwrap(),
    )
}

/// `migration`, its policies' background jobs held still in the same
/// transaction: a test refreshes and compresses when it means to, and no
/// job starts between the migration and the hold to race it.
fn held(migration: String) -> String {
    format!(
        "{migration}\nSELECT alter_job(job_id, scheduled => false) \
         FROM timescaledb_information.jobs WHERE job_id >= 1000;"
    )
}

async fn refresh(pool: &PgPool) {
    // Hourly before daily: the daily counts are counted from them.
    for tier in [Tier::Hourly, Tier::Daily, Tier::HourlyTop, Tier::DailyTop] {
        sqlx::query(&format!(
            "CALL refresh_continuous_aggregate('private.{}', NULL, NULL)",
            Event::SPEC.relation(tier)
        ))
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn setup_with(pool: &PgPool, govern: fn(&Governed) -> String) {
    prepare(pool, govern).await;
    refresh(pool).await;
}

/// The table, made a log table, and four days of rows: nothing counted yet.
async fn prepare(pool: &PgPool, govern: fn(&Governed) -> String) {
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; \
         CREATE FUNCTION fold(t text) RETURNS text IMMUTABLE LANGUAGE sql \
             AS $$ SELECT translate(lower(t), '％＿＼', '%_\\') $$; \
         CREATE TYPE level AS ENUM ('Info', 'Warning', 'Error'); \
         CREATE SCHEMA private; \
         CREATE TABLE private.events (id uuid NOT NULL, at timestamptz NOT NULL, tenant_id uuid NOT NULL, \
             zone_id uuid NOT NULL, level level NOT NULL, kind text NOT NULL, unit_id uuid NOT NULL, \
             operator text, description text NOT NULL, seen_at timestamptz, PRIMARY KEY (id, at));",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql(&held(migration(&Event::SPEC, govern)))
        .execute(pool)
        .await
        .unwrap();
    // Four days, three units in two zones, every 10 minutes, a mix of kinds and levels.
    sqlx::raw_sql(&format!(
        "INSERT INTO private.events \
         SELECT gen_random_uuid(), '{start}'::timestamptz + n * interval '10 minutes', '{TENANT}', \
                ('00000000-0000-0000-0000-00000000000' || (1 + u % 2))::uuid, \
                (ARRAY['Info','Info','Warning','Error']::level[])[1 + (n + u) % 4], \
                (ARRAY['door','door','door','power','gps'])[1 + (n * 7 + u) % 5], \
                ('00000000-0000-0000-0000-0000000000a' || u)::uuid, \
                CASE WHEN n % 3 = 0 THEN 'ana' END, \
                'unit ' || u || ' said ' || CASE WHEN n % 10 = 0 THEN 'hola mundo' ELSE 'ok' END, \
                CASE WHEN n % 4 = 0 THEN '{start}'::timestamptz END \
           FROM generate_series(0, 4 * 144 - 1) n, generate_series(1, 3) u;",
        start = day().to_rfc3339()
    ))
    .execute(pool)
    .await
    .unwrap();
}

fn window(days: i64) -> Filter {
    Filter::new(day(), day() + Duration::days(days))
}

#[sqlx::test(migrations = false)]
async fn the_counts_answer_what_the_rows_answer(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;

    // Histogram: per hour from the hourly counts, per day from the daily
    // ones, against the rows themselves.
    for (filter, step) in [
        (window(1), Duration::hours(1)),
        (window(4), Duration::days(1)),
        (window(4).with("kind", ["door"]), Duration::days(1)),
        (
            window(4).with("level", ["Error", "Warning"]),
            Duration::hours(6),
        ),
    ] {
        let counted: Vec<Bucket> = histogram(&spec, &filter, step)
            .unwrap()
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_ne!(
            magic_logs::histogram_tier(&spec, &filter, step, Some("level")),
            Tier::Raw
        );
        let raw: Vec<Bucket> = histogram(&spec, &filter.clone().search("unit"), step)
            .unwrap()
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(counted, raw, "{filter:?} by {step}");
        assert!(!counted.is_empty());
    }

    // Facets, each under the other filters but its own.
    let filter = window(4).with("kind", ["door"]).with("level", ["Error"]);
    let tiers = |also: &[&str]| -> Vec<Tier> {
        magic_logs::parts(&spec, &filter, also)
            .iter()
            .map(|p| p.tier)
            .collect()
    };
    assert_eq!(tiers(&[]), [Tier::Daily]);
    assert_eq!(tiers(&["unit_id"]), [Tier::DailyTop]);
    let mut counted: Vec<FacetCount> =
        facets(&spec, &filter, &["kind", "level", "zone_id", "unit_id"])
            .unwrap()
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut raw: Vec<FacetCount> = facets(
        &spec,
        &filter.clone().search("unit"),
        &["kind", "level", "zone_id", "unit_id"],
    )
    .unwrap()
    .build_query_as()
    .fetch_all(&pool)
    .await
    .unwrap();
    counted.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
    raw.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
    assert_eq!(counted, raw);
    let kinds: Vec<&str> = counted
        .iter()
        .filter(|f| f.field == "kind")
        .filter_map(|f| f.value.as_deref())
        .collect();
    assert_eq!(
        kinds,
        ["door", "gps", "power"],
        "a facet is not narrowed by its own filter"
    );

    // Grouped: per unit and kind, with the first and the last.
    let counted: Vec<Group> = grouped(&spec, &window(4), "kind", 5)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let raw: Vec<Group> = grouped(&spec, &window(4).search("unit"), "kind", 5)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(counted, raw);
    assert_eq!(counted.len(), 5);
}

#[sqlx::test(migrations = false)]
async fn a_page_follows_its_cursor_newest_first(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let filter = window(4).with("kind", ["power"]).with("operator", ["ana"]);
    let first: Vec<Event> = page(&spec, &filter, None, 50)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(first.len(), 50);
    let last = first.last().unwrap();
    let cursor = Cursor {
        time: last.at,
        id: last.id.to_string(),
    };
    let second: Vec<Event> = page(&spec, &filter, Some(&cursor), 50)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(second
        .first()
        .is_some_and(|e| (e.at, e.id) < (last.at, last.id)));
    let all: Vec<(DateTime<Utc>, Uuid)> =
        first.iter().chain(&second).map(|e| (e.at, e.id)).collect();
    let mut sorted = all.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(all, sorted);
    assert!(first
        .iter()
        .chain(&second)
        .all(|e| e.kind == "power" && e.operator.as_deref() == Some("ana")));
    // A page is the whole row, every column as the table holds it.
    let zones = [Uuid::from_u128(1), Uuid::from_u128(2)];
    assert!(first.iter().all(|e| e.tenant_id == TENANT
        && zones.contains(&e.zone_id)
        && e.unit_id
            .to_string()
            .starts_with("00000000-0000-0000-0000-0000000000a")
        && matches!(e.level, Level::Info | Level::Warning | Level::Error)
        && e.description.starts_with("unit ")
        && e.seen_at.is_none_or(|t| t == day())));

    let found: Vec<Event> = page(&spec, &window(4).search("HOLA"), None, 1000)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(found.len(), 58 * 3);
    // Every word, in any order; one word missing is no match.
    let count = |text: &str| {
        let (spec, pool, filter) = (spec, pool.clone(), window(4).search(text));
        async move {
            page(&spec, &filter, None, 1000)
                .unwrap()
                .build_query_as::<Event>()
                .fetch_all(&pool)
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(count("  mundo   HOLA ").await, 58 * 3);
    assert_eq!(count("mundo adiós").await, 0);
}

/// What `around` should answer, worked out in Rust from every row, oldest
/// first: of `top` when given, up to `each` rows before `at` within `span`,
/// and up to `each + 1` from it on within `span`.
fn neighbours_of<T>(
    rows: &[(DateTime<Utc>, Uuid, T)],
    at: (DateTime<Utc>, Uuid),
    top: Option<&T>,
    span: Duration,
    each: usize,
) -> Vec<(DateTime<Utc>, Uuid)>
where
    T: PartialEq,
{
    let of_top: Vec<(DateTime<Utc>, Uuid)> = rows
        .iter()
        .filter(|(_, _, t)| top.is_none_or(|top| t == top))
        .map(|(at, id, _)| (*at, *id))
        .collect();
    let before: Vec<_> = of_top
        .iter()
        .filter(|r| **r < at && r.0 >= at.0 - span)
        .copied()
        .collect();
    let from_it = of_top
        .iter()
        .filter(|r| **r >= at && r.0 <= at.0 + span)
        .copied()
        .take(each + 1);
    before[before.len().saturating_sub(each)..]
        .iter()
        .copied()
        .chain(from_it)
        .collect()
}

/// The distinct chunks of the hypertable the plan of `query` scans: its own
/// SQL, explained with its own arguments.
async fn chunks_scanned(
    pool: &PgPool,
    mut query: sqlx::QueryBuilder<'static, Postgres>,
) -> Vec<String> {
    use sqlx::Execute;
    let mut built = query.build();
    let sql = format!("EXPLAIN (FORMAT JSON) {}", built.sql());
    let arguments = built.take_arguments().unwrap().unwrap();
    let plan: serde_json::Value = sqlx::query_scalar_with(&sql, arguments)
        .fetch_one(pool)
        .await
        .unwrap();
    // Every relation the plan names that is a chunk of the hypertable — not
    // the compressed table behind one, which a release may name or not.
    fn relations(node: &serde_json::Value, out: &mut Vec<String>) {
        match node {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    match value.as_str() {
                        Some(name)
                            if key == "Relation Name"
                                && name.starts_with("_hyper_")
                                && name.ends_with("_chunk") =>
                        {
                            out.push(name.to_owned())
                        }
                        _ => relations(value, out),
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|i| relations(i, out)),
            _ => {}
        }
    }
    let mut chunks = Vec::new();
    relations(&plan, &mut chunks);
    chunks.sort();
    chunks.dedup();
    chunks
}

async fn compress_events(pool: &PgPool) {
    let compressed: i64 =
        sqlx::query_scalar("SELECT count(compress_chunk(c)) FROM show_chunks('private.events') c")
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(compressed >= 4, "{compressed} chunks compressed");
}

#[sqlx::test(migrations = false)]
async fn a_record_is_found_by_its_id_and_read_with_its_neighbours(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    // Three more rows of one unit at one instant, beside the one it has.
    let unit = Uuid::parse_str("00000000-0000-0000-0000-0000000000a1").unwrap();
    let instant = day() + Duration::hours(30);
    sqlx::query(
        "INSERT INTO private.events (id, at, tenant_id, zone_id, level, kind, unit_id, description) \
         SELECT gen_random_uuid(), $1, $2, $3, 'Info', 'door', $4, 'tie' FROM generate_series(1, 3)",
    )
    .bind(instant)
    .bind(TENANT)
    .bind(Uuid::from_u128(2))
    .bind(unit)
    .execute(&pool)
    .await
    .unwrap();
    let every: Vec<(DateTime<Utc>, Uuid, Uuid)> =
        sqlx::query_as("SELECT at, id, unit_id FROM events ORDER BY at, id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let rows: Vec<(DateTime<Utc>, Uuid)> = every
        .iter()
        .filter(|(_, _, u)| *u == unit)
        .map(|(at, id, _)| (*at, *id))
        .collect();
    let ties: Vec<(DateTime<Utc>, Uuid)> =
        rows.iter().filter(|r| r.0 == instant).copied().collect();
    assert_eq!(ties.len(), 4);
    let cursor = |(time, id): (DateTime<Utc>, Uuid)| Cursor {
        time,
        id: id.to_string(),
    };
    let hour = Duration::hours(1);
    let top = unit.to_string();

    // Asked before the chunks are compressed and after: the same answers,
    // each the one worked out from every row.
    for compressed in [false, true] {
        if compressed {
            compress_events(&pool).await;
        }
        let find = |id: Uuid, from, to| {
            let (pool, query) = (
                pool.clone(),
                record(&spec, &id.to_string(), from, to).unwrap(),
            );
            async move {
                let mut query = query;
                query
                    .build_query_as::<Event>()
                    .fetch_optional(&pool)
                    .await
                    .unwrap()
                    .map(|e| e.id)
            }
        };
        let ask = |at: Cursor, top: Option<String>, span, each| {
            let pool = pool.clone();
            async move {
                around(&spec, &at, top.as_deref(), span, each)
                    .unwrap()
                    .build_query_as::<Event>()
                    .fetch_all(&pool)
                    .await
                    .unwrap()
                    .iter()
                    .map(|e| (e.at, e.id))
                    .collect::<Vec<_>>()
            }
        };

        // Found at its instant, or anywhere in a window holding it; not outside.
        let row = ties[0];
        assert_eq!(find(row.1, instant, instant).await, Some(row.1));
        assert_eq!(
            find(row.1, instant - hour, instant + hour).await,
            Some(row.1)
        );
        assert_eq!(find(row.1, instant + hour, instant + hour * 2).await, None);
        assert_eq!(
            find(Uuid::nil(), day(), day() + Duration::days(4)).await,
            None
        );

        // The first row, the last, one in the middle and those tied at one
        // instant, for any span and any number either side.
        for row in [rows[0], rows[rows.len() - 1], rows[100]]
            .into_iter()
            .chain(ties.iter().copied())
        {
            for (span, each) in [
                (hour, 10),
                (Duration::hours(6), 3),
                (Duration::minutes(5), 10),
                (Duration::zero(), 10),
                (Duration::days(1), 0),
            ] {
                let asked = ask(cursor(row), Some(top.clone()), span, each).await;
                assert_eq!(
                    asked,
                    neighbours_of(&every, row, Some(&unit), span, each as usize),
                    "{} by {span} and {each}, compressed: {compressed}",
                    row.0
                );
                assert!(asked.contains(&row));
            }
        }
        // Rows of one instant are each other's neighbours, by id.
        let mut sorted = ties.clone();
        sorted.sort();
        assert_eq!(
            ask(cursor(ties[1]), Some(top.clone()), Duration::zero(), 10).await,
            sorted
        );
        // An hour either side of a row every ten minutes: six before, six after.
        let middle = rows[100];
        let near = ask(cursor(middle), Some(top.clone()), hour, 10).await;
        assert_eq!(near.len(), 13);
        assert_eq!(near[6], middle);
        // Of every top: the three units' rows of each instant.
        let all = ask(cursor(middle), None, Duration::minutes(10), 10).await;
        assert_eq!(all.len(), 9);
        assert_eq!(
            all,
            neighbours_of(&every, middle, None, Duration::minutes(10), 10)
        );
        // A row the view does not hold: what lies from its place on.
        let gone = Cursor {
            time: middle.0,
            id: Uuid::nil().to_string(),
        };
        let after = ask(gone, Some(top.clone()), Duration::days(1), 2).await;
        assert_eq!(after.len(), 5);
        assert!(!after.iter().any(|(_, id)| id.is_nil()));
        // A span past what PostgreSQL holds reaches to its ends: every row
        // either side, not a refused timestamp.
        let unbounded = ask(cursor(middle), Some(top.clone()), Duration::MAX, 1_000_000).await;
        assert_eq!(unbounded.len(), rows.len());
    }

    // Each half reads only the chunks between the row and its span's end:
    // one day's chunk for a row inside it, whatever the table keeps around it.
    let all_chunks: i64 = sqlx::query_scalar("SELECT count(*) FROM show_chunks('private.events')")
        .fetch_one(&pool)
        .await
        .unwrap();
    let query = around(&spec, &cursor(rows[100]), Some(&top), hour, 10).unwrap();
    let scanned = chunks_scanned(&pool, query).await;
    assert_eq!(scanned.len(), 1, "{scanned:?} of {all_chunks} chunks");
}

/// A table whose `top` is an enum: its value cast once, in an InitPlan, as
/// a compressed chunk's filter needs.
#[derive(MagicLog, sqlx::FromRow, Debug)]
#[log(
    name = "marks",
    schema = "private",
    chunk = "1 day",
    compress_after = "2 days",
    segment_by = "level"
)]
struct Mark {
    #[log(id)]
    id: Uuid,
    #[log(time)]
    at: DateTime<Utc>,
    #[log(top, sql = "level")]
    level: Level,
}

#[sqlx::test(migrations = false)]
async fn neighbours_of_a_top_cast_once_are_read_from_compressed_chunks(pool: PgPool) {
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; \
         CREATE TYPE level AS ENUM ('Info', 'Warning', 'Error'); CREATE SCHEMA private; \
         CREATE TABLE private.marks (id uuid NOT NULL, at timestamptz NOT NULL, \
             level level NOT NULL, PRIMARY KEY (id, at));",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(&held(migration(&Mark::SPEC, plain)))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "INSERT INTO private.marks SELECT gen_random_uuid(), '{start}'::timestamptz + n * interval '7 minutes', \
                (ARRAY['Info','Warning','Error']::level[])[1 + n % 3] FROM generate_series(0, 4 * 206) n; \
         SELECT count(compress_chunk(c)) FROM show_chunks('private.marks') c;",
        start = day().to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    let every: Vec<(DateTime<Utc>, Uuid, Level)> =
        sqlx::query_as("SELECT at, id, level FROM marks ORDER BY at, id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let _ = |m: Mark| (m.id, m.at, m.level);
    for i in [0, 300, every.len() - 1] {
        let (time, id, level) = every[i];
        let at = Cursor {
            time,
            id: id.to_string(),
        };
        let name = format!("{level:?}");
        let mark: Option<Mark> = record(&Mark::SPEC, &at.id, time, time)
            .unwrap()
            .build_query_as()
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(mark.map(|m| m.id), Some(id));
        for (span, each) in [(Duration::hours(2), 4), (Duration::days(2), 50)] {
            let asked: Vec<(DateTime<Utc>, Uuid)> =
                around(&Mark::SPEC, &at, Some(&name), span, each)
                    .unwrap()
                    .build_query_as::<Mark>()
                    .fetch_all(&pool)
                    .await
                    .unwrap()
                    .iter()
                    .map(|m| (m.at, m.id))
                    .collect();
            assert_eq!(
                asked,
                neighbours_of(&every, (time, id), Some(&level), span, each as usize),
                "row {i} by {span} and {each}"
            );
        }
    }
}

#[test]
fn a_cursor_reads_back_from_its_text() {
    let id = Uuid::parse_str("0190f2a1-7c2b-7d3e-8f00-0123456789ab").unwrap();
    let earliest = Utc.with_ymd_and_hms(-4713, 11, 24, 0, 0, 0).unwrap();
    for time in [
        DateTime::from_timestamp_micros(1_762_000_000_123_456).unwrap(),
        DateTime::from_timestamp_micros(-5).unwrap(),
        DateTime::from_timestamp_micros(0).unwrap(),
        earliest,
        Utc.with_ymd_and_hms(1, 1, 1, 0, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap(),
        Utc.with_ymd_and_hms(10000, 1, 1, 0, 0, 0).unwrap(),
        DateTime::<Utc>::MAX_UTC - Duration::nanoseconds(999),
    ] {
        let cursor = Cursor {
            time,
            id: id.to_string(),
        };
        let text = cursor.to_string();
        assert_eq!(text, format!("{}.{id}", time.timestamp_micros()));
        assert_eq!(text.parse::<Cursor>(), Ok(cursor), "{time}");
    }
    // To the microsecond: a finer time is written cut to it.
    let fine = DateTime::from_timestamp_micros(1_762_000_000_123_456).unwrap()
        + Duration::nanoseconds(789);
    let written = Cursor {
        time: fine,
        id: "x".into(),
    }
    .to_string();
    assert_eq!(written, "1762000000123456.x");
    assert_eq!(
        written.parse::<Cursor>().map(|c| c.time),
        Ok(fine - Duration::nanoseconds(789))
    );
    // The id is everything after the first `.`, whatever its type.
    assert_eq!(
        "7.a.b".parse::<Cursor>().map(|c| c.id),
        Ok("a.b".to_owned())
    );
    let before = format!("{}.{id}", earliest.timestamp_micros() - 1);
    for bad in [
        "",
        "1",
        "x.y",
        "1,5.x",
        " 1.x",
        "+1.x",
        "01.x",
        "-0.x",
        "-01.x",
        "99999999999999999999.0",
        &before,
    ] {
        assert_eq!(
            bad.parse::<Cursor>(),
            Err(magic_logs::ParseCursorError(bad.to_owned())),
            "{bad:?} read as a cursor"
        );
    }
}

#[test]
fn a_record_and_its_neighbours_are_held_to_the_table() {
    use magic_logs::Error;
    let spec = Event::SPEC;
    let at = Cursor {
        time: day(),
        id: Uuid::nil().to_string(),
    };
    assert_eq!(
        record(&spec, "x", day(), day() - Duration::microseconds(1)).err(),
        Some(Error::Window)
    );
    assert!(record(&spec, "x", day(), day()).is_ok());
    assert_eq!(
        around(&spec, &at, None, Duration::hours(1), -1).err(),
        Some(Error::Limit)
    );
    assert_eq!(
        around(&spec, &at, None, -Duration::microseconds(1), 1).err(),
        Some(Error::Window)
    );

    #[derive(MagicLog)]
    #[log(name = "plain", schema = "private")]
    struct Plain {
        #[log(id)]
        id: Uuid,
        #[log(time)]
        at: DateTime<Utc>,
    }
    let _ = |p: Plain| (p.id, p.at);
    assert_eq!(
        around(&Plain::SPEC, &at, Some("x"), Duration::hours(1), 1).err(),
        Some(Error::NoTop)
    );
    assert!(around(&Plain::SPEC, &at, None, Duration::hours(1), 1).is_ok());

    // A `top` value its column cannot hold whole is refused, as a filter's
    // is: the cast would cut it into another entity's.
    #[derive(MagicLog)]
    #[log(name = "coded", schema = "private")]
    struct Coded {
        #[log(id)]
        id: Uuid,
        #[log(time)]
        at: DateTime<Utc>,
        #[log(top, sql = "bit(3)")]
        code: String,
    }
    let _ = |c: Coded| (c.id, c.at, c.code);
    assert_eq!(
        around(&Coded::SPEC, &at, Some("1010"), Duration::hours(1), 1).err(),
        Some(Error::DoesNotFit("code".into(), "1010".into()))
    );
    assert!(around(&Coded::SPEC, &at, Some("101"), Duration::hours(1), 1).is_ok());
}

#[test]
fn a_filter_is_held_to_the_table() {
    let spec = Event::SPEC;
    assert_eq!(
        window(1).with("nope", ["x"]).check(&spec),
        Err(magic_logs::Error::UnknownField("nope".into()))
    );
    assert_eq!(
        Filter::new(day(), day()).check(&spec),
        Err(magic_logs::Error::Window)
    );
    assert_eq!(
        window(1)
            .with("kind", ["a"])
            .with("kind", ["b"])
            .check(&spec),
        Err(magic_logs::Error::FieldTwice("kind".into()))
    );
    let tier = |f: &Filter, step: Option<Duration>| match step {
        Some(step) => magic_logs::histogram_tier(&spec, f, step, Some("level")),
        None => magic_logs::parts(&spec, f, &[])
            .iter()
            .map(|p| p.tier)
            .max_by_key(|t| *t as u8)
            .unwrap(),
    };
    assert_eq!(
        tier(
            &window(1).with("operator", ["ana"]),
            Some(Duration::hours(1))
        ),
        Tier::Raw
    );
    assert_eq!(tier(&window(1), Some(Duration::minutes(5))), Tier::Raw);
    assert_eq!(tier(&window(1), Some(Duration::minutes(90))), Tier::Raw);
    assert_eq!(tier(&window(1), Some(Duration::hours(1))), Tier::Hourly);
    // The tenant is kept in every count, and filtered like a facet.
    let tenant = window(1).with("tenant_id", [TENANT.to_string()]);
    assert_eq!(tenant.check(&spec), Ok(()));
    assert_eq!(tier(&tenant, Some(Duration::hours(1))), Tier::Hourly);
    for step in [
        Duration::zero(),
        Duration::nanoseconds(1),
        Duration::hours(1) + Duration::nanoseconds(1),
    ] {
        assert_eq!(
            histogram(&spec, &window(1), step).err(),
            Some(magic_logs::Error::Step),
            "{step}"
        );
    }
    assert_eq!(
        tier(
            &window(1),
            Some(Duration::hours(1) + Duration::milliseconds(1))
        ),
        Tier::Raw
    );
    assert_eq!(tier(&window(7), Some(Duration::hours(6))), Tier::Hourly);
    assert_eq!(tier(&window(7), Some(Duration::days(1))), Tier::Daily);
    assert_eq!(tier(&window(7), None), Tier::Daily);
    assert_eq!(
        magic_logs::histogram_tier(
            &spec,
            &window(7).with("unit_id", ["x"]),
            Duration::hours(1),
            Some("level")
        ),
        Tier::HourlyTop
    );
    // A window is read whole days from the daily counts, whole hours beside
    // them from the hourly ones, and the minutes at its ends from the rows.
    let unaligned = Filter::new(
        day() + Duration::minutes(20),
        day() + Duration::days(2) + Duration::hours(5) + Duration::minutes(10),
    );
    let at = |d: i64, h: i64, m: i64| {
        day() + Duration::days(d) + Duration::hours(h) + Duration::minutes(m)
    };
    let parts: Vec<(Tier, DateTime<Utc>, DateTime<Utc>)> =
        magic_logs::parts(&spec, &unaligned, &[])
            .iter()
            .map(|p| (p.tier, p.from, p.to))
            .collect();
    assert_eq!(
        parts,
        [
            (Tier::Raw, at(0, 0, 20), at(0, 1, 0)),
            (Tier::Hourly, at(0, 1, 0), at(1, 0, 0)),
            (Tier::Daily, at(1, 0, 0), at(2, 0, 0)),
            (Tier::Hourly, at(2, 0, 0), at(2, 5, 0)),
            (Tier::Raw, at(2, 5, 0), at(2, 5, 10)),
        ]
    );
    // Inside one hour, the rows alone.
    let short = Filter::new(at(0, 10, 5), at(0, 10, 50));
    assert_eq!(magic_logs::parts(&spec, &short, &[]).len(), 1);
}

/// The JSON an explorer reads, from a database: what
/// `explorer/src/core/contract/fixtures/answers.ts` holds. The explorer's
/// type-check reads it against the generated types and its tests read it;
/// a change on either side shows on the other. `UPDATE_CONTRACT=1` writes it.
#[cfg(feature = "serde")]
#[sqlx::test(migrations = false)]
async fn the_json_an_explorer_reads_is_the_contract(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let filter = window(1).with("kind", ["door", "power"]);
    let buckets: Vec<Bucket> = histogram(&spec, &filter, Duration::hours(6))
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let mut counts: Vec<FacetCount> = facets(&spec, &filter, &["level", "kind", "unit_id"])
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    counts.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
    let groups: Vec<Group> = grouped(&spec, &filter, "kind", 4)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let json = serde_json::to_string_pretty(&serde_json::json!({
        "question": {
            "from": filter.from,
            "to": filter.to,
            "fields": { "kind": ["door", "power"] },
        },
        "step": "sixHours",
        "histogram": buckets,
        "facets": counts,
        "grouped": groups,
    }))
    .unwrap();
    let text = format!(
        "// Written by magic_logs' `the_json_an_explorer_reads_is_the_contract`: \
         UPDATE_CONTRACT=1 rewrites it.\n\
         import type {{ BucketRow, FacetCountRow, GroupRow, Question }} from '../types.js'\n\n\
         export default {json} satisfies {{\n  question: Question\n  step: string\n  \
         histogram: BucketRow[]\n  facets: FacetCountRow[]\n  grouped: GroupRow[]\n}}\n"
    );
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../explorer/src/core/contract/fixtures/answers.ts"
    );
    // A packaged copy of the crate has no explorer beside it.
    if !std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../explorer")).exists() {
        return;
    }
    if std::env::var_os("UPDATE_CONTRACT").is_some() {
        std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
        std::fs::write(path, &text).unwrap();
    }
    let written = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        written == text,
        "explorer/src/core/contract/fixtures/answers.ts is not what the crate answers: \
         UPDATE_CONTRACT=1 rewrites it"
    );
}

/// The histogram of `filter` by `step`, from the tier it picks and from the
/// rows (a search of what every test row says reads them), sorted alike.
async fn both_histograms(
    pool: &PgPool,
    filter: &Filter,
    step: Duration,
) -> (Vec<Bucket>, Vec<Bucket>) {
    let spec = Event::SPEC;
    let counted: Vec<Bucket> = histogram(&spec, filter, step)
        .unwrap()
        .build_query_as()
        .fetch_all(pool)
        .await
        .unwrap();
    let raw: Vec<Bucket> = histogram(&spec, &filter.clone().search("unit"), step)
        .unwrap()
        .build_query_as()
        .fetch_all(pool)
        .await
        .unwrap();
    (counted, raw)
}

async fn both_facets(
    pool: &PgPool,
    filter: &Filter,
    fields: &[&str],
) -> (Vec<FacetCount>, Vec<FacetCount>) {
    let spec = Event::SPEC;
    let mut answers = Vec::new();
    for f in [filter.clone(), filter.clone().search("unit")] {
        let mut rows: Vec<FacetCount> = facets(&spec, &f, fields)
            .unwrap()
            .build_query_as()
            .fetch_all(pool)
            .await
            .unwrap();
        rows.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
        answers.push(rows);
    }
    let raw = answers.pop().unwrap();
    (answers.pop().unwrap(), raw)
}

#[sqlx::test(migrations = false)]
async fn a_question_narrowed_to_one_top_reads_its_daily_counts(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let unit = "00000000-0000-0000-0000-0000000000a2";
    let filter = window(4).with("unit_id", [unit]).with("kind", ["door"]);
    assert_eq!(
        magic_logs::histogram_tier(&spec, &filter, Duration::days(1), Some("level")),
        Tier::DailyTop
    );
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_eq!(counted, raw);
    assert!(!counted.is_empty());
    let (counted, raw) = both_facets(&pool, &filter, &["level", "kind", "unit_id"]).await;
    assert_eq!(counted, raw);
    // By the hour, the counts per hour and top.
    assert_eq!(
        magic_logs::histogram_tier(&spec, &filter, Duration::hours(1), Some("level")),
        Tier::HourlyTop
    );
    let (counted, raw) = both_histograms(&pool, &filter, Duration::hours(1)).await;
    assert_eq!(counted, raw);
}

#[sqlx::test(migrations = false)]
async fn a_histogram_counts_each_bucket_the_window_touches_whole(pool: PgPool) {
    setup(&pool).await;
    // A window that begins and ends inside a bucket, at every tier: the
    // counts and the rows alike count those buckets whole.
    let unaligned = Filter::new(
        day() + Duration::minutes(20),
        day() + Duration::days(2) + Duration::hours(5) + Duration::minutes(10),
    );
    // From the start of the bucket the window begins in to the end of the
    // one it ends in (every step here divides a day, so buckets count from
    // midnight UTC).
    let whole = |step: Duration| {
        let s = step.num_seconds();
        let floor = |t: DateTime<Utc>| t.timestamp() - t.timestamp().rem_euclid(s);
        let at = |secs: i64| Utc.timestamp_opt(secs, 0).unwrap();
        Filter::new(
            at(floor(unaligned.from)),
            at(floor(unaligned.to - Duration::seconds(1)) + s),
        )
    };
    for step in [
        Duration::hours(1),
        Duration::hours(6),
        Duration::days(1),
        Duration::minutes(10),
    ] {
        let (counted, raw) = both_histograms(&pool, &unaligned, step).await;
        assert_eq!(counted, raw, "by {step}");
        let (exact, _) = both_histograms(&pool, &whole(step), step).await;
        assert_eq!(counted, exact, "by {step}: the buckets touched, whole");
    }
}

#[sqlx::test(migrations = false)]
async fn new_rows_count_at_once_and_late_ones_after_the_refresh(pool: PgPool) {
    setup(&pool).await;
    let insert = |at: DateTime<Utc>| {
        format!(
            "INSERT INTO private.events SELECT gen_random_uuid(), '{}'::timestamptz + n * interval '1 second', \
             '{TENANT}', '00000000-0000-0000-0000-000000000001', 'Error', 'door', \
             '00000000-0000-0000-0000-0000000000a1', NULL, 'unit 1 came late' FROM generate_series(1, 25) n",
            at.to_rfc3339()
        )
    };
    let filter = window(6);
    // After everything refreshed: read from what is not materialized yet.
    sqlx::raw_sql(&insert(day() + Duration::days(5)))
        .execute(&pool)
        .await
        .unwrap();
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_eq!(counted, raw, "a new row counts before any refresh");

    // Into a day already counted: missing until the refresh recounts it.
    sqlx::raw_sql(&insert(day() + Duration::days(1) + Duration::hours(3)))
        .execute(&pool)
        .await
        .unwrap();
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_ne!(counted, raw);
    refresh(&pool).await;
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_eq!(counted, raw, "the refresh recounts the late day");
}

#[sqlx::test(migrations = false)]
async fn compressed_history_pages_and_counts_as_it_did(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let filter = window(4).with("kind", ["power"]);
    let pages = |pool: PgPool| {
        let filter = filter.clone();
        async move {
            let mut out = Vec::new();
            let mut after: Option<Cursor> = None;
            loop {
                let rows: Vec<Event> = page(&spec, &filter, after.as_ref(), 40)
                    .unwrap()
                    .build_query_as()
                    .fetch_all(&pool)
                    .await
                    .unwrap();
                let Some(last) = rows.last() else { break };
                after = Some(Cursor {
                    time: last.at,
                    id: last.id.to_string(),
                });
                out.extend(rows.iter().map(|e| (e.at, e.id)));
            }
            out
        }
    };
    let before = pages(pool.clone()).await;
    let (counted_before, _) = both_histograms(&pool, &filter, Duration::days(1)).await;
    let compressed: i64 =
        sqlx::query_scalar("SELECT count(compress_chunk(c)) FROM show_chunks('private.events') c")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(compressed >= 4);
    assert_eq!(pages(pool.clone()).await, before);
    let powered: i64 =
        sqlx::query_scalar("SELECT count(*) FROM private.events WHERE kind = 'power'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(before.len() as i64, powered);
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_eq!(counted, counted_before);
    assert_eq!(counted, raw);

    // A filter on a timestamp, over compressed chunks: the values' cast is
    // a constant to TimescaleDB's vectorized filter.
    let seen = window(4).with("seen_at", [day().to_rfc3339()]);
    let rows: Vec<Event> = page(&spec, &seen, None, 10_000)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 144 * 3);
    let bad = page(
        &spec,
        &window(4).with("seen_at", ["yesterday-ish"]),
        None,
        10,
    )
    .unwrap()
    .build_query_as::<Event>()
    .fetch_all(&pool)
    .await
    .unwrap_err();
    let code = bad
        .as_database_error()
        .and_then(|e| e.code())
        .unwrap_or_default();
    assert!(code.starts_with("22"), "{code}: {bad}");
}

#[sqlx::test(migrations = false)]
async fn a_scoped_reader_counts_only_its_scope_in_every_tier(pool: PgPool) {
    setup_with(&pool, zoned).await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('test.zone', '00000000-0000-0000-0000-000000000001', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    let spec = Event::SPEC;
    for (filter, step) in [
        (window(1), Duration::hours(1)),
        (window(4), Duration::days(1)),
        (
            window(4).with("unit_id", ["00000000-0000-0000-0000-0000000000a1"]),
            Duration::days(1),
        ),
    ] {
        let counted: Vec<Bucket> = histogram(&spec, &filter, step)
            .unwrap()
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let raw: Vec<Bucket> = histogram(&spec, &filter.clone().search("unit"), step)
            .unwrap()
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert_eq!(counted, raw, "{filter:?}");
    }
    let zones: Vec<FacetCount> = facets(&spec, &window(4), &["zone_id"])
        .unwrap()
        .build_query_as()
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(zones.len(), 1, "one zone is all this reader sees");
}

#[sqlx::test(migrations = false)]
async fn a_search_reads_its_text_as_typed(pool: PgPool) {
    setup(&pool).await;
    sqlx::raw_sql(&format!(
        "INSERT INTO private.events SELECT gen_random_uuid(), '{at}'::timestamptz + n * interval '1 minute', \
         '{TENANT}', '00000000-0000-0000-0000-000000000001', 'Info', 'cpu', \
         '00000000-0000-0000-0000-0000000000a1', NULL, \
         CASE WHEN n % 2 = 0 THEN 'cpu at 50% now' ELSE 'cpu at 507 now\\' END \
         FROM generate_series(1, 20) n",
        at = (day() + Duration::hours(2)).to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    let found = |text: &'static str| {
        let pool = pool.clone();
        async move {
            let rows: Vec<Event> = page(&Event::SPEC, &window(1).search(text), None, 1000)
                .unwrap()
                .build_query_as()
                .fetch_all(&pool)
                .await
                .unwrap();
            rows.len()
        }
    };
    assert_eq!(found("50%").await, 10);
    // The function folds `％` into `%` before the text is escaped.
    assert_eq!(found("50％").await, 10);
    assert_eq!(found("cpu＿at").await, 0);
    // A blank search is no search: every row, NULL columns and all.
    let all: Vec<Event> = page(&Event::SPEC, &window(1).search("  "), None, 10_000)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(all.len(), 144 * 3 + 20);
    assert_eq!(found("now\\").await, 10);
    assert_eq!(found("cpu_at").await, 0);
}

#[sqlx::test(migrations = false)]
async fn a_table_of_only_a_time_and_an_id_is_made_a_log_table(pool: PgPool) {
    #[derive(MagicLog)]
    #[log(name = "pings", schema = "private", view_schema = "public")]
    struct Ping {
        #[log(id)]
        id: i64,
        #[log(time)]
        at: DateTime<Utc>,
    }
    let _ = |p: Ping| (p.id, p.at);
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; CREATE SCHEMA private; \
         CREATE TABLE private.pings (id bigint NOT NULL, at timestamptz NOT NULL, PRIMARY KEY (id, at)); \
         INSERT INTO private.pings SELECT n, '2026-10-01'::timestamptz + n * interval '1 minute' \
           FROM generate_series(1, 300) n;",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(&held(migration(&Ping::SPEC, plain)))
        .execute(&pool)
        .await
        .unwrap();
    let bars: Vec<Bucket> = histogram(&Ping::SPEC, &window(1), Duration::hours(1))
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(bars.iter().map(|b| b.count).sum::<i64>(), 300);
}

#[sqlx::test(migrations = false)]
async fn a_short_window_counts_its_tops_from_the_rows(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let begins = day() + Duration::hours(10);
    let filter = Filter::new(begins, begins + Duration::minutes(30));
    assert_eq!(
        magic_logs::parts(&spec, &filter, &["unit_id"])
            .iter()
            .map(|p| p.tier)
            .collect::<Vec<_>>(),
        [Tier::Raw]
    );
    let (counted, raw) = both_facets(&pool, &filter, &["unit_id"]).await;
    assert_eq!(counted, raw);
    assert_eq!(counted.iter().map(|f| f.count).sum::<i64>(), 3 * 3);
    let groups: Vec<Group> = grouped(&spec, &filter, "kind", 50)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(groups
        .iter()
        .all(|g| g.first_at.unwrap() >= filter.from && g.last_at.unwrap() < filter.to));
}

#[sqlx::test(migrations = false)]
async fn names_sql_must_quote_and_a_tenant_that_is_the_top_migrate(pool: PgPool) {
    #[derive(MagicLog)]
    #[log(name = "Events", schema = "Private", view_schema = "Api")]
    struct Reading {
        #[log(id)]
        id: i64,
        #[log(time)]
        at: DateTime<Utc>,
        #[log(tenant, top)]
        unit_id: i64,
        #[log(facet, per_top)]
        kind: String,
        // Named like the counts' own column, and not counted: the counts
        // group by their bucket, not by it.
        #[log(search)]
        bucket: String,
    }
    let _ = |r: Reading| (r.id, r.at, r.unit_id, r.kind, r.bucket);
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; CREATE SCHEMA \"Private\"; CREATE SCHEMA \"Api\"; \
         CREATE TABLE \"Private\".\"Events\" (id bigint NOT NULL, at timestamptz NOT NULL, \
             unit_id bigint NOT NULL, kind text NOT NULL, bucket text NOT NULL, PRIMARY KEY (id, at)); \
         INSERT INTO \"Private\".\"Events\" \
           SELECT n, '2026-10-01'::timestamptz + n * interval '10 minutes', n % 3, 'k' || n % 2, 's3://logs' \
           FROM generate_series(1, 600) n;",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(&held(migration(&Reading::SPEC, plain)))
        .execute(&pool)
        .await
        .unwrap();
    let filter = Filter::new(day(), day() + Duration::days(5));
    let counts: Vec<FacetCount> = facets(&Reading::SPEC, &filter, &["unit_id", "kind"])
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let total = |field: &str| -> i64 {
        counts
            .iter()
            .filter(|c| c.field == field)
            .map(|c| c.count)
            .sum()
    };
    assert_eq!((total("unit_id"), total("kind")), (600, 600));
    let groups: Vec<Group> = grouped(&Reading::SPEC, &filter, "kind", 10)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(groups.iter().map(|g| g.count).sum::<i64>(), 600);
}

#[sqlx::test(migrations = false)]
async fn facets_and_groups_answer_what_the_rows_answer_for_any_window(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let begins = day() + Duration::minutes(7);
    for span in [
        Duration::minutes(5),
        Duration::minutes(95),
        Duration::hours(26) + Duration::minutes(13),
        Duration::days(3) + Duration::hours(10) + Duration::minutes(41),
    ] {
        for filter in [
            Filter::new(begins, begins + span),
            Filter::new(begins, begins + span).with("kind", ["door", "gps"]),
            Filter::new(begins, begins + span)
                .with("unit_id", ["00000000-0000-0000-0000-0000000000a1"]),
        ] {
            let (counted, raw) =
                both_facets(&pool, &filter, &["level", "kind", "zone_id", "unit_id"]).await;
            assert_eq!(counted, raw, "facets over {span}: {filter:?}");
            let mut counted: Vec<Group> = grouped(&spec, &filter, "kind", 1000)
                .unwrap()
                .build_query_as()
                .fetch_all(&pool)
                .await
                .unwrap();
            let mut raw: Vec<Group> = grouped(&spec, &filter.clone().search("unit"), "kind", 1000)
                .unwrap()
                .build_query_as()
                .fetch_all(&pool)
                .await
                .unwrap();
            counted.sort_by(|a, b| (&a.top, &a.value).cmp(&(&b.top, &b.value)));
            raw.sort_by(|a, b| (&a.top, &a.value).cmp(&(&b.top, &b.value)));
            assert_eq!(counted, raw, "groups over {span}: {filter:?}");
        }
    }
}

#[sqlx::test(migrations = false)]
async fn compressed_counts_take_late_rows_and_answer_what_the_rows_answer(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    // The rows and every count compressed, as their policies would.
    let mut relations = vec!["private.events".to_owned()];
    for tier in [Tier::Hourly, Tier::Daily, Tier::HourlyTop, Tier::DailyTop] {
        relations.push(format!("private.{}", spec.relation(tier)));
    }
    for relation in &relations {
        let compressed: i64 = sqlx::query_scalar(&format!(
            "SELECT count(compress_chunk(c, if_not_compressed => true)) FROM show_chunks('{relation}') c"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(compressed > 0, "{relation}");
    }
    // Late rows into a compressed day, then the refresh the policies run.
    sqlx::raw_sql(&format!(
        "INSERT INTO private.events SELECT gen_random_uuid(), '{}'::timestamptz + n * interval '1 minute', \
         '{TENANT}', '00000000-0000-0000-0000-000000000002', 'Error', 'gps', \
         '00000000-0000-0000-0000-0000000000a3', NULL, 'unit 3 came late' FROM generate_series(1, 90) n",
        (day() + Duration::days(1) + Duration::hours(7)).to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    refresh(&pool).await;
    let filter = Filter::new(
        day() + Duration::minutes(31),
        day() + Duration::days(3) + Duration::hours(2) + Duration::minutes(5),
    );
    let (counted, raw) = both_facets(&pool, &filter, &["level", "kind", "unit_id"]).await;
    assert_eq!(counted, raw);
    let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
    assert_eq!(counted, raw);
    let mut counted: Vec<Group> = grouped(&spec, &filter, "kind", 100)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let mut raw: Vec<Group> = grouped(&spec, &filter.clone().search("unit"), "kind", 100)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    counted.sort_by(|a, b| (&a.top, &a.value).cmp(&(&b.top, &b.value)));
    raw.sort_by(|a, b| (&a.top, &a.value).cmp(&(&b.top, &b.value)));
    assert_eq!(counted, raw);
}

/// A day of counts past TimescaleDB's cap on rows decompressed by one
/// statement (100,000): one late row into it is still counted, and the
/// refresh that counts it does not fail.
#[sqlx::test(migrations = false)]
async fn a_late_row_into_a_large_compressed_day_of_counts_is_counted(pool: PgPool) {
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; \
         CREATE FUNCTION fold(t text) RETURNS text IMMUTABLE LANGUAGE sql AS $$ SELECT lower(t) $$; \
         CREATE TYPE level AS ENUM ('Info', 'Warning', 'Error'); \
         CREATE SCHEMA private; \
         CREATE TABLE private.events (id uuid NOT NULL, at timestamptz NOT NULL, tenant_id uuid NOT NULL, \
             zone_id uuid NOT NULL, level level NOT NULL, kind text NOT NULL, unit_id uuid NOT NULL, \
             operator text, description text NOT NULL, seen_at timestamptz, PRIMARY KEY (id, at));",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(&held(migration(&Event::SPEC, plain)))
        .execute(&pool)
        .await
        .unwrap();
    // 2,000 units × 25 kinds × 3 levels, once a day for two days: 150,000
    // rows of the counts per day and unit in one day's bucket, past the cap.
    sqlx::raw_sql(&format!(
        "INSERT INTO private.events \
         SELECT gen_random_uuid(), '{start}'::timestamptz + h * interval '1 day' + interval '5 minutes', \
                '{TENANT}', '00000000-0000-0000-0000-000000000001', \
                (ARRAY['Info','Warning','Error']::level[])[1 + l], 'k' || k, \
                ('00000000-0000-0000-0000-' || lpad(to_hex(u), 12, '0'))::uuid, NULL, 'unit ' || u \
           FROM generate_series(0, 1) h, generate_series(0, 2) l, generate_series(0, 24) k, \
                generate_series(1, 2000) u;",
        start = day().to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    refresh(&pool).await;
    for tier in [
        Tier::Raw,
        Tier::Hourly,
        Tier::Daily,
        Tier::HourlyTop,
        Tier::DailyTop,
    ] {
        let relation = if tier == Tier::Raw {
            "private.events".to_owned()
        } else {
            format!("private.{}", Event::SPEC.relation(tier))
        };
        sqlx::query_scalar::<_, i64>(&format!(
            "SELECT count(compress_chunk(c, if_not_compressed => true)) FROM show_chunks('{relation}') c"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql(&format!(
        "INSERT INTO private.events VALUES (gen_random_uuid(), '{}', '{TENANT}', \
         '00000000-0000-0000-0000-000000000001', 'Error', 'k1', \
         '00000000-0000-0000-0000-000000000007', NULL, 'unit 7 came late', NULL)",
        (day() + Duration::hours(13) + Duration::minutes(30)).to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    refresh(&pool).await;
    let filter = Filter::new(day(), day() + Duration::days(1))
        .with("unit_id", ["00000000-0000-0000-0000-000000000007"]);
    let (counted, raw) = both_facets(&pool, &filter, &["kind", "level"]).await;
    assert_eq!(counted, raw);
    // Unit 7's day: 25 kinds × 3 levels, and the late row, once per field.
    assert_eq!(
        counted.iter().map(|c| c.count).sum::<i64>(),
        2 * (25 * 3 + 1)
    );
}

/// The migration's refresh policies, run as TimescaleDB runs them — in
/// batches, here one batch at a time: after each, every question answers
/// what the rows answer, the history not counted yet read from the rows.
#[sqlx::test(migrations = false)]
async fn a_refresh_in_batches_never_leaves_history_uncounted(pool: PgPool) {
    prepare(&pool, plain).await;
    let jobs: Vec<i32> = sqlx::query_scalar(
        "SELECT job_id FROM timescaledb_information.jobs \
          WHERE proc_name = 'policy_refresh_continuous_aggregate' ORDER BY job_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(jobs.len(), 4);
    for job in &jobs {
        sqlx::query(
            "SELECT alter_job(job_id, config => config || '{\"buckets_per_batch\": 6, \"max_batches_per_execution\": 1}') \
               FROM timescaledb_information.jobs WHERE job_id = $1",
        )
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    }
    let spec = Event::SPEC;
    let filter = Filter::new(
        day() + Duration::minutes(31),
        day() + Duration::days(3) + Duration::hours(2) + Duration::minutes(5),
    );
    for _ in 0..3 {
        for job in &jobs {
            sqlx::query("CALL run_job($1)")
                .bind(job)
                .execute(&pool)
                .await
                .unwrap();
        }
        let (counted, raw) = both_facets(&pool, &filter, &["level", "kind", "unit_id"]).await;
        assert_eq!(counted, raw);
        let (counted, raw) = both_histograms(&pool, &filter, Duration::days(1)).await;
        assert_eq!(counted, raw);
        let groups: Vec<Group> = grouped(&spec, &filter, "kind", 100)
            .unwrap()
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        let total: i64 = groups.iter().map(|g| g.count).sum();
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM private.events WHERE at >= $1 AND at < $2")
                .bind(filter.from)
                .bind(filter.to)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, rows);
    }
}

fn between(min: Option<&str>, max: Option<&str>) -> Condition {
    Condition::Between {
        min: min.map(Into::into),
        max: max.map(Into::into),
    }
}

/// A range of a counted field, and a histogram stacked by another one or by
/// nothing, answered alike from the counts and from the rows; a range of a
/// field the counts do not keep reads the rows, and keeps exactly the rows
/// in it.
#[sqlx::test(migrations = false)]
async fn a_range_and_any_stack_are_answered_alike_from_the_counts_and_the_rows(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    for (filter, step, stack) in [
        (
            window(4).with_condition("kind", between(Some("door"), Some("gps"))),
            Duration::days(1),
            Some("level"),
        ),
        (
            window(4).with_condition("level", between(Some("Warning"), None)),
            Duration::hours(6),
            Some("kind"),
        ),
        (window(4), Duration::days(1), Some("kind")),
        (window(1), Duration::hours(1), None),
    ] {
        assert_ne!(
            magic_logs::histogram_tier(&spec, &filter, step, stack),
            Tier::Raw,
            "{filter:?}"
        );
        let ask = |f: &Filter| histogram_by(&spec, f, step, stack).unwrap();
        let counted: Vec<Bucket> = ask(&filter)
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        let raw: Vec<Bucket> = ask(&filter.clone().search("unit"))
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(counted, raw, "{filter:?} by {step}, stacked by {stack:?}");
        assert!(!counted.is_empty());
        if stack.is_none() {
            assert!(counted.iter().all(|b| b.stack.is_none()));
        }
    }

    let filter = window(4).with_condition("kind", between(None, Some("gps")));
    let mut counted: Vec<FacetCount> = facets(&spec, &filter, &["kind", "level"])
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let mut raw: Vec<FacetCount> =
        facets(&spec, &filter.clone().search("unit"), &["kind", "level"])
            .unwrap()
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
    counted.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
    raw.sort_by(|a, b| (&a.field, &a.value).cmp(&(&b.field, &b.value)));
    assert_eq!(counted, raw);

    let seen = window(4).with_condition(
        "seen_at",
        between(Some(&day().to_rfc3339()), Some(&day().to_rfc3339())),
    );
    assert_eq!(
        magic_logs::histogram_tier(&spec, &seen, Duration::days(1), None),
        Tier::Raw
    );
    let rows: Vec<Event> = page(&spec, &seen, None, 10_000)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    let expected: i64 =
        sqlx::query_scalar("SELECT count(*) FROM private.events WHERE seen_at = $1")
            .bind(day())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len() as i64, expected);
    assert!(rows.iter().all(|e| e.seen_at == Some(day())));
}

/// A table that counts nothing: a hypertable compressed as it ages, read
/// as its rows alone, with no counts made.
#[derive(MagicLog, sqlx::FromRow, Debug)]
#[log(name = "pings", schema = "private", segment_by = "unit_id")]
struct Ping {
    #[log(id)]
    id: Uuid,
    #[log(time)]
    at: DateTime<Utc>,
    #[log(filter, indexed)]
    unit_id: Uuid,
    #[log(filter, minmax)]
    strength: Option<i32>,
}

#[sqlx::test(migrations = false)]
async fn a_table_that_counts_nothing_is_stored_and_read_as_its_rows(pool: PgPool) {
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; CREATE SCHEMA private; \
         CREATE TABLE private.pings (id uuid NOT NULL, at timestamptz NOT NULL, unit_id uuid NOT NULL, \
             strength integer, PRIMARY KEY (id, at));",
    )
    .execute(&pool)
    .await
    .unwrap();
    let spec = Ping::SPEC;
    assert!(!spec.counts());
    assert_eq!(spec.tiers(), [Tier::Raw]);
    sqlx::raw_sql(&held(migration(&spec, plain)))
        .execute(&pool)
        .await
        .unwrap();
    let counts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM timescaledb_information.continuous_aggregates WHERE hypertable_name = 'pings'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, 0);
    sqlx::raw_sql(&format!(
        "INSERT INTO private.pings SELECT gen_random_uuid(), '{start}'::timestamptz + n * interval '1 hour', \
                ('00000000-0000-0000-0000-0000000000a' || (n % 3))::uuid, n FROM generate_series(0, 47) n",
        start = day().to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    // Compressed, as it would be once two days old.
    sqlx::raw_sql("SELECT count(compress_chunk(c)) FROM show_chunks('private.pings') c")
        .execute(&pool)
        .await
        .unwrap();
    let filter = window(2).with_condition("strength", between(Some("10"), Some("19")));
    assert_eq!(magic_logs::parts(&spec, &filter, &[]).len(), 1);
    let bars: Vec<Bucket> = histogram(&spec, &filter, Duration::days(1))
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(bars.iter().map(|b| b.count).sum::<i64>(), 10);
    let rows: Vec<Ping> = page(&spec, &filter, None, 100)
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows.len(), 10);
    for ping in &rows {
        assert!((10..=19).contains(&ping.strength.unwrap()), "{ping:?}");
        assert_eq!(
            ping.at,
            day() + Duration::hours(ping.strength.unwrap().into())
        );
        assert!(!ping.id.is_nil() && !ping.unit_id.is_nil());
    }
    let units: Vec<FacetCount> = facets(&spec, &window(2), &["unit_id"])
        .unwrap()
        .build_query_as()
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        units.iter().map(|f| f.count).collect::<Vec<_>>(),
        [16, 16, 16]
    );
    assert!(
        grouped(&spec, &window(2), "unit_id", 5).is_err(),
        "nothing to group by"
    );
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(drift(&mut conn, &spec).await.unwrap(), []);
}

/// Whether the release declares sparse indexes: TimescaleDB 2.22 and later.
async fn declares_sparse(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "SELECT (regexp_match(extversion, '^(\\d+)\\.(\\d+)'))::int[] >= ARRAY[2, 22] \
           FROM pg_extension WHERE extname = 'timescaledb'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The database as migrated is the declaration; every change made behind
/// its back — an index dropped, the chunks, the segments, a policy, a count
/// that should not be, a view, the sparse indexes — is named.
#[sqlx::test(migrations = false)]
async fn drift_names_every_way_the_database_left_the_declaration(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(drift(&mut conn, &spec).await.unwrap(), [], "as migrated");

    let sparse = declares_sparse(&pool).await;
    sqlx::raw_sql(&format!(
        "CREATE INDEX hosts_own ON private.events (operator) INCLUDE (kind); \
         DROP INDEX private.events_kind_at_idx; \
         SELECT set_chunk_time_interval('private.events', INTERVAL '2 days'); \
         ALTER TABLE private.events SET (timescaledb.segmentby = 'zone_id'); \
         {sparse} \
         CALL remove_columnstore_policy('private.events_daily'); \
         SELECT remove_continuous_aggregate_policy('private.events_hourly'); \
         SELECT add_continuous_aggregate_policy('private.events_hourly', start_offset => NULL, \
             end_offset => INTERVAL '1 hour', schedule_interval => INTERVAL '5 minutes'); \
         CREATE MATERIALIZED VIEW private.events_weekly WITH (timescaledb.continuous) AS \
             SELECT time_bucket(INTERVAL '7 days', bucket) AS bucket, sum(events) AS events \
               FROM private.events_daily GROUP BY 1 WITH NO DATA; \
         DROP VIEW public.events_hourly_unit;",
        sparse = if sparse {
            "ALTER TABLE private.events SET (timescaledb.sparse_index = '');"
        } else {
            ""
        }
    ))
    .execute(&pool)
    .await
    .unwrap();
    let found = drift(&mut conn, &spec).await.unwrap();
    let said: Vec<(String, String)> = found
        .iter()
        .map(|d| (d.relation.clone(), d.what.clone()))
        .collect();
    let mut expected = vec![
        ("private.events", "chunk"),
        ("private.events", "segmentby"),
        ("private.events", "index events_kind_at_idx"),
        ("private.events_weekly", "count"),
        ("private.events_daily", "compress_after"),
        ("private.events_hourly", "refresh"),
        ("public.events_hourly_unit", "view"),
    ];
    if sparse {
        expected.push(("private.events", "sparse_index"));
    }
    for (relation, what) in &expected {
        assert!(
            said.iter().any(|(r, w)| r == relation && w == what),
            "{relation} {what} not in {found:#?}"
        );
    }
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    let chunk = found.iter().find(|d| d.what == "chunk").unwrap();
    assert_eq!(
        (chunk.declared.as_str(), chunk.found.as_str()),
        ("1 day", "2 days")
    );
    assert_eq!(
        chunk.to_string(),
        "private.events: chunk is 2 days, declared 1 day"
    );
}

/// A stack the counts keep is read from them, alike; one they do not keep,
/// with the `top` named, reads the rows; an unknown one is refused.
#[sqlx::test(migrations = false)]
async fn a_stack_is_read_from_the_counts_that_keep_it(pool: PgPool) {
    setup(&pool).await;
    let spec = Event::SPEC;
    let one_unit = window(4).with("unit_id", ["00000000-0000-0000-0000-0000000000a1"]);
    assert_eq!(
        magic_logs::histogram_tier(&spec, &one_unit, Duration::days(1), Some("operator")),
        Tier::Raw
    );
    for (filter, stack, tier) in [
        (window(4), Some("unit_id"), Tier::DailyTop),
        (one_unit.clone(), Some("kind"), Tier::DailyTop),
    ] {
        assert_eq!(
            magic_logs::histogram_tier(&spec, &filter, Duration::days(1), stack),
            tier
        );
        let ask = |f: &Filter| histogram_by(&spec, f, Duration::days(1), stack).unwrap();
        let counted: Vec<Bucket> = ask(&filter)
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        let raw: Vec<Bucket> = ask(&filter.clone().search("unit"))
            .build_query_as()
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(counted, raw, "{filter:?} stacked by {stack:?}");
        assert!(!counted.is_empty());
    }
    assert!(matches!(
        histogram_by(&spec, &window(1), Duration::hours(1), Some("nothing")),
        Err(magic_logs::Error::UnknownField(f)) if f == "nothing"
    ));
}

/// A table made with counts whose declaration now keeps fewer: every count
/// it no longer declares is named, a count of a count among them.
#[sqlx::test(migrations = false)]
async fn drift_names_every_count_a_narrower_declaration_does_not_make(pool: PgPool) {
    setup(&pool).await;
    let full = Event::SPEC;
    let only_filtered: &'static [magic_logs::Field] = Box::leak(
        full.fields
            .iter()
            .filter(|f| !f.counted && Some(f.column.name) != full.top.map(|t| t.name))
            .copied()
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let mut nothing = full;
    nothing.level = None;
    nothing.stack = None;
    nothing.top = None;
    nothing.tenant = None;
    nothing.scope = None;
    nothing.fields = only_filtered;
    nothing.storage.segment_by = &[];
    let mut no_top = full;
    no_top.top = None;
    let mut conn = pool.acquire().await.unwrap();
    for (spec, extra) in [
        (
            nothing,
            &[
                "events_hourly",
                "events_daily",
                "events_hourly_unit",
                "events_daily_unit",
            ][..],
        ),
        (no_top, &["events_hourly_unit", "events_daily_unit"][..]),
    ] {
        let mut named: Vec<String> = drift(&mut conn, &spec)
            .await
            .unwrap()
            .into_iter()
            .filter(|d| d.what == "count")
            .map(|d| d.relation)
            .collect();
        named.sort();
        let mut expected: Vec<String> = extra.iter().map(|c| format!("private.{c}")).collect();
        expected.sort();
        assert_eq!(named, expected);
    }
}

/// A column of each common type with an index of its own, nothing declared:
/// what TimescaleDB makes of each, against what the migration re-declares.
#[derive(MagicLog)]
#[log(name = "kinds", schema = "private")]
struct Kinds {
    #[log(id)]
    id: Uuid,
    #[log(time)]
    at: DateTime<Utc>,
    #[log(filter, indexed)]
    small: i16,
    #[log(filter, indexed)]
    whole: i32,
    #[log(filter, indexed)]
    big: i64,
    #[log(filter, indexed, sql = "real")]
    ratio: f32,
    #[log(filter, indexed)]
    share: f64,
    #[log(filter, indexed)]
    flag: bool,
    #[log(filter, indexed)]
    word: String,
    #[log(filter, indexed)]
    ref_id: Uuid,
    #[log(filter, indexed)]
    seen: DateTime<Utc>,
    #[log(filter, indexed, sql = "numeric")]
    amount: String,
    #[log(filter, indexed, sql = "date")]
    day: String,
    #[log(filter, indexed, sql = "interval")]
    span: String,
    #[log(filter, indexed, sql = "money")]
    cost: String,
    #[log(filter, indexed, sql = "bit(3)")]
    bits: String,
    #[log(filter, indexed, sql = "varbit")]
    vbits: String,
    #[log(filter, indexed, sql = "tsvector")]
    words: String,
}

#[sqlx::test(migrations = false)]
async fn the_sparse_index_redeclared_for_an_indexed_column_is_timescaledbs_own(pool: PgPool) {
    let _ = |k: Kinds| {
        (
            k.id, k.at, k.small, k.whole, k.big, k.ratio, k.share, k.flag, k.word, k.ref_id,
            k.seen, k.amount, k.day, k.span, k.cost, k.bits, k.vbits, k.words,
        )
    };
    sqlx::raw_sql(
        "CREATE EXTENSION IF NOT EXISTS timescaledb; CREATE SCHEMA private; \
         CREATE TABLE private.kinds (id uuid NOT NULL, at timestamptz NOT NULL, small smallint, \
             whole integer, big bigint, ratio real, share double precision, flag boolean, word text, \
             ref_id uuid, seen timestamptz, amount numeric, day date, span interval, cost money, \
             bits bit(3), vbits varbit, words tsvector, PRIMARY KEY (id, at))",
    )
    .execute(&pool)
    .await
    .unwrap();
    let spec = Kinds::SPEC;
    sqlx::raw_sql(&held(migration(&spec, plain)))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "INSERT INTO private.kinds SELECT gen_random_uuid(), '{start}'::timestamptz + n * interval '1 minute', \
                n % 100, n, n, n / 7.0, n / 3.0, n % 2 = 0, 'w' || (n % 50), gen_random_uuid(), \
                '{start}'::timestamptz + n * interval '1 second', n / 10.0, '2026-10-01'::date + n % 9, \
                n * interval '1 second', n::money, (n % 8)::bit(3), (n % 8)::bit(3)::varbit, \
                to_tsvector('simple', 'w' || n) FROM generate_series(0, 1439) n; \
         SELECT count(compress_chunk(c)) FROM show_chunks('private.kinds') c;",
        start = day().to_rfc3339()
    ))
    .execute(&pool)
    .await
    .unwrap();
    // The release's own choice, from the compressed chunk's settings (2.22 on).
    let made: Option<Vec<(String, String)>> = sqlx::query_as::<_, (String, String)>(
        "SELECT e->>'column', e->>'type' \
           FROM timescaledb_information.chunk_columnstore_settings s, \
                jsonb_array_elements(to_jsonb(s) -> 'index') e \
          WHERE s.hypertable = 'private.kinds'::regclass AND e->>'source' = 'default' \
            AND jsonb_typeof(e -> 'column') = 'string'",
    )
    .fetch_all(&pool)
    .await
    .ok();
    let Some(made) = made.filter(|m| !m.is_empty()) else {
        eprintln!("this release reports no sparse index of a chunk: nothing to compare");
        return;
    };
    // What the migration declares, once any field declares one of its own.
    let mut fields = spec.fields.to_vec();
    fields.push(magic_logs::Field {
        column: magic_logs::Column {
            name: "marker",
            sql: "bigint",
        },
        counted: false,
        per_top: false,
        indexed: false,
        sparse: Some(magic_logs::Sparse::MinMax),
    });
    let mut declared = spec;
    declared.fields = Box::leak(fields.into_boxed_slice());
    let sql = migration(&declared, plain);
    let setting = sql
        .split("timescaledb.sparse_index = ''")
        .nth(1)
        .and_then(|rest| rest.split("'')").next())
        .unwrap_or_default();
    for f in spec.fields.iter().filter(|f| f.indexed) {
        let name = f.column.name;
        let own = made.iter().find(|(c, _)| c == name).map(|(_, kind)| {
            if kind == "minmax" {
                "minmax"
            } else {
                "bloom"
            }
        });
        let redeclared = ["minmax", "bloom"]
            .into_iter()
            .find(|k| setting.contains(&format!("{k}(\"{name}\")")));
        assert_eq!(
            redeclared, own,
            "{name} ({}): made {made:?}, declared {setting}",
            f.column.sql
        );
    }
}
