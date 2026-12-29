//! Vector columns and the exact search of the nearest, held to a plain computation written here.

use super::*;
use coqui_db::records::{
    Bounds, Distance, Expr, Near, Nearest, Query, TextSearch, Vector, Words, floor_microseconds,
};

/// How many numbers most tables here hold: not a multiple of any register's width.
const LENGTH: usize = 19;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Passage {
    pub id: String,
    pub kind: i64,
    pub embedding: Vec<f32>,
    pub draft: Option<Vec<f64>>,
}

/// Passages with vectors of `length` numbers in both columns, in a table called `name`.
fn passages_of(name: &str, length: usize) -> Table<Passage> {
    Table::new::<Passage>(name)
        .key(&["id"])
        .index(&["kind"])
        .vector("embedding", Vector::new(length, Distance::Cosine))
        .vector("draft", Vector::new(length, Distance::Cosine))
}

fn passages() -> Table<Passage> {
    passages_of("passages", LENGTH)
}

fn passage(id: &str, kind: i64, embedding: &[f32]) -> Passage {
    Passage {
        id: id.to_owned(),
        kind,
        embedding: embedding.to_vec(),
        draft: None,
    }
}

/// Numbers in -1..1 that only look random, the same on every run.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let top = u16::try_from(self.0 >> 48).unwrap();
        f32::from(top) / 32_768.0 - 1.0
    }

    fn vector(&mut self, length: usize) -> Vec<f32> {
        (0..length).map(|_| self.next()).collect()
    }
}

/// The cosine distance as its definition reads.
fn plain_distance(left: &[f32], right: &[f32]) -> f64 {
    let (mut dot, mut left_squares, mut right_squares) = (0.0f64, 0.0f64, 0.0f64);
    for (left, right) in left.iter().zip(right) {
        let (left, right) = (f64::from(*left), f64::from(*right));
        dot += left * right;
        left_squares += left * left;
        right_squares += right * right;
    }
    1.0 - dot / (left_squares.sqrt() * right_squares.sqrt())
}

/// The ids of `rows`, each with a vector, nearest `asked`: sorted whole, then cut.
fn plain_nearest<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a [f32])>,
    asked: &[f32],
    limit: usize,
) -> Vec<(String, f64)> {
    let mut all: Vec<(String, f64)> = rows
        .into_iter()
        .map(|(id, vector)| (id.to_owned(), plain_distance(vector, asked)))
        .collect();
    all.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| left.0.as_bytes().cmp(right.0.as_bytes()))
    });
    all.truncate(limit);
    all
}

fn assert_same(found: &[Near<Passage>], expected: &[(String, f64)], what: &str) {
    let ids: Vec<&str> = found.iter().map(|near| near.row.row.id.as_str()).collect();
    let expected_ids: Vec<&str> = expected.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, expected_ids, "{what}");
    for (near, (id, distance)) in found.iter().zip(expected) {
        assert!(
            (near.distance - distance).abs() < 1e-12,
            "{what}, {id}: {} and {distance}",
            near.distance
        );
    }
}

fn stored(maker: &dyn Maker, table: &Table<Passage>, rows: &[Passage]) -> Store {
    let store = maker
        .store(&schema_of(1, &[table]))
        .expect("the store opens");
    put_all(&store, table, rows);
    store
}

fn put_all(store: &Store, table: &Table<Passage>, rows: &[Passage]) {
    store
        .write(|tx| {
            for row in rows {
                tx.insert(table, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

fn ids(store: &Store, table: &Table<Passage>, nearest: &Nearest) -> Vec<String> {
    store
        .read(|tx| tx.nearest(table, nearest))
        .unwrap()
        .into_iter()
        .map(|near| near.row.row.id)
        .collect()
}

/// `count` passages of seven kinds. Every ninth is twice the one before it, so as near anything
/// asked about; every fifth has no draft.
fn many(count: usize) -> Vec<Passage> {
    let mut numbers = Numbers(7);
    let mut rows: Vec<Passage> = Vec::new();
    for at in 0..count {
        let embedding = match rows.last() {
            Some(last) if at % 9 == 8 => last.embedding.iter().map(|n| 2.0 * n).collect(),
            _ => numbers.vector(LENGTH),
        };
        rows.push(Passage {
            // Scattered, so neither insertion nor key order is the order of the kinds.
            id: format!("p{:04}", at * 577 % count),
            kind: i64::try_from(at % 7).unwrap(),
            embedding,
            draft: (at % 5 != 0).then(|| {
                numbers
                    .vector(LENGTH)
                    .into_iter()
                    .map(f64::from)
                    .collect::<Vec<f64>>()
            }),
        });
    }
    rows
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Theme {
    pub kind: i64,
    pub open: bool,
}

pub fn the_nearest_are_those_a_plain_computation_finds(maker: &dyn Maker) {
    let table = passages();
    let themes = Table::new::<Theme>("themes").key(&["kind"]);
    let schema = RecordSchema::builder("test", 1)
        .table(&table)
        .table(&themes)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let rows = many(300);
    put_all(&store, &table, &rows);
    store
        .write(|tx| {
            for kind in 0..7 {
                let open = kind % 3 == 0;
                tx.insert(&themes, &Theme { kind, open })?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();

    type Keeps = fn(&Passage) -> bool;
    let open = Query::table(&themes).filter(Filter::eq("open", true));
    let one = rows[42].id.clone();
    let filters: Vec<(&str, Filter, Keeps)> = vec![
        ("all", Filter::all(), |_| true),
        ("a kind", Filter::eq("kind", 3), |row| row.kind == 3),
        ("in a query", Filter::in_query("kind", open), |row| {
            row.kind % 3 == 0
        }),
        (
            "either of two",
            Filter::eq("kind", 1).or(Filter::prefix("id", "p00")),
            |row| row.kind == 1 || row.id.starts_with("p00"),
        ),
        ("none", Filter::eq("kind", 70), |_| false),
    ];
    let mut numbers = Numbers(99);
    for asked in [numbers.vector(LENGTH), rows[10].embedding.clone()] {
        for limit in [1usize, 10, 299, 300, 1_000] {
            for (what, filter, keeps) in &filters {
                let nearest = Nearest::to("embedding", &asked)
                    .filter(filter.clone())
                    .limit(limit.try_into().unwrap());
                let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
                let kept = rows
                    .iter()
                    .filter(|row| keeps(row))
                    .map(|row| (row.id.as_str(), row.embedding.as_slice()));
                assert_same(&found, &plain_nearest(kept, &asked, limit), what);
                for near in found {
                    let id = near.row.row.id.clone();
                    let whole = rows.iter().find(|row| row.id == id).unwrap();
                    assert_eq!(&near.row.row, whole, "the whole row");
                    assert_eq!(near.row.key, [text(&id)]);
                    assert!(near.row.revision > 0);
                }
            }
        }
    }

    let asked = numbers.vector(LENGTH);
    let alone = Nearest::to("embedding", &asked)
        .filter(Filter::eq("id", one.as_str()))
        .limit(10);
    assert_eq!(ids(&store, &table, &alone), [one]);
    let both = Nearest::to("embedding", &asked)
        .filter(Filter::eq("kind", 2))
        .filter(Filter::lt("id", "p0100"))
        .limit(300);
    let expected = rows
        .iter()
        .filter(|row| row.kind == 2 && row.id.as_str() < "p0100")
        .count();
    assert_eq!(
        ids(&store, &table, &both).len(),
        expected,
        "two filters are and-ed"
    );
}

pub fn a_row_with_no_vector_is_near_nothing(maker: &dyn Maker) {
    let table = passages();
    let rows = many(60);
    let store = stored(maker, &table, &rows);
    let asked = Numbers(3).vector(LENGTH);
    let drafts: Vec<(&str, Vec<f32>)> = rows
        .iter()
        .filter_map(|row| {
            #[allow(clippy::cast_possible_truncation, reason = "each was an f32")]
            let draft = row.draft.as_ref()?.iter().map(|n| *n as f32).collect();
            Some((row.id.as_str(), draft))
        })
        .collect();
    assert_eq!(drafts.len(), 48);
    let nearest = Nearest::to("draft", &asked).limit(1_000);
    let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
    let expected = plain_nearest(
        drafts.iter().map(|(id, draft)| (*id, draft.as_slice())),
        &asked,
        1_000,
    );
    assert_same(&found, &expected, "drafts");

    let count = |filter: &Filter| store.read(|tx| tx.count(&table, filter)).unwrap();
    assert_eq!(count(&Filter::is_null("draft")), 12);
    assert_eq!(count(&Filter::not_null("draft")), 48);
    assert_eq!(count(&Filter::is_null("embedding")), 0);
    let empty = nearest.clone().filter(Filter::is_null("draft"));
    assert!(ids(&store, &table, &empty).is_empty());
    let filled = nearest.filter(Filter::not_null("draft"));
    assert_eq!(ids(&store, &table, &filled).len(), 48);
}

pub fn rows_at_one_distance_come_in_key_order(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let same = ["b", "a", "é", "B", "ab", "Z", "z", "", "a b", "😀", "ﬀ"];
    let mut rows: Vec<Passage> = same.iter().map(|id| passage(id, 0, &[1.0, 1.0])).collect();
    rows.push(passage("nearer", 0, &[1.0, 0.5]));
    rows.push(passage("farther", 0, &[-1.0, 0.0]));
    let store = stored(maker, &table, &rows);
    let mut sorted = same.map(str::to_owned);
    sorted.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for limit in 1..=rows.len() {
        let mut expected = vec!["nearer".to_owned()];
        expected.extend(sorted.iter().cloned());
        expected.push("farther".to_owned());
        expected.truncate(limit);
        let nearest = Nearest::to("embedding", &[1.0, 0.0]).limit(limit.try_into().unwrap());
        assert_eq!(ids(&store, &table, &nearest), expected, "limit {limit}");
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Reading {
    pub at: Timestamp,
    pub seen: Timestamp,
    pub sensor: i64,
    pub trace: Vec<f32>,
}

/// The rows answered are read back by their keys, so every kind of key must name its row.
pub fn a_key_of_every_kind_names_its_row(maker: &dyn Maker) {
    let table = Table::new::<Reading>("readings")
        .native_timestamp("at")
        .vector("trace", Vector::new(2, Distance::Cosine))
        .key(&["at", "seen", "sensor"])
        .key_column("part", ColumnKind::Bytes)
        .key_column("label", ColumnKind::Text);
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let before = at(-2, 999_999_999);
    let later = at(1_766_000_000, 123_456_789);
    let mut keys = Vec::new();
    for at in [before, later] {
        for seen in [later, before] {
            for sensor in [3, -3] {
                for part in [[0u8, 255], [0, 1]] {
                    keys.push((at, seen, sensor, part));
                }
            }
        }
    }
    store
        .write(|tx| {
            for (at, seen, sensor, part) in &keys {
                let row = Reading {
                    at: *at,
                    seen: *seen,
                    sensor: *sensor,
                    trace: vec![1.0, 0.0],
                };
                let key = [
                    Value::from(*at),
                    Value::from(*seen),
                    Value::Int(*sensor),
                    Value::from(&part[..]),
                    text("it's"),
                ];
                tx.insert_at(&table, &key, &row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let nearest = Nearest::to("trace", &[1.0, 0.0]).limit(100);
    let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
    let ordered = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 100))
        .unwrap();
    assert_eq!(ordered.len(), 16);
    let found: Vec<Stored<Reading>> = found.into_iter().map(|near| near.row).collect();
    assert_eq!(found, ordered, "every row, in key order");
    assert_eq!(found[0].row.at, floor_microseconds(before));
    assert_eq!(found[0].row.seen, before);

    let refused = store
        .read(|tx| tx.nearest(&table, &nearest.clone().limit(6_000)))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    assert!(refused.to_string().contains("1 to 5461 rows"), "{refused}");
}

/// What the database holds in `column` of the passage `id`.
fn raw(store: &Store, column: &str, id: &str) -> Value {
    store
        .database()
        .unwrap()
        .read_one(
            &format!("SELECT \"{column}\" FROM passages WHERE \"id\" = $1"),
            &[text(id)],
        )
        .unwrap()[0]
        .get(0)
        .unwrap()
        .clone()
}

pub fn a_vector_comes_back_with_the_same_bits(maker: &dyn Maker) {
    let odd = [
        1.5f32,
        -0.0,
        0.0,
        f32::MIN_POSITIVE,
        1e-45,
        -f32::MAX,
        0.1,
        16_777_217.0,
    ];
    let table = passages_of("passages", odd.len());
    let kinds: Vec<(ColumnKind, bool, Option<usize>)> = table
        .columns()
        .iter()
        .map(|column| {
            let length = column.vector().map(|vector| vector.length());
            (column.kind(), column.is_nullable(), length)
        })
        .collect();
    assert_eq!(
        kinds,
        [
            (ColumnKind::Text, false, None),
            (ColumnKind::Int, false, None),
            (ColumnKind::Vector, false, Some(8)),
            (ColumnKind::Vector, true, Some(8)),
        ]
    );
    let bits = |numbers: &[f32]| numbers.iter().map(|n| n.to_bits()).collect::<Vec<u32>>();
    let mut row = passage("a", 1, &odd);
    // The same numbers as `f64`s, and others an `f32` holds only nearly.
    row.draft = Some(odd.map(f64::from).to_vec());
    let store = stored(maker, &table, &[row.clone()]);
    let get = |id: &str| {
        store
            .read(|tx| tx.get(&table, &[text(id)]))
            .unwrap()
            .unwrap()
    };
    assert_eq!(bits(&get("a").row.embedding), bits(&odd));
    let draft = get("a").row.draft.unwrap();
    let expected: Vec<u64> = odd.iter().map(|n| f64::from(*n).to_bits()).collect();
    assert_eq!(
        draft.iter().map(|n| n.to_bits()).collect::<Vec<u64>>(),
        expected
    );
    let bytes: Vec<u8> = odd.iter().flat_map(|n| n.to_le_bytes()).collect();
    assert_eq!(raw(&store, "embedding", "a"), Value::Bytes(bytes.clone()));
    assert_eq!(raw(&store, "draft", "a"), Value::Bytes(bytes));

    let near = [
        0.1f64,
        1.0 / 3.0,
        16_777_217.0,
        1e-300,
        -2.5,
        3.0,
        1e30,
        -0.0,
    ];
    row.draft = Some(near.to_vec());
    let revision = get("a").revision;
    store
        .write(|tx| tx.update_if(&table, &[text("a")], revision, &row))
        .unwrap();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the nearest f32 is what is asked"
    )]
    let nearest = near.map(|n| f64::from(n as f32));
    assert_eq!(get("a").row.draft, Some(nearest.to_vec()));

    row.draft = None;
    store.write(|tx| tx.put(&table, &row)).unwrap();
    assert_eq!(get("a").row.draft, None);
    let set = [("draft", Expr::null())];
    let emptied = store.write(|tx| tx.update_where(&table, &Filter::all(), &set));
    assert_eq!(emptied.unwrap_err().kind(), ErrorKind::Usage);
    let taken = store
        .write(|tx| tx.take(&table, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(bits(&taken[0].row.embedding), bits(&odd));
}

/// A table of a run-time schema: its vectors are guatiao's lists of numbers.
pub fn a_run_time_record_keeps_a_vector(maker: &dyn Maker) {
    let schema = Passage::schema().unwrap();
    let table = Table::from_schema("passages", SchemaRef::new(&schema).unwrap())
        .key(&["id"])
        .vector("embedding", Vector::new(3, Distance::Cosine));
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let row = passage("a", 1, &[0.1, -2.0, 3e-9]).to_value().unwrap();
    store.write(|tx| tx.insert(&table, &row)).unwrap();
    let nearest = Nearest::to("embedding", &[0.1, -2.0, 3e-9]).limit(1);
    let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
    assert!(found[0].distance < 1e-15, "{}", found[0].distance);
    let back = Passage::from_value(&found[0].row.row).unwrap();
    assert_eq!(back.embedding, [0.1, -2.0, 3e-9]);
}

pub fn a_list_the_column_cannot_keep_is_refused_naming_its_row(maker: &dyn Maker) {
    let table = passages_of("passages", 3);
    let kept = passage("kept", 1, &[1.0, 2.0, 3.0]);
    let store = stored(maker, &table, std::slice::from_ref(&kept));
    let revision = store
        .read(|tx| tx.get(&table, &[text("kept")]))
        .unwrap()
        .unwrap()
        .revision;
    let draft = |numbers: &[f64]| Passage {
        draft: Some(numbers.to_vec()),
        ..kept.clone()
    };
    let embedding = |numbers: &[f32]| passage("kept", 1, numbers);
    for (row, column, why) in [
        (embedding(&[1.0, 2.0]), "embedding", "holds 2 numbers"),
        (embedding(&[]), "embedding", "holds 0 numbers"),
        (embedding(&[1.0; 4]), "embedding", "holds 4 numbers"),
        (embedding(&[1.0, f32::NAN, 1.0]), "embedding", "not finite"),
        (embedding(&[f32::INFINITY; 3]), "embedding", "not finite"),
        (embedding(&[0.0, -0.0, 0.0]), "embedding", "only zeros"),
        (draft(&[1.0, 1e39, 1.0]), "draft", "no finite 32-bit float"),
        (draft(&[1.0, 1.0, f64::NAN]), "draft", "not finite, at 2"),
        // Too small for an `f32`: all three would be kept as 0.
        (draft(&[1e-300; 3]), "draft", "only zeros"),
        (draft(&[1.0]), "draft", "holds 1 numbers"),
    ] {
        let writes = [
            store.write(|tx| tx.insert(&table, &row)),
            store.write(|tx| tx.put(&table, &row)),
            store.write(|tx| tx.update_if(&table, &[text("kept")], revision, &row)),
        ];
        for refused in writes {
            let refused = refused.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
            let said = refused.to_string();
            for part in [
                "table passages",
                "row keyed",
                &format!("column {column}"),
                why,
            ] {
                assert!(said.contains(part), "{part}: {said}");
            }
            assert_eq!(refused.row_key(), Some(&[text("kept")][..]));
        }
    }
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((&rows[0].row, rows[0].revision), (&kept, revision));
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Model {
    pub name: String,
    pub vector: Vec<f32>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Sketch {
    pub id: i64,
    pub by: Option<Model>,
}

/// A vector inside a flattened struct, in a table whose keys the database gives.
pub fn a_vector_of_a_flattened_field_is_searched(maker: &dyn Maker) {
    let table = Table::new::<Sketch>("sketches")
        .assigned_key_field("id")
        .flatten("by")
        .vector("by_vector", Vector::new(2, Distance::Cosine));
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let sketch = |vector: Option<[f32; 2]>| Sketch {
        id: 0,
        by: vector.map(|vector| Model {
            name: "m".to_owned(),
            vector: vector.to_vec(),
        }),
    };
    store
        .write(|tx| {
            for vector in [None, Some([0.0, 1.0]), Some([1.0, 0.0])] {
                tx.insert_assigned(&table, &sketch(vector))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let nearest = Nearest::to("by_vector", &[1.0, 0.0]).limit(9);
    let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
    let found: Vec<Sketch> = found.into_iter().map(|near| near.row.row).collect();
    let expected = [(3, [1.0, 0.0]), (2, [0.0, 1.0])].map(|(id, vector)| Sketch {
        id,
        ..sketch(Some(vector))
    });
    assert_eq!(found, expected);

    // The row has no key yet, so the refusal names only the table and the column.
    let refused = store
        .write(|tx| tx.insert_assigned(&table, &sketch(Some([0.0, 0.0]))))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    assert!(
        said.contains("table sketches: column by_vector holds only zeros"),
        "{said}"
    );
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Drawing {
    pub id: i64,
    pub words: String,
    pub counts: Vec<i64>,
    pub names: Vec<String>,
    pub flat: Vec<f32>,
    pub x: f64,
    pub y: f64,
    pub other: Vec<f32>,
}

pub fn a_declaration_a_vector_cannot_have_is_usage(_: &dyn Maker) {
    let two = Vector::new(2, Distance::Cosine);
    let drawings = || Table::new::<Drawing>("drawings");
    let keyed = || drawings().key(&["id"]);
    let vector = || keyed().vector("flat", two);
    let bounds = Bounds {
        min_x: "x",
        max_x: "flat",
        min_y: "y",
        max_y: "other",
    };
    let cases: Vec<(&str, Table<Drawing>, &str)> = vec![
        ("no such column", keyed().vector("round", two), "round"),
        ("text", keyed().vector("words", two), "words"),
        ("integers", keyed().vector("counts", two), "counts"),
        ("texts", keyed().vector("names", two), "names"),
        ("one number", keyed().vector("x", two), "column x"),
        (
            "no numbers",
            keyed().vector("flat", Vector::new(0, Distance::Cosine)),
            "not 0",
        ),
        (
            "too many",
            keyed().vector("flat", Vector::new(Vector::LONGEST + 1, Distance::Cosine)),
            "1 to 65536",
        ),
        (
            "a key",
            drawings().key(&["flat"]).vector("flat", two),
            "flat",
        ),
        (
            "the key",
            drawings().vector("flat", two).key(&["flat"]),
            "flat",
        ),
        ("an index", vector().index(&["id", "flat"]), "vector"),
        (
            "a partial index",
            vector().index_where(&["x"], &Filter::eq("flat", Value::Bytes(vec![0; 8]))),
            "vector",
        ),
        ("a unique", vector().unique("once", &["flat"]), "vector"),
        (
            "a text index",
            vector().text_index("flat", TextSearch::Words),
            "flat",
        ),
        ("a bounds index", vector().bounds_index(bounds), "flat"),
        ("a hash index", vector().hash_index("flat"), "vector"),
        ("flattened", vector().flatten("flat"), "flat"),
        ("an instant", vector().native_timestamp("flat"), "flat"),
    ];
    for (what, table, said) in cases {
        let refused = RecordSchema::builder("test", 1)
            .table(&table)
            .build()
            .expect_err(what);
        assert_eq!(refused.kind(), ErrorKind::Usage, "{what}: {refused}");
        assert!(refused.to_string().contains(said), "{what}: {refused}");
    }
    RecordSchema::builder("test", 1)
        .table(
            &keyed()
                .vector("flat", Vector::new(Vector::LONGEST, Distance::Cosine))
                .vector("other", Vector::new(1, Distance::Cosine))
                .index_where(&["x"], &Filter::not_null("flat")),
        )
        .build()
        .expect("the longest and the shortest are taken");
}

pub fn a_question_a_vector_cannot_answer_is_usage(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let store = stored(maker, &table, &[passage("a", 1, &[1.0, 2.0])]);
    let database = store.database().unwrap();
    let before = database.stats().statements;
    let to = |numbers: &[f32]| Nearest::to("embedding", numbers).limit(1);
    let one = || to(&[1.0, 1.0]);
    let filtered = |filter: Filter| one().filter(filter);
    let vectors = Query::table(&table).columns(&["embedding"]);
    let bytes = Value::Bytes(vec![0; 8]);
    let cases = [
        (Nearest::to("round", &[1.0, 1.0]).limit(1), "round"),
        (Nearest::to("kind", &[1.0, 1.0]).limit(1), "kind is not one"),
        (to(&[1.0]), "holds 1 numbers where its vectors hold 2"),
        (to(&[1.0, f32::NAN]), "not finite"),
        (to(&[0.0, 0.0]), "only zeros"),
        (Nearest::to("embedding", &[1.0, 1.0]), "needs a limit"),
        (one().limit(0), "1 to 32766 rows"),
        (one().limit(32_767), "1 to 32766 rows"),
        (one().limit(u64::MAX), "1 to 32766 rows"),
        (filtered(Filter::eq("round", 1)), "round"),
        (filtered(Filter::eq("kind", "one")), "kind"),
        (filtered(Filter::eq("embedding", bytes.clone())), "vector"),
        (
            filtered(Filter::in_list("draft", [bytes.clone()])),
            "vector",
        ),
        (filtered(Filter::in_list("draft", [0i64; 0])), "vector"),
        (
            filtered(Filter::in_query("kind", vectors.clone())),
            "vector",
        ),
    ];
    for (nearest, said) in cases {
        let refused = store.read(|tx| tx.nearest(&table, &nearest)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }

    let usage = |what: &str, refused: Option<Error>| {
        let refused = refused.unwrap_or_else(|| panic!("{what} was answered"));
        assert_eq!(refused.kind(), ErrorKind::Usage, "{what}: {refused}");
        assert!(refused.to_string().contains("embedding"), "{refused}");
    };
    let everything = Filter::all();
    let vector = || Expr::column("embedding");
    let words = Words::all("word").unwrap();
    for filter in [
        Filter::ne("embedding", bytes),
        Filter::contains("embedding", "a"),
        Filter::matches("embedding", words),
        vector().eq(vector()),
    ] {
        let found = store.read(|tx| tx.count(&table, &filter));
        usage("a filter", found.err());
    }
    let order = Order::asc("embedding");
    let found = store.read(|tx| tx.find(&table, &everything, &order, 1));
    usage("an order", found.err());
    for query in [
        vectors,
        Query::table(&table).select([vector()]),
        Query::table(&table).select([vector().byte_length()]),
        Query::table(&table)
            .select([Expr::count()])
            .group_by(&["embedding"]),
    ] {
        let found = store.read(|tx| tx.select::<Vec<Value>>(&query));
        usage("a query", found.err());
    }
    for set in [
        ("embedding", Expr::value(Value::Bytes(vec![0; 8]))),
        ("embedding", Expr::null()),
        ("kind", vector().byte_length()),
    ] {
        let written =
            store.write(|tx| tx.update_where(&table, &everything, std::slice::from_ref(&set)));
        usage("an update", written.err());
    }
    let elsewhere = passages_of("elsewhere", 2);
    let refused = store.read(|tx| tx.nearest(&elsewhere, &one())).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    let refused = store
        .read(|tx| tx.nearest_as::<(String,)>(&elsewhere, &one(), &["id"]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    // SQLite counts nothing for a transaction that ran no statement of the caller's.
    assert_eq!(database.stats().statements, before, "nothing was sent");
}

pub fn nearest_as_answers_the_columns_named(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let rows = [
        passage("a", 1, &[0.0, 1.0]),
        passage("b", 2, &[1.0, 0.0]),
        passage("c", 3, &[-1.0, 0.0]),
    ];
    let store = stored(maker, &table, &rows);
    let nearest = Nearest::to("embedding", &[3.0, 0.0]).limit(3);
    let before = store.database().unwrap().stats().statements;
    let found = store
        .read(|tx| tx.nearest_as::<(i64, String)>(&table, &nearest, &["kind", "id"]))
        .unwrap();
    assert_eq!(
        found,
        [
            ((2, "b".to_owned()), 0.0),
            ((1, "a".to_owned()), 1.0),
            ((3, "c".to_owned()), 2.0),
        ]
    );
    let sent = store.database().unwrap().stats().statements - before;
    assert_eq!(sent, 2, "the search, and the rows it answers");
    let found = store
        .read(|tx| tx.nearest_as::<Vec<Value>>(&table, &nearest, &[REVISION, "id"]))
        .unwrap();
    assert_eq!(found[0].0, [Value::Int(1), text("b")]);

    let none = nearest.clone().filter(Filter::eq("kind", 9));
    let found = store
        .read(|tx| tx.nearest_as::<(String,)>(&table, &none, &["id"]))
        .unwrap();
    assert!(found.is_empty());

    let refused = |columns: &[&str], said: &str| {
        let refused = store
            .read(|tx| tx.nearest_as::<(String,)>(&table, &nearest, columns))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        assert!(refused.to_string().contains(said), "{refused}");
    };
    refused(&[], "column");
    refused(&["embedding"], "vector");
    refused(&["round"], "round");
    refused(&["kind"], "kind");
    refused(&["id", "id"], "id");
    refused(&["id", "kind"], "2");
}

/// SQL can write bytes of the right length that are no vector.
pub fn a_stored_vector_that_is_none_is_refused_naming_its_row(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let rows: Vec<Passage> = (0..3_000)
        .map(|at| passage(&format!("{at:05}"), at, &[1.0, 2.0]))
        .collect();
    let store = stored(maker, &table, &rows);
    let write = |numbers: [f32; 2]| {
        let bytes: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
        store.write(|tx| {
            tx.sql(|tx| {
                tx.execute(
                    "UPDATE passages SET \"embedding\" = $1 WHERE \"id\" = '00007'",
                    &[Value::Bytes(bytes.clone())],
                )
            })
        })
    };
    let nearest = Nearest::to("embedding", &[1.0, 0.0]).limit(5);
    for (numbers, why) in [
        ([1.0, f32::NAN], "not finite, at 1"),
        ([f32::NEG_INFINITY, 1.0], "not finite, at 0"),
        ([0.0, 0.0], "only zeros"),
    ] {
        write(numbers).unwrap();
        store
            .read(|tx| {
                let refused = tx.nearest(&table, &nearest).unwrap_err();
                assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
                assert!(refused.to_string().contains(why), "{refused}");
                assert_eq!(refused.row_key(), Some(&[text("00007")][..]));
                // The rows left unread do not reach the transaction's next question.
                assert_eq!(tx.count(&table, &Filter::all())?, 3_000);
                let others = nearest.clone().filter(Filter::ne("id", "00007"));
                assert_eq!(tx.nearest(&table, &others)?.len(), 5);
                Ok::<_, Error>(())
            })
            .unwrap();
    }
    write([1.0, f32::NAN]).unwrap();
    let refused = store
        .read(|tx| tx.get(&table, &[text("00007")]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert_eq!(refused.row_key(), Some(&[text("00007")][..]));

    let short = store.write(|tx| {
        tx.sql(|tx| {
            tx.execute(
                "UPDATE passages SET \"embedding\" = $1",
                &[Value::Bytes(vec![0; 7])],
            )
        })
    });
    assert!(short.is_err(), "the database holds the length");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Text1 {
    pub id: String,
    pub body: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Text2 {
    pub id: String,
    pub body: String,
    pub embedding: Option<Vec<f32>>,
}

pub fn a_step_adds_a_vector_column(maker: &dyn Maker) {
    let old = Table::new::<Text1>("texts").key(&["id"]);
    let store = maker.store(&schema_of(1, &[&old])).unwrap();
    let row = Text1 {
        id: "a".to_owned(),
        body: "words".to_owned(),
    };
    store.write(|tx| tx.insert(&old, &row)).unwrap();
    drop(store);

    let new = Table::new::<Text2>("texts")
        .key(&["id"])
        .vector("embedding", Vector::new(3, Distance::Cosine));
    let refused = maker.store(&schema_of(2, &[&new])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    let schema = RecordSchema::builder("test", 2)
        .table(&new)
        .step(2, Step::add_column("texts", "embedding"))
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    store.check().unwrap();
    let nearest = Nearest::to("embedding", &[1.0, 0.0, 0.0]).limit(3);
    assert!(
        store
            .read(|tx| tx.nearest(&new, &nearest))
            .unwrap()
            .is_empty()
    );
    let filled = Text2 {
        id: "a".to_owned(),
        body: "words".to_owned(),
        embedding: Some(vec![1.0, 0.0, 0.0]),
    };
    store.write(|tx| tx.put(&new, &filled)).unwrap();
    let found = store.read(|tx| tx.nearest(&new, &nearest)).unwrap();
    assert_eq!(found[0].row.row, filled);
    let short = store.database().unwrap().write(|tx| {
        tx.execute(
            "UPDATE texts SET \"embedding\" = $1",
            &[Value::Bytes(vec![1; 8])],
        )
    });
    assert!(short.is_err(), "the column added holds its length");
}

/// The first `length` numbers of a passage's embedding, and no draft.
fn cut(length: usize) -> impl Fn(guatiao::Value) -> Result<guatiao::Value, MapError> {
    move |old| {
        let mut row = Passage::from_value(&old)?;
        row.embedding.truncate(length);
        row.draft = None;
        Ok(row.to_value().expect("a passage is a value"))
    }
}

pub fn a_copy_makes_a_list_a_vector_and_changes_a_length(maker: &dyn Maker) {
    let lists = Table::new::<Passage>("passages")
        .key(&["id"])
        .index(&["kind"]);
    let store = maker.store(&schema_of(1, &[&lists])).unwrap();
    let mut rows = many(20);
    for row in &mut rows {
        row.draft = None;
    }
    put_all(&store, &lists, &rows);
    drop(store);

    let vectors = passages();
    let copied = |version, from: &Table<Passage>, into: &Table<Passage>, length| {
        RecordSchema::builder("test", version)
            .table(into)
            .step(version, Step::copy(from, "passages", cut(length)))
            .build()
            .unwrap()
    };
    // A list in its wire encoding is never read as a vector's numbers.
    for schema in [schema_of(1, &[&vectors]), schema_of(2, &[&vectors])] {
        let refused = maker.store(&schema).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
        assert!(refused.to_string().contains("embedding"), "{refused}");
    }
    let wrong = maker
        .store(&copied(2, &vectors, &vectors, LENGTH))
        .unwrap_err();
    assert_eq!(wrong.kind(), ErrorKind::SchemaLacking, "{wrong}");
    assert!(wrong.to_string().contains("a copy from table"), "{wrong}");

    let store = maker.store(&copied(2, &lists, &vectors, LENGTH)).unwrap();
    store.check().unwrap();
    let kept = |store: &Store, table: &Table<Passage>| -> Vec<Passage> {
        store
            .read(|tx| tx.find(table, &Filter::all(), &Order::by_key(), 99))
            .unwrap()
            .into_iter()
            .map(|row| row.row)
            .collect()
    };
    rows.sort_by(|left, right| left.id.cmp(&right.id));
    assert_eq!(kept(&store, &vectors), rows);
    drop(store);

    let refused = maker.store(&copied(3, &lists, &lists, LENGTH)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");

    let shorter = passages_of("passages", 5);
    let store = maker.store(&copied(3, &vectors, &shorter, 5)).unwrap();
    for row in &mut rows {
        row.embedding.truncate(5);
    }
    assert_eq!(kept(&store, &shorter), rows);
    drop(store);

    let store = maker.store(&copied(4, &shorter, &lists, 5)).unwrap();
    assert_eq!(kept(&store, &lists), rows, "and a vector is a list again");
}

pub fn a_copy_of_a_list_that_is_no_vector_names_its_row_and_keeps_every_one(maker: &dyn Maker) {
    let lists = Table::new::<Passage>("passages").key(&["id"]);
    let store = maker.store(&schema_of(1, &[&lists])).unwrap();
    let rows = [
        passage("a", 1, &[1.0, 2.0]),
        passage("b", 2, &[1.0, 2.0, 3.0]),
        passage("c", 3, &[3.0, 4.0]),
    ];
    put_all(&store, &lists, &rows);
    drop(store);
    let vectors = passages_of("passages", 2);
    let schema = RecordSchema::builder("test", 2)
        .table(&vectors)
        .step(2, Step::copy(&lists, "passages", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&schema).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    assert!(
        said.contains("passages") && said.contains("column embedding holds 3 numbers"),
        "{said}"
    );
    assert_eq!(refused.row_key(), Some(&[text("b")][..]));
    let store = maker.store(&schema_of(1, &[&lists])).unwrap();
    let kept = store
        .read(|tx| tx.find(&lists, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(
        kept.into_iter().map(|row| row.row).collect::<Vec<_>>(),
        rows
    );
}

pub fn an_adopted_table_keeps_vectors_only_when_its_check_says_so(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let text_type = bytewise_text(&database);
    let (bytes, length, strict) = match database.dialect() {
        coqui_db::Dialect::Postgres => ("BYTEA", "octet_length", ""),
        _ => ("BLOB", "length", " STRICT"),
    };
    let check = |numbers: usize| format!("CHECK ({length}(\"embedding\") = {})", 4 * numbers);
    let adopt = |name: &str, embedding: &str, strict: &str| {
        database
            .write(|tx| {
                tx.batch(&format!(
                    "CREATE TABLE {name} (\"id\" {text_type} NOT NULL PRIMARY KEY, \
                     \"body\" {text_type} NOT NULL, \"embedding\" {bytes} {embedding}){strict}"
                ))?;
                tx.execute(
                    &format!("INSERT INTO {name} VALUES ('a', 'b', $1)"),
                    &[Value::Bytes(vec![0, 0, 128, 63, 0, 0, 0, 64])],
                )
            })
            .unwrap();
        let table = Table::new::<Text2>(name)
            .key(&["id"])
            .vector("embedding", Vector::new(2, Distance::Cosine));
        let schema = RecordSchema::builder(name, 1)
            .table(&table)
            .existing(1, &[name])
            .build()
            .unwrap();
        (maker.store(&schema), table)
    };
    let (store, table) = adopt("right_texts", &check(2), strict);
    let store = store.expect("a table with the check is adopted");
    let nearest = Nearest::to("embedding", &[1.0, 2.0]).limit(1);
    let found = store.read(|tx| tx.nearest(&table, &nearest)).unwrap();
    assert_eq!(found[0].row.row.embedding, Some(vec![1.0, 2.0]));
    assert_eq!(found[0].row.revision, 0);

    let mut cases = vec![
        (
            "bare_texts",
            String::new(),
            strict,
            "without this crate's length check",
        ),
        (
            "other_texts",
            format!("CHECK ({length}(\"embedding\") >= 8)"),
            strict,
            "without this crate's length check",
        ),
    ];
    if !strict.is_empty() {
        cases.push(("loose_texts", check(2), "", "not STRICT"));
    }
    for (name, embedding, strict, said) in cases {
        let refused = adopt(name, &embedding, strict).0.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
        let message = refused.to_string();
        assert!(
            message.contains(said) && message.contains(name) && message.contains("embedding"),
            "{message}"
        );
        assert_eq!(rows_of(&database, name), 1, "left as it was");
    }
}

/// One record type, and a table for each source and length, named when the program runs.
fn embeddings(source: &str, length: usize) -> (Table<Passage>, RecordSchema) {
    let name = format!("embeddings_{source}_{length}");
    let table = Table::new::<Passage>(&name)
        .key(&["id"])
        .index(&["kind"])
        .vector("embedding", Vector::new(length, Distance::Cosine));
    let schema = RecordSchema::builder(&name, 1)
        .table(&table)
        .build()
        .unwrap();
    (table, schema)
}

pub fn tables_named_and_sized_at_run_time_stand_side_by_side(maker: &dyn Maker) {
    let mut store = maker.store(&core_schema()).unwrap();
    let mut numbers = Numbers(11);
    let mut tables = Vec::new();
    for (source, length) in [("east", 128), ("west", 1_024), ("east", 256)] {
        let (table, schema) = embeddings(source, length);
        store.attach(&schema).unwrap();
        let vectors: Vec<Vec<f32>> = (0..12).map(|_| numbers.vector(length)).collect();
        store
            .write(|tx| {
                for (at, vector) in vectors.iter().enumerate() {
                    let kind = i64::try_from(at % 2).unwrap();
                    tx.insert(&table, &passage(&format!("{at:02}"), kind, vector))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
        tables.push((table, vectors));
    }
    // One transaction asks tables of different lengths.
    store
        .read(|tx| {
            for (table, vectors) in &tables {
                let nearest = Nearest::to("embedding", &vectors[5])
                    .filter(Filter::eq("kind", 1))
                    .limit(3);
                let odd = (0..12).filter(|at| at % 2 == 1);
                let names: Vec<(String, &Vec<f32>)> =
                    odd.map(|at| (format!("{at:02}"), &vectors[at])).collect();
                let expected = plain_nearest(
                    names
                        .iter()
                        .map(|(id, vector)| (id.as_str(), vector.as_slice())),
                    &vectors[5],
                    3,
                );
                assert_eq!(expected[0].0, "05");
                assert_same(&tx.nearest(table, &nearest)?, &expected, table.name());
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let asked = Nearest::to("embedding", &tables[0].1[0]).limit(1);
    let refused = store
        .read(|tx| tx.nearest(&tables[1].0, &asked))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    assert!(
        refused
            .to_string()
            .contains("holds 128 numbers where its vectors hold 1024"),
        "{refused}"
    );
    store.check().unwrap();
}

pub fn a_table_kept_at_another_length_is_lacking_and_a_retired_one_is_gone(maker: &dyn Maker) {
    let of = |length: usize, version: i64| {
        let table = passages_of("chunks", length);
        (named("chunks", version, &[&table]), table)
    };
    let (schema, table) = of(128, 1);
    let mut writer = maker.store(&core_schema()).unwrap();
    writer.attach(&schema).unwrap();
    let row = passage("a", 1, &Numbers(5).vector(128));
    writer.write(|tx| tx.insert(&table, &row)).unwrap();
    drop(writer);

    let mut store = maker.store(&core_schema()).unwrap();
    for version in [1, 2] {
        let refused = store.attach(&of(1_024, version).0).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
        let said = refused.to_string();
        for part in ["table chunks", "column embedding", "128", "1024"] {
            assert!(said.contains(part), "{part}: {said}");
        }
    }
    let database = store.database().unwrap();
    assert_eq!(rows_of(database, "chunks"), 1, "nothing changed");
    assert_eq!(
        number(
            database,
            "SELECT version FROM coqui_db_schema WHERE name = 'chunks'",
            &[]
        ),
        1
    );
    let mut again = maker.store(&core_schema()).unwrap();
    again.attach(&schema).expect("the length it is kept at");
    let kept = again
        .read(|tx| tx.get(&table, &[text("a")]))
        .unwrap()
        .unwrap();
    assert_eq!(kept.row, row);
    drop(again);

    let retired = store.retire("chunks", Retire::EvenWithRows).unwrap();
    assert_eq!((retired[0].table.as_str(), retired[0].rows), ("chunks", 1));
    assert!(!table_names(store.database().unwrap()).contains("chunks"));
    let (schema, table) = of(1_024, 1);
    store.attach(&schema).expect("made anew at the new length");
    let row = passage("a", 1, &Numbers(6).vector(1_024));
    store.write(|tx| tx.insert(&table, &row)).unwrap();
    let nearest = Nearest::to("embedding", &row.embedding).limit(1);
    assert_eq!(ids(&store, &table, &nearest), ["a"]);
}

pub fn a_check_changed_by_hand_is_found(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let store = stored(maker, &table, &[passage("a", 1, &[1.0, 2.0])]);
    store.check().unwrap();
    let database = store.database().unwrap();
    if database.dialect() == coqui_db::Dialect::Postgres {
        let name = database
            .read_one(
                "SELECT conname::text FROM pg_constraint WHERE conrelid = 'passages'::regclass \
                 AND contype = 'c' AND pg_get_constraintdef(oid) LIKE '%embedding%'",
                &[],
            )
            .unwrap()[0]
            .text(0)
            .unwrap();
        database
            .write(|tx| tx.batch(&format!("ALTER TABLE passages DROP CONSTRAINT \"{name}\"")))
            .unwrap();
    } else {
        database
            .write(|tx| {
                tx.batch(
                    "ALTER TABLE passages DROP COLUMN \"embedding\"; \
                     ALTER TABLE passages ADD COLUMN \"embedding\" BLOB NOT NULL DEFAULT x'00'",
                )
            })
            .unwrap();
    }
    let lacking = store.check().unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking, "{lacking}");
    assert!(
        lacking.to_string().contains("column embedding"),
        "{lacking}"
    );
}

/// The rows are found by one statement and read by another: a transaction sees its own writes in
/// both, and one that held the table sees nobody else's.
pub fn a_write_finds_what_it_wrote(maker: &dyn Maker) {
    let table = passages_of("passages", 2);
    let store = stored(maker, &table, &[passage("a", 1, &[0.0, 1.0])]);
    let nearest = Nearest::to("embedding", &[1.0, 0.0]).limit(9);
    let found = store
        .write(|tx| {
            tx.hold(&[&table])?;
            tx.insert(&table, &passage("b", 2, &[1.0, 0.0]))?;
            tx.put(&table, &passage("a", 9, &[1.0, 1.0]))?;
            tx.nearest_as::<(String, i64)>(&table, &nearest, &["id", "kind"])
        })
        .unwrap();
    let rows: Vec<(String, i64)> = found.into_iter().map(|(row, _)| row).collect();
    assert_eq!(rows, [("b".to_owned(), 2), ("a".to_owned(), 9)]);
}
