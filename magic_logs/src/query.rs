//! The explorer's four questions, each read from the cheapest tables that
//! answer it: the rows for a page, and the counts — by hour and by day, and
//! by hour and by day per `top` — unless the filter names something they do
//! not keep.

use chrono::{DateTime, Duration, Utc};
use sqlx::{Postgres, QueryBuilder};

use crate::migration::{ident, qualified};
use crate::spec::{Spec, Tier};
use crate::Error;

/// What an explorer is looking at: a window of time and what each named
/// field's value must be (every field must match).
#[derive(Debug, Clone)]
pub struct Filter {
    /// Where the window begins, inclusive.
    pub from: DateTime<Utc>,
    /// Where it ends, exclusive.
    pub to: DateTime<Utc>,
    /// `(field, condition)`: the row's value of `field` meets `condition`.
    /// The rows without a value (`NULL`), which a facet counts as `None`, meet
    /// none.
    pub fields: Vec<(String, Condition)>,
    /// Words the searched columns contain, every one, in any order and in
    /// any of the columns: `%`, `_` and `\\` are themselves, not patterns.
    pub search: Option<String>,
}

/// What a field's value must be. Every value is written as SQL reads the
/// field's type from text: the database casts it, and refuses one that does
/// not read with a data exception (SQLSTATE class `22`: `22P02`, `22003`,
/// `22007`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// One of these values. None at all leaves the field unfiltered.
    AnyOf(Vec<String>),
    /// No less than `min` and no more than `max`, each when given, in the
    /// order of the field's type. Neither leaves the field unfiltered.
    Between {
        /// The least value, inclusive.
        min: Option<String>,
        /// The greatest value, inclusive.
        max: Option<String>,
    },
}

impl Condition {
    /// Whether it leaves out any row.
    fn narrows(&self) -> bool {
        match self {
            Condition::AnyOf(values) => !values.is_empty(),
            Condition::Between { min, max } => min.is_some() || max.is_some(),
        }
    }
}

impl Filter {
    /// Every row of the window.
    pub fn new(from: DateTime<Utc>, to: DateTime<Utc>) -> Self {
        Self {
            from,
            to,
            fields: Vec::new(),
            search: None,
        }
    }

    /// The rows whose `field` is one of `values`; an empty `values` leaves
    /// the field unfiltered.
    pub fn with(self, field: &str, values: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.with_condition(
            field,
            Condition::AnyOf(values.into_iter().map(Into::into).collect()),
        )
    }

    /// The rows whose `field` meets `condition`.
    pub fn with_condition(mut self, field: &str, condition: Condition) -> Self {
        self.fields.push((field.to_owned(), condition));
        self
    }

    /// The rows whose searched columns contain every word of `text`, in any
    /// order. A blank `text` is no search: every row, a column without a
    /// value included.
    pub fn search(mut self, text: impl Into<String>) -> Self {
        self.search = Some(text.into());
        self
    }

    /// Refuses a window that ends before it begins, a field `spec` does not
    /// have, a field named twice and a search of a table that searches nothing.
    pub fn check(&self, spec: &Spec) -> Result<(), Error> {
        if self.to <= self.from {
            return Err(Error::Window);
        }
        for (i, (name, condition)) in self.fields.iter().enumerate() {
            let Some(field) = spec.field(name) else {
                return Err(Error::UnknownField(name.clone()));
            };
            let values: Vec<&String> = match condition {
                Condition::AnyOf(values) => values.iter().collect(),
                Condition::Between { min, max } => min.iter().chain(max.iter()).collect(),
            };
            if let Some(v) = values.into_iter().find(|v| !fits(field.column.sql, v)) {
                return Err(Error::DoesNotFit(name.clone(), v.clone()));
            }
            if self.fields[..i].iter().any(|(n, _)| n == name) {
                return Err(Error::FieldTwice(name.clone()));
            }
        }
        if self.searched().is_some() && spec.search.is_empty() {
            return Err(Error::NothingSearched);
        }
        Ok(())
    }

    /// The search, unless it is blank.
    fn searched(&self) -> Option<&str> {
        self.search.as_deref().filter(|t| !t.trim().is_empty())
    }

    fn named(&self) -> impl Iterator<Item = &str> {
        self.fields
            .iter()
            .filter(|(_, condition)| condition.narrows())
            .map(|(name, _)| name.as_str())
    }
}

/// Where a page ends: the next one begins after this row.
///
/// As text — a page's `next` in a URL — it is the time in whole
/// microseconds since the Unix epoch, a `.`, and the id as it is:
/// `1762000000123456.0190…`. [`Display`](std::fmt::Display) writes the one
/// canonical spelling (no `+`, no leading zero), to the microsecond: the
/// precision PostgreSQL keeps, so the cursor of any row a page read reads
/// back equal; a time a host built with a finer part is written cut to its
/// microsecond. [`FromStr`](std::str::FromStr) reads that spelling back and
/// refuses any other: a time not in canonical form, or one PostgreSQL's
/// `timestamptz` cannot hold (before 4714 BC). The id is read as text, for
/// the database to cast as it casts a page's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    /// The row's time.
    pub time: DateTime<Utc>,
    /// The row's id, written as SQL reads the id's type from text.
    pub id: String,
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.time.timestamp_micros(), self.id)
    }
}

/// Text that is not a [`Cursor`]: no `.`, a time that is not a whole number
/// of microseconds written as [`Cursor`]'s `Display` writes it, or one before
/// the earliest instant PostgreSQL holds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a cursor")]
pub struct ParseCursorError(pub String);

impl std::str::FromStr for Cursor {
    type Err = ParseCursorError;

    /// The cursor `text` names; everything after the first `.` is the id.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let refused = || ParseCursorError(text.to_owned());
        let (micros, id) = text.split_once('.').ok_or_else(refused)?;
        let time = micros
            .parse::<i64>()
            .ok()
            .filter(|n| n.to_string() == micros)
            .and_then(DateTime::from_timestamp_micros)
            .filter(|t| *t >= earliest())
            .ok_or_else(refused)?;
        Ok(Self {
            time,
            id: id.to_owned(),
        })
    }
}

/// The earliest instant a PostgreSQL `timestamptz` holds: 4714-11-24 BC,
/// midnight UTC. The latest it holds (294276 AD) is past `chrono`'s.
fn earliest() -> DateTime<Utc> {
    // Year 0 is 1 BC: 4714 BC is -4713.
    chrono::NaiveDate::from_ymd_opt(-4713, 11, 24)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// One bar of the histogram: the rows holding `stack` in the bucket that
/// begins at `bucket`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "BucketRow"))]
pub struct Bucket {
    /// Where the bucket begins.
    pub bucket: DateTime<Utc>,
    /// The value of the field the histogram is stacked by, as text; `None`
    /// for rows without one, or a histogram stacked by nothing.
    pub stack: Option<String>,
    /// How many rows.
    pub count: i64,
}

/// How many rows hold `value` in `field`, under every other field's filter.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "FacetCountRow"))]
pub struct FacetCount {
    /// The field counted.
    pub field: String,
    /// The value, as text; `None` for the rows that hold none.
    pub value: Option<String>,
    /// How many rows hold it.
    pub count: i64,
}

/// One `top` and one value of the grouped field: how many rows, the first
/// and the last.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "GroupRow"))]
pub struct Group {
    /// The `top`, as text.
    pub top: Option<String>,
    /// The grouped field's value, as text.
    pub value: Option<String>,
    /// How many rows.
    pub count: i64,
    /// The time of the group's first row.
    pub first_at: Option<DateTime<Utc>>,
    /// The time of its last.
    pub last_at: Option<DateTime<Utc>>,
}

/// One stretch of a window, and the table that counts it exactly: the
/// rows, or counts whose every bucket lies inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    /// The table read.
    pub tier: Tier,
    /// Where the stretch begins, inclusive.
    pub from: DateTime<Utc>,
    /// Where it ends, exclusive.
    pub to: DateTime<Utc>,
}

/// The counts that keep every field a question names: the counts by hour
/// and day, or those per `top`.
#[derive(Clone, Copy)]
enum Family {
    Counted,
    PerTop,
}

fn family(spec: &Spec, filter: &Filter, also: &[&str], per_top: bool) -> Option<Family> {
    if filter.searched().is_some() || !spec.counts() {
        return None;
    }
    let kept_in = |tier| {
        filter
            .named()
            .chain(also.iter().copied())
            .all(|name| keeps(spec, tier, name))
    };
    if !per_top && kept_in(Tier::Hourly) {
        Some(Family::Counted)
    } else if spec.top.is_some() && kept_in(Tier::HourlyTop) {
        Some(Family::PerTop)
    } else {
        None
    }
}

/// Whether `tier` keeps the column `name`.
fn keeps(spec: &Spec, tier: Tier, name: &str) -> bool {
    match tier {
        Tier::Raw => true,
        Tier::Hourly | Tier::Daily => spec.field(name).is_some_and(|f| f.counted),
        Tier::HourlyTop | Tier::DailyTop => {
            spec.top.is_some_and(|t| t.name == name) || spec.field(name).is_some_and(|f| f.per_top)
        }
    }
}

const HOUR: i64 = 3_600_000_000;
const DAY: i64 = 24 * HOUR;

fn floor(t: DateTime<Utc>, unit: i64) -> DateTime<Utc> {
    let micros = t.timestamp_micros();
    DateTime::from_timestamp_micros(micros - micros.rem_euclid(unit)).unwrap_or(t)
}

fn ceil(t: DateTime<Utc>, unit: i64) -> DateTime<Utc> {
    let down = floor(t, unit);
    if down == t {
        t
    } else {
        down + Duration::microseconds(unit)
    }
}

/// The table a histogram of `filter` in buckets of `step`, stacked by
/// `stack`, reads: the daily counts for a step of whole days, the hourly ones
/// for whole hours — per `top` when the filter names the `top` — and the rows
/// for a finer step, a search, or a field no count keeps. Each bar counts its
/// bucket whole, whichever it reads.
pub fn histogram_tier(spec: &Spec, filter: &Filter, step: Duration, stack: Option<&str>) -> Tier {
    let micros = step.num_microseconds().unwrap_or(i64::MAX);
    let whole = |unit: i64| micros >= unit && micros % unit == 0;
    let daily = whole(DAY);
    let also: Vec<&str> = stack.into_iter().collect();
    match family(spec, filter, &also, false) {
        _ if !whole(HOUR) => Tier::Raw,
        Some(Family::Counted) if daily => Tier::Daily,
        Some(Family::Counted) => Tier::Hourly,
        Some(Family::PerTop) if daily => Tier::DailyTop,
        Some(Family::PerTop) => Tier::HourlyTop,
        None => Tier::Raw,
    }
}

/// The stretches `filter`'s window is counted in, exactly, by a question
/// that also reads the columns `also` (a facet's field, a grouping's): the
/// whole days inside it from the daily counts, the whole hours beside them
/// from the hourly ones, and the minutes at either end from the rows. A
/// search, or a field no count keeps, reads the rows alone; so does a
/// window inside one hour.
pub fn parts(spec: &Spec, filter: &Filter, also: &[&str]) -> Vec<Part> {
    parts_of(spec, filter, also, false)
}

/// [`parts`], from the counts per `top` alone when `per_top` (a grouping's
/// first and last row are kept there only).
fn parts_of(spec: &Spec, filter: &Filter, also: &[&str], per_top: bool) -> Vec<Part> {
    let (from, to) = (filter.from, filter.to);
    let rows = vec![Part {
        tier: Tier::Raw,
        from,
        to,
    }];
    let Some(family) = family(spec, filter, also, per_top) else {
        return rows;
    };
    let (hourly, daily) = match family {
        Family::Counted => (Tier::Hourly, Tier::Daily),
        Family::PerTop => (Tier::HourlyTop, Tier::DailyTop),
    };
    let (h0, h1) = (ceil(from, HOUR), floor(to, HOUR));
    if h0 >= h1 {
        return rows;
    }
    let (d0, d1) = (ceil(from, DAY), floor(to, DAY));
    let mut out = Vec::new();
    let mut push = |tier, from, to| {
        if from < to {
            out.push(Part { tier, from, to });
        }
    };
    push(Tier::Raw, from, h0);
    if d0 < d1 {
        push(hourly, h0, d0);
        push(daily, d0, d1);
        push(hourly, d1, h1);
    } else {
        push(hourly, h0, h1);
    }
    push(Tier::Raw, h1, to);
    out
}

fn source(spec: &Spec, tier: Tier) -> String {
    qualified(spec.view_schema, &spec.relation(tier))
}

/// What a question takes of the time: a stretch, exactly, or every bucket
/// of a step the window touches, whole.
enum Bounds {
    Stretch(DateTime<Utc>, DateTime<Utc>),
    Buckets(Duration),
}

/// A value sent as text, as the column of type `sql` compares with it: its
/// bare type, and whether it is cast in place or in an InitPlan.
///
/// A cast from text that is not immutable (to a timestamp, an enum) is no
/// constant to TimescaleDB's filter on compressed chunks, which then refuses
/// it: such values are cast once, in an InitPlan. One that is (a number,
/// text, a uuid) is cast in place, which lets the filter run vectorized on
/// compressed batches where its type does (not a `numeric`); an InitPlan's
/// value never does. Cast to the bare type: a typmod would round a bound
/// (`numeric(15,3)`) or cut a value short (`varchar(3)`) before it is
/// compared.
fn cast_of(sql: &str) -> (String, &'static str, &'static str) {
    let bare = bare_type(sql);
    let (open, close) = if immutable_input(&bare) {
        ("", "")
    } else {
        ("(SELECT ", ")")
    };
    (bare, open, close)
}

/// `column op value`, the value bound as text and cast as `cast`, what
/// [`cast_of`] answered for the column's type, says.
fn push_compared(
    qb: &mut QueryBuilder<'static, Postgres>,
    column: &str,
    op: &str,
    cast: &(String, &str, &str),
    value: &str,
) {
    let (bare, open, close) = cast;
    qb.push(format!("{} {op} {open}", ident(column)));
    qb.push_bind(value.to_owned());
    qb.push(format!("::{bare}{close}"));
}

/// `WHERE` the time, every field's values and the search.
fn push_where(
    qb: &mut QueryBuilder<'static, Postgres>,
    spec: &Spec,
    filter: &Filter,
    tier: Tier,
    bounds: Bounds,
) {
    let at = match tier {
        Tier::Raw => ident(spec.time),
        _ => "bucket".to_owned(),
    };
    if let Bounds::Buckets(step) = bounds {
        // A histogram counts every bucket of `step` the window touches,
        // whole, whatever it reads: each bar is its bucket's count.
        qb.push(format!(" WHERE {at} >= time_bucket("));
        qb.push_bind(step_interval(step));
        qb.push(", ");
        qb.push_bind(filter.from);
        qb.push(format!(") AND {at} < time_bucket("));
        qb.push_bind(step_interval(step));
        qb.push(", ");
        qb.push_bind(filter.to);
        qb.push(" - INTERVAL '1 microsecond') + ");
        qb.push_bind(step_interval(step));
    } else if let Bounds::Stretch(from, to) = bounds {
        // A stretch of counts begins and ends on its buckets: exact.
        qb.push(format!(" WHERE {at} >= "));
        qb.push_bind(from);
        qb.push(format!(" AND {at} < "));
        qb.push_bind(to);
    }
    for (name, condition) in &filter.fields {
        let Some(field) = spec.field(name) else {
            continue;
        };
        let cast = cast_of(field.column.sql);
        let (sql, open, close) = (cast.0.as_str(), cast.1, cast.2);
        match condition {
            // One value is `=`, not `= ANY`: TimescaleDB before 2.31 consults
            // a column's bloom filter only for the former.
            Condition::AnyOf(values) if values.len() == 1 => {
                qb.push(" AND ");
                push_compared(qb, name, "=", &cast, &values[0]);
            }
            Condition::AnyOf(values) if !values.is_empty() => {
                qb.push(format!(" AND {} = ANY({open}", ident(name)));
                qb.push_bind(values.clone());
                let cast = if close.is_empty() {
                    format!("::{sql}[]")
                } else {
                    format!("::{sql}[])::{sql}[]")
                };
                qb.push(format!("{cast})"));
            }
            Condition::AnyOf(_) => {}
            Condition::Between { min, max } => {
                for (bound, op) in [(min, ">="), (max, "<=")] {
                    if let Some(value) = bound {
                        qb.push(" AND ");
                        push_compared(qb, name, op, &cast, value);
                    }
                }
            }
        }
    }
    if let (Some(text), Tier::Raw) = (filter.searched(), tier) {
        let wrap = |s: String| match spec.search_with {
            Some(f) => format!("{f}({s})"),
            None => s,
        };
        // Every word, in any order, each in any searched column.
        for word in text.split_whitespace() {
            qb.push(" AND (");
            for (i, column) in spec.search.iter().enumerate() {
                if i > 0 {
                    qb.push(" OR ");
                }
                qb.push(format!(
                    "{} ILIKE ",
                    wrap(format!("{}::text", ident(column)))
                ));
                // The word passes through the function first, then is
                // escaped: the function may make a `%` of what it was given
                // (unaccent folds `％` into one).
                qb.push(format!(
                    "'%' || replace(replace(replace({}(",
                    spec.search_with.unwrap_or("")
                ));
                qb.push_bind(word.to_owned());
                qb.push(r"), '\', '\\'), '%', '\%'), '_', '\_') || '%'");
            }
            qb.push(")");
        }
    }
}

/// The next `limit` rows of `filter`, newest first, after `cursor`: every
/// column of the readable view, for the host to read as its row.
pub fn page(
    spec: &Spec,
    filter: &Filter,
    cursor: Option<&Cursor>,
    limit: i64,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    filter.check(spec)?;
    if limit < 0 {
        return Err(Error::Limit);
    }
    let (time, id) = (ident(spec.time), ident(spec.id.name));
    let mut qb = QueryBuilder::new(format!("SELECT * FROM {}", source(spec, Tier::Raw)));
    push_where(
        &mut qb,
        spec,
        filter,
        Tier::Raw,
        Bounds::Stretch(filter.from, filter.to),
    );
    if let Some(cursor) = cursor {
        // The time alone bounds the chunks read: TimescaleDB excludes chunks,
        // and compressed segments, by a column's range, not by a row's.
        qb.push(format!(" AND {time} <= "));
        qb.push_bind(cursor.time);
        qb.push(format!(" AND ({time}, {id}) < ("));
        qb.push_bind(cursor.time);
        qb.push(", ");
        qb.push_bind(cursor.id.clone());
        qb.push(format!("::{})", spec.id.sql));
    }
    qb.push(format!(" ORDER BY {time} DESC, {id} DESC LIMIT "));
    qb.push_bind(limit);
    Ok(qb)
}

/// The row `id` whose time lies between `from` and `to`, both inclusive:
/// every column of the readable view, or no row. The time bounds the chunks
/// read; a host that knows the row's instant gives it as both.
pub fn record(
    spec: &Spec,
    id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    if to < from {
        return Err(Error::Window);
    }
    let time = ident(spec.time);
    let mut qb = QueryBuilder::new(format!(
        "SELECT * FROM {} WHERE {} = ",
        source(spec, Tier::Raw),
        ident(spec.id.name)
    ));
    qb.push_bind(id.to_owned());
    qb.push(format!("::{} AND {time} >= ", spec.id.sql));
    qb.push_bind(from);
    qb.push(format!(" AND {time} <= "));
    qb.push_bind(to);
    Ok(qb)
}

/// The row at `at` and its neighbours, oldest first — by time, then id:
/// up to `each` rows before it within `span`, the row itself when the view
/// holds it, and up to `each` after it within `span` (`each + 1` from it on
/// when it is not there). Both ends of the span are inclusive, and a span
/// reaching past what PostgreSQL holds reaches to its end. Of the `top`
/// value `top` alone when given — the rows one entity made — of every row
/// otherwise; no filter narrows them. Two rows of one instant are each
/// other's neighbours, ordered by id.
///
/// Each half bounds the time on both sides — the span's end and the row's
/// own time — in the plain form TimescaleDB excludes chunks, and compressed
/// batches, by: the row comparison that orders the ties excludes none. `top`
/// is a value, not a question, so a compressed chunk skips every other
/// `top`'s segments: a host reads the row first ([`record`]) and asks this
/// with what it holds.
pub fn around(
    spec: &Spec,
    at: &Cursor,
    top: Option<&str>,
    span: Duration,
    each: i64,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    if each < 0 {
        return Err(Error::Limit);
    }
    if span < Duration::zero() {
        return Err(Error::Window);
    }
    let top = match top {
        Some(value) => {
            let column = spec.top.ok_or(Error::NoTop)?;
            if !fits(column.sql, value) {
                return Err(Error::DoesNotFit(column.name.to_owned(), value.to_owned()));
            }
            Some((column, cast_of(column.sql), value))
        }
        None => None,
    };
    let first = at
        .time
        .checked_sub_signed(span)
        .map_or(earliest(), |t| t.max(earliest()));
    let last = at
        .time
        .checked_add_signed(span)
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    let (time, id) = (ident(spec.time), ident(spec.id.name));
    let mut qb = QueryBuilder::new("SELECT * FROM (");
    for (i, (from, to, keyed, order, more)) in [
        (first, at.time, "<", "DESC", 0),
        (at.time, last, ">=", "ASC", 1),
    ]
    .into_iter()
    .enumerate()
    {
        if i > 0 {
            qb.push(" UNION ALL ");
        }
        qb.push(format!("(SELECT * FROM {} WHERE ", source(spec, Tier::Raw)));
        if let Some((column, cast, value)) = &top {
            push_compared(&mut qb, column.name, "=", cast, value);
            qb.push(" AND ");
        }
        qb.push(format!("{time} >= "));
        qb.push_bind(from);
        qb.push(format!(" AND {time} <= "));
        qb.push_bind(to);
        qb.push(format!(" AND ({time}, {id}) {keyed} ("));
        qb.push_bind(at.time);
        qb.push(", ");
        qb.push_bind(at.id.clone());
        qb.push(format!(
            "::{}) ORDER BY {time} {order}, {id} {order} LIMIT ",
            spec.id.sql
        ));
        qb.push_bind(each.saturating_add(more));
        qb.push(")");
    }
    qb.push(format!(") AS neighbours ORDER BY {time}, {id}"));
    Ok(qb)
}

/// The histogram of `filter` in buckets of `step`, stacked by the table's
/// stack — `stack = "…"`, or its `level` — when it has one: rows of
/// [`Bucket`].
pub fn histogram(
    spec: &Spec,
    filter: &Filter,
    step: Duration,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    histogram_by(spec, filter, step, spec.stack.map(|c| c.name))
}

/// The histogram of `filter` in buckets of `step`, stacked by the field
/// `stack`, or by nothing: rows of [`Bucket`]. Read from the counts when they
/// keep the field, from the rows otherwise.
pub fn histogram_by(
    spec: &Spec,
    filter: &Filter,
    step: Duration,
    stack: Option<&str>,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    filter.check(spec)?;
    // A step is whole microseconds, as PostgreSQL's intervals are.
    if step < Duration::microseconds(1) || step.subsec_nanos() % 1_000 != 0 {
        return Err(Error::Step);
    }
    if let Some(name) = stack.filter(|n| spec.field(n).is_none()) {
        return Err(Error::UnknownField(name.to_owned()));
    }
    let tier = histogram_tier(spec, filter, step, stack);
    let stacked = stack.map_or("NULL::text".to_owned(), |name| {
        format!("{}::text", ident(name))
    });
    let (at, count) = match tier {
        Tier::Raw => (ident(spec.time), "count(*)"),
        _ => ("bucket".to_owned(), "sum(events)::bigint"),
    };
    let mut qb = QueryBuilder::new("SELECT time_bucket(");
    qb.push_bind(step_interval(step));
    qb.push(format!(
        ", {at}) AS bucket, {stacked} AS stack, {count} AS count FROM {}",
        source(spec, tier)
    ));
    push_where(&mut qb, spec, filter, tier, Bounds::Buckets(step));
    qb.push(" GROUP BY 1, 2 ORDER BY 1, 2");
    Ok(qb)
}

/// How many rows hold each value of every field in `fields`, each counted
/// under every other field's filter but its own, so a reader sees what a
/// second value would add: rows of [`FacetCount`]. Exact: each field is
/// counted over the [`parts`] of the window, from the counts where they
/// keep it and the rows where they do not.
pub fn facets(
    spec: &Spec,
    filter: &Filter,
    fields: &[&str],
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    filter.check(spec)?;
    let top = spec.top.map(|t| t.name);
    let mut qb = QueryBuilder::new("");
    for (i, name) in fields.iter().enumerate() {
        if spec.field(name).is_none() && Some(*name) != top {
            return Err(Error::UnknownField((*name).to_owned()));
        }
        let mut alone = filter.clone();
        alone.fields.retain(|(n, _)| n != name);
        if i > 0 {
            qb.push(" UNION ALL ");
        }
        qb.push(format!(
            "(SELECT {} AS field, value, sum(n)::bigint AS count FROM (",
            literal(name)
        ));
        for (j, part) in parts(spec, &alone, &[name]).into_iter().enumerate() {
            if j > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push(format!(
                "SELECT {}::text AS value, {} AS n FROM {}",
                ident(name),
                counted(part.tier),
                source(spec, part.tier)
            ));
            push_where(
                &mut qb,
                spec,
                &alone,
                part.tier,
                Bounds::Stretch(part.from, part.to),
            );
            qb.push(" GROUP BY 1");
        }
        qb.push(") AS parts GROUP BY 2)");
    }
    if fields.is_empty() {
        qb.push("SELECT NULL::text AS field, NULL::text AS value, 0::bigint AS count WHERE false");
    }
    Ok(qb)
}

/// The `limit` largest groups of `top` × `by` under `filter`, with each
/// group's first and last row: rows of [`Group`]. Exact: counted over the
/// [`parts`] of the window, from the counts per `top` where they keep
/// every field named, and the rows otherwise.
pub fn grouped(
    spec: &Spec,
    filter: &Filter,
    by: &str,
    limit: i64,
) -> Result<QueryBuilder<'static, Postgres>, Error> {
    filter.check(spec)?;
    if limit < 0 {
        return Err(Error::Limit);
    }
    let top = spec.top.ok_or(Error::NoTop)?;
    if spec.field(by).is_none() {
        return Err(Error::UnknownField(by.to_owned()));
    }
    let mut qb = QueryBuilder::new(
        "SELECT top, value, sum(n)::bigint AS count, min(first) AS first_at, max(last) AS last_at FROM (",
    );
    for (j, part) in parts_of(spec, filter, &[top.name, by], true)
        .into_iter()
        .enumerate()
    {
        if j > 0 {
            qb.push(" UNION ALL ");
        }
        let (first, last) = match part.tier {
            Tier::Raw => (
                format!("min({})", ident(spec.time)),
                format!("max({})", ident(spec.time)),
            ),
            _ => ("min(first_at)".to_owned(), "max(last_at)".to_owned()),
        };
        qb.push(format!(
            "SELECT {}::text AS top, {}::text AS value, {} AS n, {first} AS first, {last} AS last FROM {}",
            ident(top.name),
            ident(by),
            counted(part.tier),
            source(spec, part.tier)
        ));
        push_where(
            &mut qb,
            spec,
            filter,
            part.tier,
            Bounds::Stretch(part.from, part.to),
        );
        qb.push(" GROUP BY 1, 2");
    }
    qb.push(") AS parts GROUP BY 1, 2 ORDER BY 3 DESC, 1, 2 LIMIT ");
    qb.push_bind(limit);
    Ok(qb)
}

/// `sql` as a type that holds any value of it, so a cast cuts and rounds
/// nothing: without its typmods (`numeric(15,3)` is `numeric`, `varchar(3)`
/// `varchar`, `timestamp(3) with time zone` `timestamp with time zone`, an
/// `interval day` an `interval`), and `char(n)` as `bpchar` — bare, it holds
/// one character. Any other is left as it is: a `bit(n)` value of another
/// length is refused before ([`Filter::check`]), as the cast would cut it.
fn bare_type(sql: &str) -> String {
    let stripped = strip_typmods(sql);
    let lower = stripped.to_ascii_lowercase();
    let base = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    match base {
        // Bare, these are one character or one bit: their unbounded kin.
        "char" | "character" | "bpchar" | "nchar" | "national character" => "bpchar".to_owned(),
        "numeric"
        | "decimal"
        | "varchar"
        | "character varying"
        | "char varying"
        | "national character varying"
        | "nchar varying" => stripped,
        _ if is_type(base, "interval") => "interval".to_owned(),
        "timestamptz" | "timetz" => stripped,
        _ if is_type(base, "timestamp") || is_type(base, "time") => stripped,
        _ => sql.to_owned(),
    }
}

fn strip_typmods(sql: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in sql.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `base` is the built-in type `name`, bare or followed by what
/// spells it (`time with time zone`, `interval day`), not a type of another
/// name that begins alike (`interval_unit`).
pub(crate) fn is_type(base: &str, name: &str) -> bool {
    base == name
        || base
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with(' '))
}

/// Whether `value` is a value of `sql` whole, for the types whose cast from
/// text cuts or pads instead of refusing: a `bit(n)` holds `n` bits, a
/// `varbit(n)` up to `n`, a `"char"` one byte. Any other type is the
/// database's to judge.
fn fits(sql: &str, value: &str) -> bool {
    let lower = sql.trim().to_ascii_lowercase();
    let bare = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    let length = |prefix: &str| -> Option<usize> {
        bare.strip_prefix(prefix)?
            .trim()
            .strip_prefix('(')?
            .strip_suffix(')')?
            .trim()
            .parse()
            .ok()
    };
    if bare == "\"char\"" {
        // One byte, or one written as an octal escape (`\101`).
        let octal = value.len() == 4
            && value.starts_with('\\')
            && (b'0'..=b'3').contains(&value.as_bytes()[1])
            && value[2..].bytes().all(|b| (b'0'..=b'7').contains(&b));
        return value.len() <= 1 || octal;
    }
    // As the bit input reads it: binary after `b`, four bits a digit after
    // `x`, binary otherwise.
    let bits = || match value.as_bytes().first() {
        Some(b'b' | b'B') => value.len() - 1,
        Some(b'x' | b'X') => 4 * (value.len() - 1),
        _ => value.len(),
    };
    if let Some(n) = length("varbit").or_else(|| length("bit varying")) {
        return bits() <= n;
    }
    if bare == "bit" {
        return bits() == 1;
    }
    match length("bit") {
        Some(n) => bits() == n,
        None => true,
    }
}

/// Whether text is read as `sql` the same way whatever the session's
/// settings: a number, text, a uuid, a boolean. A timestamp reads by the
/// time zone and the date style, an enum by its catalog: not.
fn immutable_input(sql: &str) -> bool {
    let lower = sql.trim().to_ascii_lowercase();
    let bare = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
    let bare = bare.split('(').next().unwrap_or(bare).trim();
    matches!(
        bare,
        "smallint"
            | "integer"
            | "int"
            | "bigint"
            | "int2"
            | "int4"
            | "int8"
            | "numeric"
            | "decimal"
            | "real"
            | "double precision"
            | "float4"
            | "float8"
            | "text"
            | "varchar"
            | "character varying"
            | "bpchar"
            | "bit"
            | "varbit"
            | "uuid"
            | "boolean"
            | "bool"
    )
}

/// How a stretch counts its rows: one by one, or by the counts' sums.
fn counted(tier: Tier) -> &'static str {
    match tier {
        Tier::Raw => "count(*)::bigint",
        _ => "sum(events)::bigint",
    }
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn step_interval(step: Duration) -> sqlx::postgres::types::PgInterval {
    sqlx::postgres::types::PgInterval {
        months: 0,
        days: 0,
        microseconds: step.num_microseconds().unwrap_or(i64::MAX),
    }
}

#[cfg(all(test, feature = "serde"))]
mod json {
    use super::*;
    use chrono::TimeZone;

    /// The names `magic_logs_explorer`'s `BucketRow`, `FacetCountRow` and
    /// `GroupRow` read.
    #[test]
    fn the_answers_read_as_the_explorer_types_them() {
        let at = Utc.with_ymd_and_hms(2026, 10, 1, 6, 0, 0).unwrap();
        let bucket = Bucket {
            bucket: at,
            stack: Some("warning".into()),
            count: 3,
        };
        let facet = FacetCount {
            field: "kind".into(),
            value: None,
            count: 2,
        };
        let group = Group {
            top: Some("u1".into()),
            value: Some("door".into()),
            count: 5,
            first_at: Some(at),
            last_at: None,
        };
        assert_eq!(
            serde_json::to_value((bucket, facet, group)).unwrap(),
            serde_json::json!([
                { "bucket": "2026-10-01T06:00:00Z", "stack": "warning", "count": 3 },
                { "field": "kind", "value": null, "count": 2 },
                { "top": "u1", "value": "door", "count": 5,
                  "first_at": "2026-10-01T06:00:00Z", "last_at": null }
            ])
        );
    }

    /// The explorer's types for the rows are these, generated: a field
    /// renamed, added or typed otherwise here changes them there, and the
    /// explorer's type-check reads its fixtures against them.
    /// `UPDATE_CONTRACT=1` writes them.
    #[test]
    fn the_explorers_types_are_generated_from_these() {
        use ts_rs::TS;
        let cfg = ts_rs::Config::new().with_large_int("number");
        let mut text = "// Generated from magic_logs' answer rows by its test \
                        `the_explorers_types_are_generated_from_these`: UPDATE_CONTRACT=1 rewrites it.\n"
            .to_owned();
        for (docs, decl) in [
            (Bucket::docs(), Bucket::decl(&cfg)),
            (FacetCount::docs(), FacetCount::decl(&cfg)),
            (Group::docs(), Group::decl(&cfg)),
        ] {
            text.push('\n');
            // Rust's intra-doc links read as plain code in TypeScript.
            text.push_str(
                &docs
                    .unwrap_or_default()
                    .replace("[`", "`")
                    .replace("`]", "`"),
            );
            text.push_str("export ");
            text.push_str(&decl);
            text.push('\n');
        }
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../explorer/src/core/contract/rows.ts"
        );
        // A packaged copy of the crate has no explorer beside it.
        if !std::path::Path::new(path)
            .parent()
            .is_some_and(|p| p.exists())
        {
            return;
        }
        if std::env::var_os("UPDATE_CONTRACT").is_some() {
            std::fs::write(path, &text).unwrap();
        }
        let written = std::fs::read_to_string(path).unwrap_or_default();
        assert!(
            written == text,
            "explorer/src/core/contract/rows.ts is not what the crate serializes: \
             UPDATE_CONTRACT=1 rewrites it"
        );
    }
}
