//! What guatiao's version decides about stored bytes: the wire bytes of values, the derived schema
//! documents, the columns and statements made from them, the digest a store keeps, and rows
//! written by an earlier build still read back as the record that was written.
//!
//! The expected texts were taken from a build before the pin moved. The digest covers this crate's
//! own statements too, so it changes with those as well; a change of any text is a change of what a
//! database holds or what an open compares.

#![cfg(all(feature = "records", feature = "sqlite"))]

use std::collections::BTreeMap;

use coqui_db::records::{RecordSchema, Store, Table};
use coqui_db::{Location, Settings, Value};
use guatiao::value::wire;
use guatiao::{Bytes, FromValue, Schema, Timestamp, ToValue};

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Inner {
    name: String,
    weights: Vec<f64>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
#[map(tag = "kind")]
enum Shape {
    Dot,
    Line { length: i64 },
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Wide {
    key: String,
    big: i64,
    small: i64,
    real: f64,
    negative_zero: f64,
    tiny: f64,
    huge: f64,
    text: String,
    bytes: Bytes,
    flag: bool,
    at: Timestamp,
    before: Timestamp,
    maybe: Option<Vec<i64>>,
    inner: Inner,
    shape: Shape,
    scores: BTreeMap<String, i64>,
    tags: Vec<String>,
    any: guatiao::Value,
}

fn wide() -> Wide {
    Wide {
        key: "wide".to_owned(),
        big: i64::MAX,
        small: i64::MIN,
        real: 0.1,
        negative_zero: -0.0,
        tiny: 5e-324,
        huge: 1.7976931348623157e308,
        text: "caf\u{e9} \u{1f980} 'quoted' \"double\" \\ \0 end".to_owned(),
        bytes: Bytes(vec![0, 1, 127, 128, 254, 255]),
        flag: true,
        at: Timestamp::from_unix(1_800_000_000, 123_456_789).expect("an instant"),
        before: Timestamp::from_unix(-2, 500_000_000).expect("an instant"),
        maybe: Some(vec![]),
        inner: Inner {
            name: "inner".to_owned(),
            weights: vec![0.5, -2.25, 1e21],
        },
        shape: Shape::Line { length: -9 },
        scores: BTreeMap::from([("y".to_owned(), -2), ("x".to_owned(), 1)]),
        tags: vec!["a".to_owned(), "b'c".to_owned(), String::new()],
        any: tree(),
    }
}

/// A guatiao value of every node kind in one tree.
fn tree() -> guatiao::Value {
    let mut map = guatiao::Map::new();
    map.set("null", guatiao::Value::null());
    map.set("absent", guatiao::Value::absent());
    map.set("int", guatiao::Value::from(-7i64));
    map.set("text", guatiao::Value::from("text"));
    map.set("list", {
        let mut list = guatiao::List::new();
        list.push(guatiao::Value::from(true));
        list.push(1.5f64.to_value().unwrap());
        guatiao::Value::from(list)
    });
    guatiao::Value::from(map)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex"))
        .collect()
}

/// FNV-1a over the bytes, with their length: a stand-in for a long document.
fn fingerprint(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}/{}", bytes.len())
}

fn wire_of(value: &guatiao::Value) -> Vec<u8> {
    wire::to_bytes(value).expect("a value encodes")
}

/// One cell as text: the type's letter and the value.
fn cell(value: &Value) -> String {
    match value {
        Value::Null => "n".to_owned(),
        Value::Int(i) => format!("i:{i}"),
        Value::Real(r) => format!("r:{r:?}"),
        Value::Text(t) => format!("t:{}", hex(t.as_bytes())),
        Value::Bytes(b) => format!("b:{}", hex(b)),
    }
}

fn uncell(text: &str) -> Value {
    match text.split_once(':') {
        None => Value::Null,
        Some(("i", n)) => Value::Int(n.parse().expect("an integer")),
        Some(("r", n)) => Value::Real(n.parse().expect("a real")),
        Some(("t", h)) => Value::Text(String::from_utf8(unhex(h)).expect("text")),
        Some(("b", h)) => Value::Bytes(unhex(h)),
        Some(other) => panic!("a cell of {other:?}"),
    }
}

/// Everything a build decides, as `name = text` lines.
fn observed() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |name: &str, text: String| out.push((name.to_owned(), text));

    // The wire bytes of plain values.
    for (name, value) in [
        ("null", guatiao::Value::null()),
        ("absent", guatiao::Value::absent()),
        ("true", guatiao::Value::from(true)),
        ("int", guatiao::Value::from(i64::MIN)),
        ("real", 0.1f64.to_value().unwrap()),
        ("negative zero", (-0.0f64).to_value().unwrap()),
        ("text", guatiao::Value::from("caf\u{e9}")),
        ("tree", tree()),
    ] {
        add(&format!("wire {name}"), hex(&wire_of(&value)));
    }
    // The record, whole and by field, as the store writes them.
    let record = wide().to_value().expect("a record is a value");
    add("wire record", hex(&wire_of(&record)));
    let w = wide();
    for (field, part) in [
        ("inner", w.inner.to_value()),
        ("shape", w.shape.to_value()),
        ("scores", w.scores.to_value()),
        ("tags", w.tags.to_value()),
        ("maybe", w.maybe.to_value()),
        ("any", w.any.to_value()),
    ] {
        add(
            &format!("wire field {field}"),
            hex(&wire_of(&part.expect("a field is a value"))),
        );
    }
    // The derived schema documents the columns are made from.
    add(
        "schema Wide",
        fingerprint(&wire_of(&Wide::schema().expect("a schema"))),
    );
    add(
        "schema Settings",
        fingerprint(&wire_of(&Settings::schema().expect("a schema"))),
    );
    add(
        "settings default",
        hex(&wire_of(
            &Settings::default()
                .to_value()
                .expect("settings are a value"),
        )),
    );

    // A store: the statements, the digest, the cells.
    let directory = tempfile::tempdir().expect("a directory");
    let location = Location::parse(&format!(
        "sqlite:{}",
        directory.path().join("pin.db").display()
    ))
    .expect("a location");
    let table = Table::new::<Wide>("wide").key(&["key"]);
    let schema = RecordSchema::builder("pin", 1)
        .table(&table)
        .build()
        .expect("a schema");
    let store = Store::open(location, &schema, Settings::default()).expect("a store");
    store.write(|tx| tx.insert(&table, &wide())).expect("a row");
    let database = store.database().expect("a database");
    let statements = database
        .read_one(
            "SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name",
            &[],
        )
        .expect("statements");
    for row in statements {
        add(
            &format!("sql {}", row.text(0).unwrap()),
            row.text(1).unwrap(),
        );
    }
    let digest = database
        .read_one("SELECT version, digest FROM coqui_db_schema", &[])
        .expect("a digest");
    add(
        "digest",
        format!(
            "{} {}",
            digest[0].int(0).unwrap(),
            digest[0].text(1).unwrap()
        ),
    );
    let answer = database
        .read_statement("SELECT * FROM wide", &[])
        .expect("a row");
    add("columns", answer.columns.join(","));
    for (name, value) in answer
        .columns
        .iter()
        .zip(answer.rows[0].clone().into_values())
    {
        add(&format!("cell {name}"), cell(&value));
    }
    out
}

fn expected() -> Vec<(String, String)> {
    EXPECTED
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect()
}

#[test]
fn what_guatiao_decides_about_stored_bytes_is_what_the_earlier_pin_wrote() {
    let seen = observed();
    if seen != expected() {
        let mut source = String::from("const EXPECTED: &[(&str, &str)] = &[\n");
        for (name, text) in &seen {
            source.push_str(&format!("    ({name:?}, {text:?}),\n"));
        }
        source.push_str("];\n");
        // Each line that differs, then the whole table to paste.
        for (name, text) in &seen {
            if expected().iter().find(|(n, _)| n == name).map(|(_, t)| t) != Some(text) {
                eprintln!("DIFFERS {name}");
            }
        }
        panic!("stored bytes differ from the earlier pin's:\n{source}");
    }
}

#[test]
fn rows_the_earlier_pin_wrote_read_back_as_the_record() {
    // Put the earlier build's cells into a fresh database by SQL, and read them through the store.
    let columns = EXPECTED
        .iter()
        .find(|(name, _)| *name == "columns")
        .expect("columns")
        .1
        .split(',')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let cells: Vec<Value> = columns
        .iter()
        .map(|column| {
            let text = EXPECTED
                .iter()
                .find(|(name, _)| *name == format!("cell {column}"))
                .expect("a cell")
                .1;
            uncell(text)
        })
        .collect();
    let directory = tempfile::tempdir().expect("a directory");
    let location = Location::parse(&format!(
        "sqlite:{}",
        directory.path().join("old.db").display()
    ))
    .expect("a location");
    let table = Table::new::<Wide>("wide").key(&["key"]);
    let schema = RecordSchema::builder("pin", 1)
        .table(&table)
        .build()
        .expect("a schema");
    let store = Store::open(location, &schema, Settings::default()).expect("a store");
    let names = columns
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let marks = (1..=columns.len())
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ");
    store
        .database()
        .expect("a database")
        .write(|tx| {
            tx.execute(
                &format!("INSERT INTO wide ({names}) VALUES ({marks})"),
                &cells,
            )
        })
        .expect("the earlier build's row goes in");
    let got = store
        .read(|tx| tx.get(&table, &[Value::from("wide")]))
        .expect("a read")
        .expect("the row");
    assert_eq!(got.row, wide());
}

const EXPECTED: &[(&str, &str)] = &[
    ("wire null", "01"),
    ("wire absent", "00"),
    ("wire true", "0201"),
    ("wire int", "03142d39323233333732303336383534373735383038"),
    ("wire real", "0303302e31"),
    ("wire negative zero", "03022d30"),
    ("wire text", "0405636166c3a9"),
    (
        "wire tree",
        "0705046e756c6c0106616273656e740003696e7403022d370474657874040474657874046c697374060202010303312e35",
    ),
    (
        "wire record",
        "0712036b65790404776964650362696703133932323333373230333638353437373538303705736d616c6c03142d39323233333732303336383534373735383038047265616c0303302e310d6e656761746976655f7a65726f03022d300474696e7903c602302e303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303035046875676503b50231373937363933313334383632333135373030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303030303004746578740424636166c3a920f09fa680202771756f746564272022646f75626c6522205c200020656e64056279746573050600017f80feff04666c61670201026174041e323032372d30312d31355430383a30303a30302e3132333435363738395a066265666f72650416313936392d31322d33315432333a35393a35382e355a056d61796265060005696e6e65720702046e616d650405696e6e6572077765696768747306030303302e3503052d322e32350316313030303030303030303030303030303030303030300573686170650702046b696e6404044c696e65066c656e67746803022d390673636f72657307020178030131017903022d32047461677306030401610403622763040003616e790705046e756c6c0106616273656e740003696e7403022d370474657874040474657874046c697374060202010303312e35",
    ),
    (
        "wire field inner",
        "0702046e616d650405696e6e6572077765696768747306030303302e3503052d322e3235031631303030303030303030303030303030303030303030",
    ),
    (
        "wire field shape",
        "0702046b696e6404044c696e65066c656e67746803022d39",
    ),
    ("wire field scores", "07020178030131017903022d32"),
    ("wire field tags", "060304016104036227630400"),
    ("wire field maybe", "0600"),
    (
        "wire field any",
        "0705046e756c6c0106616273656e740003696e7403022d370474657874040474657874046c697374060202010303312e35",
    ),
    ("schema Wide", "770153f85bb7d831/1340"),
    ("schema Settings", "4322f2f4c6b11276/5697"),
    (
        "settings default",
        "070f1173746174656d656e745f74696d656f75740602030231350301300c6c6f636b5f74696d656f75740602030231350301301b69646c655f696e5f7472616e73616374696f6e5f74696d656f75740602030231350301300f636f6e6e6563745f74696d656f75740602030231300301300f6b656570616c697665735f69646c65060203023130030130136b656570616c697665735f696e74657276616c0602030131030130107463705f757365725f74696d656f75740602030231350301300c627573795f74696d656f757406020302333003013009706f6f6c5f73697a650301310c6c697374656e5f726574727906020301310301300c6c697374656e5f71756575650304313032341073657373696f6e5f73657474696e677307000e73716c6974655f707261676d6173070009726561645f6f6e6c7902000a6f776e65725f6f6e6c790201",
    ),
    (
        "sql coqui_db_revisions",
        "CREATE TABLE coqui_db_revisions (tbl TEXT PRIMARY KEY, owner TEXT NOT NULL, revision INTEGER NOT NULL, version INTEGER NOT NULL)",
    ),
    (
        "sql coqui_db_schema",
        "CREATE TABLE coqui_db_schema (name TEXT PRIMARY KEY, version INTEGER NOT NULL, digest TEXT)",
    ),
    (
        "sql wide",
        "CREATE TABLE \"wide\" (\"key\" TEXT NOT NULL, \"big\" INTEGER NOT NULL, \"small\" INTEGER NOT NULL, \"real\" REAL NOT NULL, \"negative_zero\" REAL NOT NULL, \"tiny\" REAL NOT NULL, \"huge\" REAL NOT NULL, \"text\" TEXT NOT NULL, \"bytes\" BLOB NOT NULL, \"flag\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \"at_nsec\" INTEGER NOT NULL CHECK (\"at_nsec\" >= 0 AND \"at_nsec\" < 1000000000), \"before\" INTEGER NOT NULL, \"before_nsec\" INTEGER NOT NULL CHECK (\"before_nsec\" >= 0 AND \"before_nsec\" < 1000000000), \"maybe\" BLOB, \"inner\" BLOB NOT NULL, \"shape\" BLOB NOT NULL, \"scores\" BLOB NOT NULL, \"tags\" BLOB NOT NULL, \"any\" BLOB NOT NULL, \"coqui_db_revision\" INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (\"key\")) STRICT",
    ),
    ("digest", "1 06ea45dd615e0b95edb0dcdc9e56f5a0"),
    (
        "columns",
        "key,big,small,real,negative_zero,tiny,huge,text,bytes,flag,at,at_nsec,before,before_nsec,maybe,inner,shape,scores,tags,any,coqui_db_revision",
    ),
    ("cell key", "t:77696465"),
    ("cell big", "i:9223372036854775807"),
    ("cell small", "i:-9223372036854775808"),
    ("cell real", "r:0.1"),
    ("cell negative_zero", "r:0.0"),
    ("cell tiny", "r:5e-324"),
    ("cell huge", "r:1.7976931348623157e308"),
    (
        "cell text",
        "t:636166c3a920f09fa680202771756f746564272022646f75626c6522205c200020656e64",
    ),
    ("cell bytes", "b:00017f80feff"),
    ("cell flag", "i:1"),
    ("cell at", "i:1800000000"),
    ("cell at_nsec", "i:123456789"),
    ("cell before", "i:-2"),
    ("cell before_nsec", "i:500000000"),
    ("cell maybe", "b:0600"),
    (
        "cell inner",
        "b:0702046e616d650405696e6e6572077765696768747306030303302e3503052d322e3235031631303030303030303030303030303030303030303030",
    ),
    (
        "cell shape",
        "b:0702046b696e6404044c696e65066c656e67746803022d39",
    ),
    ("cell scores", "b:07020178030131017903022d32"),
    ("cell tags", "b:060304016104036227630400"),
    (
        "cell any",
        "b:0705046e756c6c0106616273656e740003696e7403022d370474657874040474657874046c697374060202010303312e35",
    ),
    ("cell coqui_db_revision", "i:1"),
];
