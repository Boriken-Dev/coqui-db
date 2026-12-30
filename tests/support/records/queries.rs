//! Typed reads: `Query` over one table and set operations of queries, `in_query` and its
//! negation, keyset cursors, orders by expression and with empty values placed, `distinct`,
//! `count_of` and `exists`, each answering the same on every store.

use std::collections::BTreeSet;

use coqui_db::records::{Expr, Query, floor_microseconds};

use super::grouping::Rng;
use super::*;

fn statements(store: &Store) -> u64 {
    store.database().unwrap().stats().statements
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Event {
    pub id: i64,
    pub at: Timestamp,
    pub kind: String,
    pub score: Option<i64>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Tagged {
    pub item: i64,
    pub tag: String,
}

/// Events keyed by id, with an index on (at, id) a keyset cursor over `at` uses.
fn events(name: &str, native: bool) -> Table<Event> {
    let table = Table::new::<Event>(name).key(&["id"]).index(&["at", "id"]);
    if native {
        table.native_timestamp("at")
    } else {
        table
    }
}

fn tagged(name: &str) -> Table<Tagged> {
    Table::new::<Tagged>(name).key(&["item", "tag"])
}

fn event(id: i64, at: Timestamp, kind: &str, score: Option<i64>) -> Event {
    Event {
        id,
        at,
        kind: kind.to_owned(),
        score,
    }
}

/// Two event tables (time spec and native instants) and a tag table, in one store.
struct Tables {
    store: Store,
    spec: Table<Event>,
    native: Table<Event>,
    tags: Table<Tagged>,
}

fn tables(maker: &dyn Maker) -> Tables {
    let (spec, native, tags) = (
        events("events", false),
        events("stamped", true),
        tagged("tags"),
    );
    let schema = RecordSchema::builder("test", 1)
        .table(&spec)
        .table(&native)
        .table(&tags)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    Tables {
        store,
        spec,
        native,
        tags,
    }
}

fn tag(tables: &Tables, pairs: &[(i64, &str)]) {
    tables
        .store
        .write(|tx| {
            for (item, tag) in pairs {
                tx.put(
                    &tables.tags,
                    &Tagged {
                        item: *item,
                        tag: (*tag).to_owned(),
                    },
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

/// The items tagged `tag`.
fn term(tables: &Tables, tag: &str) -> Query {
    Query::table(&tables.tags)
        .columns(&["item"])
        .filter(Filter::eq("tag", tag))
}

fn ints(tables: &Tables, query: &Query) -> Vec<i64> {
    tables
        .store
        .read(|tx| tx.select::<(i64,)>(query))
        .unwrap()
        .into_iter()
        .map(|(id,)| id)
        .collect()
}

fn set(tables: &Tables, query: &Query) -> BTreeSet<i64> {
    let found = ints(tables, query);
    let once: BTreeSet<i64> = found.iter().copied().collect();
    assert_eq!(
        once.len(),
        found.len(),
        "a set operation answers each row once"
    );
    once
}

fn of(ids: &[i64]) -> BTreeSet<i64> {
    ids.iter().copied().collect()
}

pub fn a_set_operation_answers_by_its_method_chain(maker: &dyn Maker) {
    let tables = tables(maker);
    tag(
        &tables,
        &[
            (1, "a"),
            (2, "a"),
            (3, "a"),
            (3, "b"),
            (4, "b"),
            (1, "c"),
            (3, "c"),
            (4, "c"),
        ],
    );
    let (a, b, c) = (term(&tables, "a"), term(&tables, "b"), term(&tables, "c"));
    // Plain SQL `a UNION b INTERSECT c` is a ∪ (b ∩ c) on PostgreSQL and (a ∪ b) ∩ c on SQLite:
    // the two trees answer differently, and each store answers each tree.
    let left = a.clone().union(b.clone()).intersect(c.clone());
    let right = a.clone().union(b.clone().intersect(c.clone()));
    assert_eq!(set(&tables, &left), of(&[1, 3, 4]));
    assert_eq!(set(&tables, &right), of(&[1, 2, 3, 4]));
    assert_eq!(
        set(&tables, &a.clone().except(b.clone().except(c.clone()))),
        of(&[1, 2, 3])
    );
    assert_eq!(
        set(&tables, &a.clone().except(b.clone()).except(c.clone())),
        of(&[2])
    );
    assert_eq!(
        set(&tables, &a.clone().intersect(b.clone().union(c.clone()))),
        of(&[1, 3])
    );
    assert_eq!(set(&tables, &a.clone().union(a.clone())), of(&[1, 2, 3]));
    // An order, a limit and an offset of a compound apply to the whole; of a side, to it.
    let whole = a.clone().union(b.clone()).order(Order::desc("item"));
    assert_eq!(ints(&tables, &whole.clone().limit(2)), [4, 3]);
    assert_eq!(ints(&tables, &whole.offset(1).limit(2)), [3, 2]);
    let side = a
        .clone()
        .order(Order::desc("item"))
        .limit(1)
        .union(b.clone());
    assert_eq!(set(&tables, &side), of(&[3, 4]));
    let counted = tables
        .store
        .read(|tx| {
            Ok::<_, Error>((
                tx.count_of(&left)?,
                tx.exists(&left)?,
                tx.exists(&a.clone().except(a.clone()))?,
            ))
        })
        .unwrap();
    assert_eq!(counted, (3, true, false));
}

/// A search over tagged items: every `all` term, at least one `any` term, no `not` term.
pub fn a_search_of_all_any_and_not_terms_is_one_query(maker: &dyn Maker) {
    let tables = tables(maker);
    tables_items(&tables, 1..=6);
    let items = &tables.spec;
    tag(
        &tables,
        &[
            (1, "red"),
            (2, "red"),
            (3, "red"),
            (4, "red"),
            (5, "blue"),
            (1, "big"),
            (2, "small"),
            (3, "big"),
            (6, "big"),
            (3, "old"),
        ],
    );
    let (all, any, not) = (["red"], ["big", "small"], ["old"]);
    let mut ids = Query::table(items).columns(&["id"]);
    for one in all {
        ids = ids.intersect(term(&tables, one));
    }
    let mut either: Option<Query> = None;
    for one in any {
        let next = term(&tables, one);
        either = Some(match either {
            None => next,
            Some(earlier) => earlier.union(next),
        });
    }
    if let Some(either) = either {
        ids = ids.intersect(either);
    }
    for one in not {
        ids = ids.except(term(&tables, one));
    }
    let before = statements(&tables.store);
    assert_eq!(set(&tables, &ids), of(&[1, 2]));
    assert_eq!(
        statements(&tables.store) - before,
        1,
        "one statement answers the search"
    );
    // Its answer filters another query, still one statement.
    let found = tables
        .store
        .read(|tx| {
            tx.rows(
                &tables.spec,
                &Query::table(&tables.spec)
                    .filter(Filter::in_query("id", ids.clone()))
                    .order(Order::desc("id")),
            )
        })
        .unwrap();
    assert_eq!(
        found.iter().map(|row| row.row.id).collect::<Vec<_>>(),
        [2, 1]
    );
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SetOp {
    Union,
    Intersect,
    Except,
}

const SET_OPS: [SetOp; 3] = [SetOp::Union, SetOp::Intersect, SetOp::Except];

/// An order of a side or of the whole by its item, with a limit, an offset, both or neither.
#[derive(Debug, Clone, Copy)]
struct Page {
    descending: bool,
    limit: Option<u64>,
    offset: Option<u64>,
}

/// A set operation as its method chain builds it, over the items of one tag at each leaf.
#[derive(Debug, Clone)]
enum Tree {
    Leaf(&'static str, Option<Page>),
    Op(SetOp, Box<Tree>, Box<Tree>, Option<Page>),
}

fn leaf(tag: &'static str) -> Tree {
    Tree::Leaf(tag, None)
}

fn op(operation: SetOp, left: Tree, right: Tree) -> Tree {
    Tree::Op(operation, Box::new(left), Box::new(right), None)
}

impl Tree {
    fn query(&self, tables: &Tables) -> Query {
        let (query, page) = match self {
            Tree::Leaf(tag, page) => (term(tables, tag), page),
            Tree::Op(operation, left, right, page) => {
                let (left, right) = (left.query(tables), right.query(tables));
                let query = match operation {
                    SetOp::Union => left.union(right),
                    SetOp::Intersect => left.intersect(right),
                    SetOp::Except => left.except(right),
                };
                (query, page)
            }
        };
        let Some(page) = page else {
            return query;
        };
        let mut query = query.order(if page.descending {
            Order::desc("item")
        } else {
            Order::asc("item")
        });
        if let Some(limit) = page.limit {
            query = query.limit(limit);
        }
        if let Some(offset) = page.offset {
            query = query.offset(offset);
        }
        query
    }

    /// What the tree answers, by Rust's set logic, in its order when it has one.
    fn answer(&self, tagged: &BTreeMap<&str, BTreeSet<i64>>) -> Vec<i64> {
        let (found, page): (BTreeSet<i64>, _) = match self {
            Tree::Leaf(tag, page) => (tagged[tag].clone(), page),
            Tree::Op(operation, left, right, page) => {
                let left: BTreeSet<i64> = left.answer(tagged).into_iter().collect();
                let right: BTreeSet<i64> = right.answer(tagged).into_iter().collect();
                let found = match operation {
                    SetOp::Union => left.union(&right).copied().collect(),
                    SetOp::Intersect => left.intersection(&right).copied().collect(),
                    SetOp::Except => left.difference(&right).copied().collect(),
                };
                (found, page)
            }
        };
        let mut found: Vec<i64> = found.into_iter().collect();
        let Some(page) = page else {
            return found;
        };
        if page.descending {
            found.reverse();
        }
        let skip = usize::try_from(page.offset.unwrap_or(0)).unwrap();
        let take = page
            .limit
            .map_or(usize::MAX, |limit| usize::try_from(limit).unwrap());
        found.into_iter().skip(skip).take(take).collect()
    }

    /// The same tree with a page on some of its nodes, the whole among them.
    fn paged(&self, rng: &mut Rng) -> Tree {
        let mut page = || {
            (rng.below(3) == 0).then(|| Page {
                descending: rng.below(2) == 0,
                limit: (rng.below(3) != 0).then(|| 1 + rng.below(8)),
                offset: (rng.below(3) == 0).then(|| 1 + rng.below(4)),
            })
        };
        match self {
            Tree::Leaf(tag, _) => Tree::Leaf(tag, page()),
            Tree::Op(operation, left, right, _) => {
                let page = page();
                Tree::Op(
                    *operation,
                    Box::new(left.paged(rng)),
                    Box::new(right.paged(rng)),
                    page,
                )
            }
        }
    }
}

/// Every tree of two operations over w, x and y and of three over w, x, y and z, each operation
/// any of the three: every pairing of operations, nested to the left and to the right.
fn every_tree() -> Vec<Tree> {
    let (w, x, y, z) = (leaf("w"), leaf("x"), leaf("y"), leaf("z"));
    let mut trees = Vec::new();
    for a in SET_OPS {
        for b in SET_OPS {
            trees.push(op(b, op(a, w.clone(), x.clone()), y.clone()));
            trees.push(op(a, w.clone(), op(b, x.clone(), y.clone())));
            for c in SET_OPS {
                let (w, x, y, z) = (w.clone(), x.clone(), y.clone(), z.clone());
                trees.push(op(
                    c,
                    op(b, op(a, w.clone(), x.clone()), y.clone()),
                    z.clone(),
                ));
                trees.push(op(
                    c,
                    op(a, w.clone(), op(b, x.clone(), y.clone())),
                    z.clone(),
                ));
                trees.push(op(
                    b,
                    op(a, w.clone(), x.clone()),
                    op(c, y.clone(), z.clone()),
                ));
                trees.push(op(
                    a,
                    w.clone(),
                    op(c, op(b, x.clone(), y.clone()), z.clone()),
                ));
                trees.push(op(a, w, op(b, x, op(c, y, z))));
            }
        }
    }
    trees
}

/// Every tree of set operations three levels deep, each also with ordered, limited and offset
/// sides, answers what Rust's set logic does. Each region of the four tags' Venn diagram holds
/// items, so two trees answer alike only when they mean the same set: a side read with another
/// store's precedence answers otherwise.
pub fn nested_set_operations_answer_as_rust_does(maker: &dyn Maker) {
    let tables = tables(maker);
    let tags = ["w", "x", "y", "z"];
    let mut tagged: BTreeMap<&str, BTreeSet<i64>> = BTreeMap::new();
    let mut pairs = Vec::new();
    for region in 1..16_i64 {
        for copy in 1..=2 {
            let item = region * 10 + copy;
            for (bit, tag) in tags.iter().enumerate() {
                if region & (1 << bit) != 0 {
                    pairs.push((item, *tag));
                    tagged.entry(tag).or_default().insert(item);
                }
            }
        }
    }
    tag(&tables, &pairs);
    let mut rng = Rng(0x5851_f42d_4c95_7f2d);
    let trees = every_tree();
    assert_eq!(trees.len(), 2 * 9 + 5 * 27);
    let mut cases = Vec::new();
    for tree in &trees {
        cases.push(tree.clone());
        cases.push(tree.paged(&mut rng));
        cases.push(tree.paged(&mut rng));
    }
    tables
        .store
        .read(|tx| {
            for case in &cases {
                let query = case.query(&tables);
                let expected = case.answer(&tagged);
                let found: Vec<i64> = tx
                    .select::<(i64,)>(&query)?
                    .into_iter()
                    .map(|(id,)| id)
                    .collect();
                let ordered = matches!(case, Tree::Leaf(_, Some(_)) | Tree::Op(_, _, _, Some(_)));
                if ordered {
                    assert_eq!(found, expected, "{case:?}");
                } else {
                    let once: BTreeSet<i64> = found.iter().copied().collect();
                    assert_eq!(once.len(), found.len(), "each row once: {case:?}");
                    assert_eq!(once, expected.iter().copied().collect(), "{case:?}");
                }
                assert_eq!(
                    tx.count_of(&query)?,
                    u64::try_from(expected.len()).unwrap(),
                    "{case:?}"
                );
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

/// Events 1..=n in the time spec table, the rows a search reads.
fn tables_items(tables: &Tables, ids: std::ops::RangeInclusive<i64>) {
    tables
        .store
        .write(|tx| {
            for id in ids.clone() {
                tx.put(&tables.spec, &event(id, at(1_000 + id, 0), "k", None))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

pub fn in_query_compares_with_what_a_query_answers(maker: &dyn Maker) {
    let tables = tables(maker);
    tables_items(&tables, 1..=5);
    let hostile = "') OR 1=1 --";
    tag(
        &tables,
        &[(1, "x"), (2, "y"), (3, hostile), (4, "x"), (9, "x")],
    );
    let ids = |filter: Filter| -> Vec<i64> {
        tables
            .store
            .read(|tx| tx.rows(&tables.spec, &Query::table(&tables.spec).filter(filter)))
            .unwrap()
            .into_iter()
            .map(|row| row.row.id)
            .collect()
    };
    assert_eq!(ids(Filter::in_query("id", term(&tables, "x"))), [1, 4]);
    assert_eq!(ids(Filter::in_query("id", term(&tables, hostile))), [3]);
    assert_eq!(
        ids(Filter::in_query(
            "id",
            term(&tables, "x")
                .filter(Filter::gt("item", 1))
                .union(term(&tables, "y"))
        )),
        [2, 4]
    );
    assert_eq!(
        ids(Filter::in_query(
            "id",
            term(&tables, "x").order(Order::desc("item")).limit(2)
        )),
        [4],
        "the two highest items tagged x are 9 and 4"
    );
    assert_eq!(
        ids(Filter::gt("id", 1).and(Filter::in_query("id", term(&tables, "x")))),
        [4]
    );
    // The filter's values, those of each query and a list beside them are numbered apart.
    let low = term(&tables, "x").filter(Filter::lt("item", 5));
    assert_eq!(
        ids(Filter::gt("id", 1)
            .and(Filter::in_query("id", term(&tables, "x")))
            .and(Filter::in_query("id", term(&tables, "y").union(low)))
            .or(Filter::in_list("id", [5]))),
        [4, 5]
    );
    // An instant compares as itself: a time spec's two columns, a native instant's one.
    tables
        .store
        .write(|tx| {
            for id in 1..=3 {
                tx.put(&tables.native, &event(id, at(1_000 + id, 500), "k", None))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    for table in [&tables.spec, &tables.native] {
        let same_instant = Filter::in_query(
            "at",
            Query::table(table)
                .columns(&["at"])
                .filter(Filter::eq("id", 2)),
        );
        let found = tables
            .store
            .read(|tx| tx.select::<(i64,)>(&Query::table(table).filter(same_instant.clone())))
            .unwrap();
        assert_eq!(found, [(2,)]);
    }
    // Columns as a row: (item, tag) pairs a query answers.
    let same = tables
        .store
        .read(|tx| {
            tx.select::<(i64, String)>(
                &Query::table(&tables.tags).filter(Filter::tuple_in_query(
                    &["item", "tag"],
                    Query::table(&tables.tags)
                        .filter(Filter::eq("tag", "x").and(Filter::lt("item", 5))),
                )),
            )
        })
        .unwrap();
    assert_eq!(same, [(1, "x".to_owned()), (4, "x".to_owned())]);
}

pub fn in_query_over_many_rows_is_read_by_the_database(maker: &dyn Maker) {
    let tables = tables(maker);
    tables_items(&tables, 1..=3);
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO tags (item, tag, coqui_db_revision) WITH RECURSIVE n(i) AS (SELECT 1 \
                 UNION ALL SELECT i + 1 FROM n WHERE i < 100000) SELECT i, CASE WHEN i % 2 = 0 \
                 THEN 'even' ELSE 'odd' END, 1 FROM n",
                &[],
            )
        })
        .unwrap();
    let query = Query::table(&tables.spec).filter(Filter::in_query("id", term(&tables, "even")));
    let before = statements(&tables.store);
    let counted = tables.store.read(|tx| tx.count_of(&query)).unwrap();
    assert_eq!(counted, 1, "of items 1, 2 and 3 only 2 is even");
    assert_eq!(statements(&tables.store) - before, 1);
    let all = tables
        .store
        .read(|tx| tx.count_of(&term(&tables, "odd")))
        .unwrap();
    assert_eq!(all, 50_000);
}

pub fn not_answers_what_its_filter_does_not_empty_columns_included(maker: &dyn Maker) {
    let tables = tables(maker);
    tables
        .store
        .write(|tx| {
            tx.put(&tables.spec, &event(1, at(1, 0), "a", Some(1)))?;
            tx.put(&tables.spec, &event(2, at(2, 0), "b", Some(2)))?;
            tx.put(&tables.spec, &event(3, at(3, 0), "c", None))
        })
        .unwrap();
    tag(&tables, &[(1, "x"), (3, "x")]);
    let ids = |filter: Filter| -> Vec<i64> {
        tables
            .store
            .read(|tx| tx.select::<(i64,)>(&Query::table(&tables.spec).filter(filter)))
            .unwrap()
            .into_iter()
            .map(|(id,)| id)
            .collect()
    };
    // SQL's NOT of a comparison with an empty column is empty, and drops the row: `not` keeps it.
    assert_eq!(ids(Filter::eq("score", 1).not()), [2, 3]);
    assert_eq!(
        ids(Filter::eq("score", 1).or(Filter::eq("kind", "c")).not()),
        [2]
    );
    assert_eq!(ids(Filter::gt("score", 1).not().not()), [2]);
    assert_eq!(ids(Filter::not_null("score")), [1, 2]);
    assert_eq!(ids(Filter::is_null("score").not()), [1, 2]);
    // A negated in_query of one table is an anti-join, answering what NOT EXISTS answers.
    let anti = ids(Filter::in_query("id", term(&tables, "x")).not());
    assert_eq!(anti, [2]);
    let by_hand: Vec<i64> = maker
        .database()
        .unwrap()
        .read(|tx| {
            tx.query(
                "SELECT id FROM events e WHERE NOT EXISTS (SELECT 1 FROM tags t WHERE t.tag = 'x' \
                 AND t.item = e.id) ORDER BY id",
                &[],
            )?
            .iter()
            .map(|row| row.int(0))
            .collect::<coqui_db::Result<Vec<i64>>>()
        })
        .unwrap();
    assert_eq!(anti, by_hand);
    assert_eq!(
        ids(Filter::in_query("id", term(&tables, "x").limit(1)).not()),
        [2, 3],
        "a limited query is negated as a whole"
    );
    // A negated in_query also removes and updates.
    let removed = tables
        .store
        .write(|tx| {
            tx.delete_where(
                &tables.spec,
                &Filter::in_query("id", term(&tables, "x")).not(),
            )
        })
        .unwrap();
    assert_eq!(removed, 1);
    let refused = tables
        .store
        .read(|tx| {
            tx.select::<(i64,)>(&Query::table(&tables.spec).filter(
                Filter::in_query("score", Query::table(&tables.spec).columns(&["score"])).not(),
            ))
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// Many rows with ties: few instants, few kinds, so a page often ends inside a tie.
fn tied(tables: &Tables, native: bool) -> &Table<Event> {
    let table = if native { &tables.native } else { &tables.spec };
    tables
        .store
        .write(|tx| {
            for id in 1..=40_i64 {
                let nanos = u32::try_from(id % 4).unwrap() * 250_000_000;
                let score = (id % 5 != 0).then_some(id % 3);
                let kind = ["a", "b", "c"][usize::try_from(id % 3).unwrap()];
                tx.put(
                    table,
                    &event(id, at(1_700_000_000 + id % 3, nanos), kind, score),
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    table
}

/// The cursor of `row` in `order`: its order columns', then the id.
fn cursor_of(row: &Event, columns: &[&str]) -> Vec<Value> {
    let mut values: Vec<Value> = columns
        .iter()
        .map(|column| match *column {
            "at" => Value::from(row.at),
            "kind" => Value::from(row.kind.as_str()),
            "id" => Value::Int(row.id),
            other => panic!("no cursor column {other}"),
        })
        .collect();
    if !columns.contains(&"id") {
        values.push(Value::Int(row.id));
    }
    values
}

fn page(
    tables: &Tables,
    table: &Table<Event>,
    order: &Order,
    after: Option<Filter>,
    size: u64,
) -> Vec<Event> {
    let query = Query::table(table)
        .filter(after.unwrap_or_default())
        .order(order.clone())
        .limit(size);
    tables
        .store
        .read(|tx| tx.rows(table, &query))
        .unwrap()
        .into_iter()
        .map(|row| row.row)
        .collect()
}

pub fn keyset_pages_visit_every_row_once(maker: &dyn Maker) {
    let tables = tables(maker);
    for native in [false, true] {
        let table = tied(&tables, native);
        let orders: [(Order, &[&str]); 5] = [
            (Order::asc("at"), &["at"]),
            (Order::desc("at"), &["at"]),
            (Order::desc("kind").then_asc("at"), &["kind", "at"]),
            (
                Order::asc("kind").then_desc("at").then_desc("id"),
                &["kind", "at", "id"],
            ),
            (Order::desc("at").then_asc("id"), &["at", "id"]),
        ];
        for (order, columns) in orders {
            let said = format!("native {native}, {order:?}");
            let whole: Vec<i64> = page(&tables, table, &order, None, 1_000)
                .iter()
                .map(|row| row.id)
                .collect();
            assert_eq!(whole.len(), 40, "{said}");
            // Forward, strictly past the last row of each page.
            let mut seen = Vec::new();
            let mut after = None;
            loop {
                let rows = page(&tables, table, &order, after.take(), 7);
                let Some(last) = rows.last() else { break };
                after = Some(Filter::past(&order, &cursor_of(last, columns)));
                seen.extend(rows.iter().map(|row| row.id));
                assert!(seen.len() <= 40, "{said}: a row came twice");
            }
            assert_eq!(seen, whole, "{said}: every row once, in order");
            // Backward from the end, in the reversed order.
            let back = order.reversed();
            let mut behind = Vec::new();
            let mut before = None;
            loop {
                let rows = page(&tables, table, &back, before.take(), 6);
                let Some(last) = rows.last() else { break };
                before = Some(Filter::past(&back, &cursor_of(last, columns)));
                behind.extend(rows.iter().map(|row| row.id));
                assert!(behind.len() <= 40, "{said}: a row came twice backward");
            }
            behind.reverse();
            assert_eq!(behind, whole, "{said}: backward");
            // At or past repeats the cursor's own row first.
            let first = page(&tables, table, &order, None, 5);
            let again = page(
                &tables,
                table,
                &order,
                Some(Filter::at_or_past(&order, &cursor_of(&first[4], columns))),
                3,
            );
            assert_eq!(again[0].id, first[4].id, "{said}");
            assert_eq!(again[1].id, whole[5], "{said}");
        }
    }
}

pub fn a_cursor_finer_than_a_timestamp_keeps_its_meaning(maker: &dyn Maker) {
    let tables = tables(maker);
    let base = at(1_700_000_000, 123_456_000);
    let later = at(1_700_000_000, 123_457_000);
    tables
        .store
        .write(|tx| {
            for (id, when) in [(1, base), (2, base), (3, later)] {
                tx.put(&tables.native, &event(id, when, "k", None))?;
                tx.put(&tables.spec, &event(id, when, "k", None))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let fine = Value::from(at(1_700_000_000, 123_456_500));
    let ids = |table: &Table<Event>, order: Order| -> Vec<i64> {
        page(
            &tables,
            table,
            &order,
            Some(Filter::past(&order, &[fine.clone(), Value::Int(1)])),
            10,
        )
        .iter()
        .map(|row| row.id)
        .collect()
    };
    // Between the stored instants: past it ascending is the later row, descending the earlier.
    for table in [&tables.native, &tables.spec] {
        assert_eq!(ids(table, Order::asc("at")), [3]);
        assert_eq!(
            ids(table, Order::desc("at")),
            [1, 2],
            "ties on the key, ascending"
        );
        assert_eq!(ids(table, Order::desc("at").then_desc("id")), [2, 1]);
    }
}

pub fn an_order_sorts_by_expressions_and_places_empty_values(maker: &dyn Maker) {
    let tables = tables(maker);
    tables
        .store
        .write(|tx| {
            tx.put(&tables.spec, &event(1, at(10, 0), "b", Some(5)))?;
            tx.put(&tables.spec, &event(2, at(20, 0), "a", None))?;
            tx.put(&tables.spec, &event(3, at(30, 0), "c", Some(1)))?;
            tx.put(&tables.spec, &event(4, at(40, 0), "a", Some(5)))
        })
        .unwrap();
    let ids = |order: Order| -> Vec<i64> {
        page(&tables, &tables.spec, &order, None, 10)
            .iter()
            .map(|row| row.id)
            .collect()
    };
    assert_eq!(
        ids(Order::asc("score")),
        [2, 3, 1, 4],
        "empty first ascending"
    );
    assert_eq!(ids(Order::asc("score").empty_last()), [3, 1, 4, 2]);
    assert_eq!(
        ids(Order::desc("score")),
        [1, 4, 3, 2],
        "empty last descending"
    );
    assert_eq!(ids(Order::desc("score").empty_first()), [2, 1, 4, 3]);
    assert_eq!(ids(Order::desc("score").reversed()), [2, 3, 4, 1]);
    assert_eq!(ids(Order::asc("kind").then_desc("score")), [4, 2, 1, 3]);
    assert_eq!(
        ids(Order::desc_by(
            Expr::column("score")
                .coalesce(Expr::value(0))
                .add(Expr::column("id"))
        )),
        [4, 1, 3, 2]
    );
    assert_eq!(
        ids(Order::asc_by(Expr::column("score").add(Expr::column("id"))).empty_last()),
        [3, 1, 4, 2]
    );
    assert_eq!(
        ids(Order::desc_by(
            Expr::column("at").add(Expr::duration(std::time::Duration::from_secs(1)))
        )),
        [4, 3, 2, 1]
    );
    let copied = page(&tables, &tables.spec, &Order::by_key(), None, 10);
    tables
        .store
        .write(|tx| {
            for row in &copied {
                tx.put(&tables.native, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let native: Vec<i64> = page(
        &tables,
        &tables.native,
        &Order::desc_by(Expr::column("at").sub(Expr::duration(std::time::Duration::from_nanos(1)))),
        None,
        10,
    )
    .iter()
    .map(|row| row.id)
    .collect();
    assert_eq!(native, [4, 3, 2, 1]);
    // take sorts by an expression too, on SQLite after the rows come back.
    let taken = tables
        .store
        .write(|tx| {
            tx.take(
                &tables.spec,
                &Filter::all(),
                &Order::asc("score").empty_last().then_desc("id"),
                4,
            )
        })
        .unwrap();
    assert_eq!(
        taken.iter().map(|row| row.row.id).collect::<Vec<_>>(),
        [3, 4, 1, 2],
        "the empty score last"
    );
}

pub fn distinct_and_typed_cells_read_what_a_query_answers(maker: &dyn Maker) {
    let tables = tables(maker);
    tag(&tables, &[(2, "a"), (1, "b"), (2, "c"), (1, "a"), (3, "a")]);
    let items: Vec<(i64,)> = tables
        .store
        .read(|tx| tx.select(&Query::table(&tables.tags).columns(&["item"]).distinct()))
        .unwrap();
    assert_eq!(items, [(1,), (2,), (3,)]);
    let tags: Vec<(String,)> = tables
        .store
        .read(|tx| {
            tx.select(
                &Query::table(&tables.tags)
                    .columns(&["tag"])
                    .distinct()
                    .order(Order::desc("tag"))
                    .limit(2),
            )
        })
        .unwrap();
    assert_eq!(tags, [("c".to_owned(),), ("b".to_owned(),)]);
    let counted = tables
        .store
        .read(|tx| tx.count_of(&Query::table(&tables.tags).columns(&["item"]).distinct()))
        .unwrap();
    assert_eq!(counted, 3);
    // Every cell kind, an instant of either kind, an empty column as None.
    let when = at(1_766_000_000, 123_456_789);
    tables
        .store
        .write(|tx| {
            tx.put(&tables.spec, &event(1, when, "k", None))?;
            tx.put(&tables.native, &event(1, when, "k", Some(7)))
        })
        .unwrap();
    let twice = tables
        .store
        .read(|tx| tx.select::<(i64, i64)>(&Query::table(&tables.spec).columns(&["id", "id"])))
        .unwrap_err();
    assert_eq!(twice.kind(), ErrorKind::Usage, "{twice}");
    let spec: Vec<(i64, Timestamp, String, Option<i64>, Value)> = tables
        .store
        .read(|tx| {
            tx.select(&Query::table(&tables.spec).columns(&["id", "at", "kind", "score", REVISION]))
        })
        .unwrap();
    assert_eq!(spec[0].0, 1);
    assert_eq!(spec[0].1, when, "a time spec keeps its nanoseconds");
    assert_eq!(spec[0].3, None);
    assert!(matches!(spec[0].4, Value::Int(revision) if revision > 0));
    let native: Vec<(Timestamp, Option<i64>)> = tables
        .store
        .read(|tx| tx.select(&Query::table(&tables.native).columns(&["at", "score"])))
        .unwrap();
    assert_eq!(native, [(floor_microseconds(when), Some(7))]);
    let empty = tables
        .store
        .read(|tx| tx.select::<(i64,)>(&Query::table(&tables.spec).columns(&["score"])))
        .unwrap_err();
    assert_eq!(empty.kind(), ErrorKind::InvalidData, "{empty}");
}

/// A read that should be refused, run in a record transaction.
type Case<'a> = Box<dyn Fn(&mut RecordTx<'_>) -> coqui_db::Result<()> + 'a>;

pub fn a_query_is_usage_before_anything_is_sent(maker: &dyn Maker) {
    let tables = tables(maker);
    let stranger = tagged("strangers");
    let otherwise = events("events", false).index(&["kind"]);
    let cases: Vec<(&str, Case<'_>)> = vec![
        (
            "no column",
            Box::new(|tx| {
                tx.select::<(i64,)>(&Query::table(&tables.spec).columns(&["nope"]))
                    .map(drop)
            }),
        ),
        (
            "cannot be compared",
            Box::new(|tx| {
                tx.count_of(&Query::table(&tables.spec).filter(Filter::eq("kind", 1)))
                    .map(drop)
            }),
        ),
        (
            "1 and 2 columns",
            Box::new(|tx| {
                tx.exists(&term(&tables, "a").union(Query::table(&tables.tags)))
                    .map(drop)
            }),
        ),
        (
            "may be",
            Box::new(|tx| {
                let order = Order::asc("score");
                let cursor = Filter::past(&order, &[Value::Int(1), Value::Int(1)]);
                tx.count_of(&Query::table(&tables.spec).filter(cursor))
                    .map(drop)
            }),
        ),
        (
            "may not be empty",
            Box::new(|tx| {
                let negated =
                    Filter::in_query("score", Query::table(&tables.spec).columns(&["score"])).not();
                tx.count_of(&Query::table(&tables.spec).filter(negated))
                    .map(drop)
            }),
        ),
        (
            "a tuple of 2",
            Box::new(|tx| tx.select::<(i64, i64)>(&term(&tables, "a")).map(drop)),
        ),
        (
            "does not take",
            Box::new(|tx| tx.select::<(String,)>(&term(&tables, "a")).map(drop)),
        ),
        (
            "no schema",
            Box::new(|tx| tx.count_of(&Query::table(&stranger)).map(drop)),
        ),
        (
            "no schema",
            Box::new(|tx| {
                tx.count_of(&Query::table(&tables.spec).filter(Filter::in_query(
                    "id",
                    Query::table(&stranger).columns(&["item"]),
                )))
                .map(drop)
            }),
        ),
        (
            "declared otherwise",
            Box::new(|tx| tx.count_of(&Query::table(&otherwise)).map(drop)),
        ),
        (
            "rows reads whole rows",
            Box::new(|tx| {
                tx.rows(&tables.spec, &Query::table(&tables.spec).columns(&["id"]))
                    .map(drop)
            }),
        ),
        (
            "is filtered through its sides",
            Box::new(|tx| {
                tx.count_of(
                    &term(&tables, "a")
                        .union(term(&tables, "b"))
                        .filter(Filter::all()),
                )
                .map(drop)
            }),
        ),
    ];
    let before = statements(&tables.store);
    tables.store.read(|_| Ok::<_, Error>(())).unwrap();
    let empty = statements(&tables.store) - before;
    for (said, case) in cases {
        let before = statements(&tables.store);
        let refused = tables.store.read(|tx| case(tx)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
        assert_eq!(
            statements(&tables.store) - before,
            empty,
            "{said}: nothing is sent but the transaction"
        );
    }
}

pub fn a_trim_removes_exactly_the_oldest_rows(maker: &dyn Maker) {
    let tables = tables(maker);
    for native in [false, true] {
        let table = if native { &tables.native } else { &tables.spec };
        tables
            .store
            .write(|tx| {
                for id in 1..=10_i64 {
                    tx.put(table, &event(id, at(2_000 - id, 0), "k", None))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
        let oldest = Query::table(table)
            .columns(&["id"])
            .order(Order::asc("at"))
            .limit(3);
        let removed = tables
            .store
            .write(|tx| tx.delete_where(table, &Filter::in_query("id", oldest.clone())))
            .unwrap();
        assert_eq!(removed, 3);
        let left: Vec<i64> = ints(&tables, &Query::table(table));
        assert_eq!(left, [1, 2, 3, 4, 5, 6, 7], "native {native}");
    }
}

/// A job claim reads what is busy, every pair once, under its hold.
pub fn a_claim_reads_the_busy_pairs_once(maker: &dyn Maker) {
    let tables = tables(maker);
    tables
        .store
        .write(|tx| {
            for (id, kind, score) in [
                (1, "queued", 1),
                (2, "running", 1),
                (3, "queued", 1),
                (4, "done", 2),
                (5, "queued", 3),
            ] {
                tx.put(&tables.spec, &event(id, at(id, 0), kind, Some(score)))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let busy: Vec<(i64, String)> = tables
        .store
        .write(|tx| {
            tx.hold(&[&tables.spec])?;
            tx.select(
                &Query::table(&tables.spec)
                    .columns(&["score", "kind"])
                    .filter(Filter::in_list("kind", ["queued", "running"]))
                    .distinct(),
            )
        })
        .unwrap();
    assert_eq!(
        busy,
        [
            (1, "queued".to_owned()),
            (1, "running".to_owned()),
            (3, "queued".to_owned())
        ]
    );
}

/// The statement a keyset page of `table` sends, as the store renders it, with literals for its
/// parameters.
fn keyset_page(database: &coqui_db::Database, table: &str, native: bool) -> String {
    let at = match (native, database.dialect()) {
        (true, coqui_db::Dialect::Postgres) => "'2023-11-14 22:13:20+00'::timestamptz".to_owned(),
        (true, _) => "1700000000000000".to_owned(),
        (false, _) => "1700000000, 0".to_owned(),
    };
    let columns = if native {
        "\"at\""
    } else {
        "\"at\", \"at_nsec\""
    };
    format!(
        "SELECT \"id\" FROM \"{table}\" WHERE ({columns}, \"id\") > ({at}, 5) ORDER BY {}, \"id\" \
         ASC LIMIT 10",
        columns
            .split(", ")
            .map(|column| format!("{column} ASC"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

pub fn a_keyset_cursor_over_an_indexed_order_uses_the_index(maker: &dyn Maker) {
    let tables = tables(maker);
    tied(&tables, false);
    tied(&tables, true);
    let database = maker.database().unwrap();
    for (table, native) in [("events", false), ("stamped", true)] {
        let query = keyset_page(&database, table, native);
        let shown = plan(&database, &query);
        match database.dialect() {
            coqui_db::Dialect::Postgres => assert!(
                shown.contains(&format!(
                    "Index Cond: (ROW({}",
                    if native { "at" } else { "at, at_nsec" }
                )),
                "{query}\n{shown}"
            ),
            _ => assert!(
                shown.contains("SEARCH") && shown.contains("INDEX"),
                "{query}\n{shown}"
            ),
        }
        println!("{query}\n{shown}");
        // A descending order of columns that may not be empty is read from the same index.
        let back = format!(
            "SELECT \"id\" FROM \"{table}\" WHERE 1 = 1 ORDER BY {} \"id\" DESC LIMIT 10",
            if native {
                "\"at\" DESC,"
            } else {
                "\"at\" DESC, \"at_nsec\" DESC,"
            }
        );
        let shown = plan(&database, &back);
        match database.dialect() {
            coqui_db::Dialect::Postgres => {
                assert!(shown.contains("Scan Backward using"), "{back}\n{shown}");
            }
            _ => assert!(
                shown.contains("INDEX") && !shown.contains("TEMP B-TREE"),
                "{back}\n{shown}"
            ),
        }
        println!("{back}\n{shown}");
    }
}
