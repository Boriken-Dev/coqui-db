//! Values and rows: what crosses the API, and what a wrong read says.

use coqui_sql::{ErrorKind, Row, Value};

#[test]
fn every_from_impl_makes_the_value_it_names() {
    assert_eq!(Value::from("a"), Value::Text("a".to_owned()));
    assert_eq!(Value::from(String::from("b")), Value::Text("b".to_owned()));
    assert_eq!(Value::from(&String::from("c")), Value::Text("c".to_owned()));
    assert_eq!(Value::from(7_i64), Value::Int(7));
    assert_eq!(Value::from(7_i32), Value::Int(7));
    assert_eq!(Value::from(7_u32), Value::Int(7));
    assert_eq!(Value::from(7_usize), Value::Int(7));
    assert_eq!(Value::from(1.5_f64), Value::Real(1.5));
    assert_eq!(Value::from(true), Value::Int(1));
    assert_eq!(Value::from(false), Value::Int(0));
    assert_eq!(Value::from(&[1_u8, 2][..]), Value::Bytes(vec![1, 2]));
    assert_eq!(Value::from(Some(3_i64)), Value::Int(3));
    assert_eq!(Value::from(None::<i64>), Value::Null);
}

#[test]
fn a_usize_past_i64_saturates_instead_of_wrapping() {
    assert_eq!(Value::from(usize::MAX), Value::Int(i64::MAX));
}

fn row() -> Row {
    Row::new(vec![
        Value::Text("t".to_owned()),
        Value::Int(5),
        Value::Real(2.5),
        Value::Bytes(vec![9]),
        Value::Null,
    ])
}

#[test]
fn each_accessor_reads_the_column_it_is_for() {
    let row = row();
    assert_eq!(row.len(), 5);
    assert!(!row.is_empty());
    assert_eq!(row.get(1), Some(&Value::Int(5)));
    assert_eq!(row.get(9), None);
    assert_eq!(row.text(0).unwrap(), "t");
    assert_eq!(row.opt_text(0).unwrap().as_deref(), Some("t"));
    assert_eq!(row.int(1).unwrap(), 5);
    assert_eq!(row.opt_int(1).unwrap(), Some(5));
    assert_eq!(row.real(2).unwrap(), 2.5);
    assert_eq!(row.opt_real(2).unwrap(), Some(2.5));
    assert_eq!(row.bytes(3).unwrap(), vec![9]);
    assert_eq!(row.opt_bytes(3).unwrap(), Some(vec![9]));
    assert_eq!(row.into_values().len(), 5);
}

#[test]
fn a_null_reads_as_none_and_is_refused_by_the_plain_accessors() {
    let row = row();
    assert_eq!(row.opt_text(4).unwrap(), None);
    assert_eq!(row.opt_int(4).unwrap(), None);
    assert_eq!(row.opt_real(4).unwrap(), None);
    assert_eq!(row.opt_bytes(4).unwrap(), None);
    for failure in [
        row.text(4).unwrap_err(),
        row.int(4).unwrap_err(),
        row.real(4).unwrap_err(),
        row.bytes(4).unwrap_err(),
    ] {
        assert_eq!(failure.kind(), ErrorKind::InvalidData);
        assert!(failure.to_string().contains("NULL"), "{failure}");
    }
}

#[test]
fn a_wrong_type_or_a_missing_column_is_invalid_data_that_quotes_no_value() {
    let row = Row::new(vec![Value::Text("hunter2".to_owned())]);
    for failure in [
        row.int(0).unwrap_err(),
        row.opt_int(0).unwrap_err(),
        row.real(0).unwrap_err(),
        row.opt_real(0).unwrap_err(),
        row.bytes(0).unwrap_err(),
        row.opt_bytes(0).unwrap_err(),
        row.text(3).unwrap_err(),
        Row::new(vec![Value::Int(1)]).text(0).unwrap_err(),
        Row::new(vec![Value::Int(1)]).opt_text(0).unwrap_err(),
    ] {
        assert_eq!(failure.kind(), ErrorKind::InvalidData);
        assert!(!failure.to_string().contains("hunter2"), "{failure}");
    }
}
