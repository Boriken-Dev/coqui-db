//! Indexes and unique constraints naming the revision: declared, made at open, by a step, at
//! adoption and by a copy, and used by a page ordered by revision past a cursor.

use coqui_db::records::Query;

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Mail {
    pub id: i64,
    pub addressee: String,
    pub kind: String,
}

/// Mail keyed by id, with the indexes a feed by revision reads: for one addressee, and for all.
fn mail_table(name: &str) -> Table<Mail> {
    Table::new::<Mail>(name)
        .key(&["id"])
        .index(&["addressee", REVISION, "id"])
        .index(&[REVISION, "id"])
}

fn mail(id: i64, addressee: &str, kind: &str) -> Mail {
    Mail {
        id,
        addressee: addressee.to_owned(),
        kind: kind.to_owned(),
    }
}

/// Thirty letters to three addressees, four to a transaction, so revisions are shared.
fn post(store: &Store, table: &Table<Mail>) {
    for batch in 0..8_i64 {
        store
            .write(|tx| {
                for id in (batch * 4 + 1)..=(batch * 4 + 4).min(30) {
                    let to = ["a", "b", "c"][usize::try_from(id % 3).unwrap()];
                    tx.put(table, &mail(id, to, "note"))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
    }
}

/// The statements a revision feed sends for a page, as the store renders them, with literals
/// for their parameters: for one addressee, and for every row.
fn feed_pages(table: &str) -> [String; 2] {
    let order = "ORDER BY \"coqui_db_revision\" ASC, \"id\" ASC LIMIT 10";
    [
        format!(
            "SELECT \"id\" FROM \"{table}\" WHERE (\"addressee\" = 'a' AND (\"coqui_db_revision\", \
             \"id\") > (3, 5)) {order}"
        ),
        format!(
            "SELECT \"id\" FROM \"{table}\" WHERE (\"coqui_db_revision\", \"id\") > (3, 5) {order}"
        ),
    ]
}

/// Whether the plan of `query` reads an index for its condition and order, with no sort. On a
/// connection of its own: SQLite caches the EXPLAIN statement itself, and an EXPLAIN prepared
/// before a schema change keeps showing the old plan (the statements it describes are prepared
/// again).
fn served(maker: &dyn Maker, query: &str) -> String {
    let database = maker.database().unwrap();
    let shown = plan(&database, query);
    match database.dialect() {
        coqui_db::Dialect::Postgres => assert!(
            shown.contains("Index Cond")
                && shown.contains("ROW(coqui_db_revision, id) >")
                && !shown.contains("Sort"),
            "{query}\n{shown}"
        ),
        _ => assert!(
            shown.contains("SEARCH") && shown.contains("INDEX") && !shown.contains("TEMP B-TREE"),
            "{query}\n{shown}"
        ),
    }
    shown
}

pub fn an_index_on_the_revision_serves_a_page_past_a_cursor(maker: &dyn Maker) {
    let table = mail_table("mail");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    post(&store, &table);
    let order = Order::asc(REVISION);
    let read = |after: Option<&Stored<Mail>>| -> Vec<Stored<Mail>> {
        let mut filter = Filter::eq("addressee", "a");
        if let Some(last) = after {
            filter = filter.and(Filter::past(
                &order,
                &[Value::Int(last.revision), Value::Int(last.row.id)],
            ));
        }
        let query = Query::table(&table)
            .filter(filter)
            .order(order.clone())
            .limit(3);
        store.read(|tx| tx.rows(&table, &query)).unwrap()
    };
    // Pages that end inside a revision lose no row and repeat none.
    let mut seen = Vec::new();
    let mut last: Option<Stored<Mail>> = None;
    loop {
        let page = read(last.as_ref());
        let Some(end) = page.last().cloned() else {
            break;
        };
        seen.extend(page.iter().map(|row| (row.revision, row.row.id)));
        assert!(seen.len() <= 10, "a row came twice");
        last = Some(end);
    }
    let whole: Vec<(i64, i64)> = store
        .read(|tx| {
            tx.rows(
                &table,
                &Query::table(&table)
                    .filter(Filter::eq("addressee", "a"))
                    .order(order.clone()),
            )
        })
        .unwrap()
        .into_iter()
        .map(|row| (row.revision, row.row.id))
        .collect();
    assert_eq!(whole.len(), 10);
    assert_eq!(seen, whole);
    for page in feed_pages("mail") {
        println!("{page}\n{}", served(maker, &page));
    }
    // The control: without the indexes, the same pages sort what they read.
    let bare = Table::new::<Mail>("bare_mail").key(&["id"]);
    let store = maker.store(&named("bare", 1, &[&bare])).unwrap();
    post(&store, &bare);
    drop(store);
    let database = maker.database().unwrap();
    for page in feed_pages("bare_mail") {
        let shown = plan(&database, &page);
        println!("{page}\n{shown}");
        assert!(
            shown.contains("Sort") || shown.contains("TEMP B-TREE"),
            "{page}\n{shown}"
        );
    }
}

pub fn an_index_on_the_revision_is_made_by_a_step_adoption_and_a_copy(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let text_type = bytewise_text(&database);
    database
        .write(|tx| {
            for name in ["kept_mail", "stepped_mail"] {
                tx.batch(&format!(
                    "CREATE TABLE {name} (\"id\" BIGINT PRIMARY KEY, \"addressee\" {text_type} NOT \
                     NULL, \"kind\" {text_type} NOT NULL)"
                ))?;
                tx.execute(
                    &format!(
                        "INSERT INTO {name} (\"id\", \"addressee\", \"kind\") VALUES (1, 'a', 'note')"
                    ),
                    &[],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    // Adopted at version 1: the store adds the revision and the index on it; at version 2 a
    // step adds another index naming it.
    let kept = mail_table("kept_mail");
    let stepped = Table::new::<Mail>("stepped_mail")
        .key(&["id"])
        .index(&[REVISION, "id"]);
    let adopted = RecordSchema::builder("adopted", 2)
        .table(&kept)
        .table(&stepped)
        .existing(1, &["kept_mail", "stepped_mail"])
        .step(2, Step::add_index("stepped_mail", &[REVISION, "id"]))
        .build()
        .unwrap();
    let store = maker.store(&adopted).expect("the database is adopted");
    let rows = store
        .read(|tx| tx.find(&kept, &Filter::all(), &Order::asc(REVISION), 9))
        .unwrap();
    assert_eq!(rows.len(), 1);
    drop(store);
    for page in feed_pages("kept_mail") {
        served(maker, &page);
    }
    served(maker, &feed_pages("stepped_mail")[1]);

    // A step adds one to a table the store made without it.
    let plain = Table::new::<Mail>("plain_mail").key(&["id"]);
    let store = maker.store(&named("plain", 1, &[&plain])).unwrap();
    post(&store, &plain);
    drop(store);
    let indexed = Table::new::<Mail>("plain_mail")
        .key(&["id"])
        .index(&[REVISION, "id"]);
    let stepped_on = RecordSchema::builder("plain", 2)
        .table(&indexed)
        .step(2, Step::add_index("plain_mail", &[REVISION, "id"]))
        .build()
        .unwrap();
    maker.store(&stepped_on).expect("the step runs");
    served(maker, &feed_pages("plain_mail")[1]);

    // A copy carries the index into the new table.
    let letters = mail_table("letters");
    let store = maker.store(&named("letters", 1, &[&letters])).unwrap();
    post(&store, &letters);
    drop(store);
    let copied = RecordSchema::builder("letters", 2)
        .table(&mail_table("letters_kept"))
        .step(2, Step::copy(&letters, "letters_kept", Ok))
        .build()
        .unwrap();
    maker.store(&copied).expect("the copy runs");
    for page in feed_pages("letters_kept") {
        served(maker, &page);
    }
    // A copy into a table that does not declare it drops it with the old table, which declared
    // it.
    let store = maker
        .store(&named("parcels", 1, &[&mail_table("parcels")]))
        .unwrap();
    drop(store);
    let bare = Table::new::<Mail>("parcels_kept").key(&["id"]);
    let dropped = RecordSchema::builder("parcels", 2)
        .table(&bare)
        .step(2, Step::copy(&mail_table("parcels"), "parcels_kept", Ok))
        .build()
        .unwrap();
    maker
        .store(&dropped)
        .expect("the indexes the old table declared go with it");
    let database = maker.database().unwrap();
    let left: Vec<String> = database
        .read_one(
            match database.dialect() {
                coqui_db::Dialect::Postgres => {
                    "SELECT indexname::text FROM pg_catalog.pg_indexes \
                     WHERE schemaname = current_schema() \
                     AND tablename IN ('parcels', 'parcels_kept') \
                     AND indexname <> 'parcels_kept_pkey'"
                }
                _ => {
                    "SELECT name FROM sqlite_master WHERE type = 'index' \
                     AND tbl_name IN ('parcels', 'parcels_kept') \
                     AND name NOT LIKE 'sqlite_autoindex_%'"
                }
            },
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect();
    assert!(left.is_empty(), "no index is left behind: {left:?}");
}

pub fn a_unique_and_a_partial_index_may_name_the_revision(maker: &dyn Maker) {
    let table = Table::new::<Mail>("urgent_mail")
        .key(&["id"])
        .unique("urgent_mail_kind_revision", &["kind", REVISION])
        .index_where(&[REVISION, "id"], &Filter::eq("kind", "urgent"));
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    // One urgent letter a revision: a second in the same transaction breaks the unique.
    let clash = store
        .write(|tx| {
            tx.put(&table, &mail(1, "a", "urgent"))?;
            tx.put(&table, &mail(2, "b", "urgent"))
        })
        .unwrap_err();
    assert_eq!(clash.kind(), ErrorKind::Conflict, "{clash}");
    assert_eq!(
        clash.constraint(),
        Some("urgent_mail_kind_revision"),
        "{clash}"
    );
    for id in 1..=12 {
        store
            .write(|tx| {
                tx.put(
                    &table,
                    &mail(id, "a", if id % 2 == 0 { "urgent" } else { "note" }),
                )
            })
            .unwrap();
    }
    let urgent = store
        .read(|tx| tx.count(&table, &Filter::eq("kind", "urgent")))
        .unwrap();
    assert_eq!(urgent, 6);
    let page = "SELECT \"id\" FROM \"urgent_mail\" WHERE (\"kind\" = 'urgent' AND \
                (\"coqui_db_revision\", \"id\") > (3, 5)) ORDER BY \"coqui_db_revision\" ASC, \
                \"id\" ASC LIMIT 10";
    served(maker, page);
}
