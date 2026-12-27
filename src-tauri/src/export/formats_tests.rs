use super::parse::{parse_csv, parse_json};
use super::xlsx::{
    chart_first_zip, read_xlsx, second_sheet_fixture, workbook_initializations,
    workbook_test_lock, write_typed, write_xlsx, TypedCell,
};

#[test]
fn csv_preserves_nulls_quoted_empties_and_embedded_delimiters() {
    let csv = "\u{feff}id;note;tag\r\n1;\"\";\r\n2;\"first;\nsecond \"\"row\"\"\";x\r\n;;\r\n3";
    let data = parse_csv(csv, ';').unwrap();
    assert_eq!(data.columns, ["id", "note", "tag"]);
    assert_eq!(data.rows, [
        vec![Some("1".into()), Some(String::new()), None],
        vec![Some("2".into()), Some("first;\nsecond \"row\"".into()), Some("x".into())],
        vec![Some("3".into()), None, None],
    ]);
    assert!(parse_csv("id, id\n1,2", ',').is_err());
    assert!(parse_csv("\n1,2", ',').is_err());
}

#[test]
fn csv_column_count_follows_the_header() {
    let data = parse_csv("a,b\n1,2,extra\n3\n\"\",", ',').unwrap();
    assert_eq!(data.rows, [
        vec![Some("1".into()), Some("2".into())],
        vec![Some("3".into()), None],
        vec![Some(String::new()), None],
    ]);
}

#[test]
fn json_handles_late_columns_sparse_rows_and_nulls() {
    let data = parse_json(r#"[{"id":1},{"active":false,"id":2},{"note":null},{}]"#).unwrap();
    assert_eq!(data.columns, ["id", "active", "note"]);
    assert_eq!(data.rows, [
        vec![Some("1".into()), None, None],
        vec![Some("2".into()), Some("false".into()), None],
        vec![None, None, None],
        vec![None, None, None],
    ]);
    assert!(parse_json("[]").unwrap().columns.is_empty());
    assert!(parse_json("[null]").is_err());
    assert!(parse_json(r#"[{"nested":{}}]"#).is_err());
}

#[test]
fn xlsx_codec_covers_header_first_sheet_nulls_chart_and_corrupt_zip() {
    let _guard = workbook_test_lock();
    let bytes = write_xlsx(&["name".to_owned(), "note".to_owned()], &[vec![Some("甲".to_owned()), None], vec![Some(String::new()), Some(String::new())]]).unwrap();
    let table = read_xlsx(&bytes).unwrap();
    assert_eq!(table.columns, vec!["name".to_owned(), "note".to_owned()]);
    assert_eq!(table.rows, vec![vec![Some("甲".to_owned()), None]]);
    assert!(!String::from_utf8_lossy(&bytes).contains("只在第二张表"));

    let both = second_sheet_fixture().unwrap();
    let first = read_xlsx(&both).unwrap();
    assert_eq!(first.rows, vec![vec![Some("甲".to_owned())]]);
    assert!(!format!("{first:?}").contains("只在第二张表"));

    let typed = write_typed(
        &[
            TypedCell::Text("name".into()),
            TypedCell::Text("count".into()),
            TypedCell::Text("flag".into()),
            TypedCell::Text("blank".into()),
            TypedCell::Text("total".into()),
        ],
        &[vec![
            TypedCell::Text("甲".into()),
            TypedCell::Number(1.5),
            TypedCell::Bool(true),
            TypedCell::Empty,
            TypedCell::Formula { expr: "=1+2".into(), cached: Some(3.0) },
        ]],
    )
    .unwrap();
    let typed = read_xlsx(&typed).unwrap();
    assert_eq!(
        typed.columns,
        vec!["name".to_owned(), "count".to_owned(), "flag".to_owned(), "blank".to_owned(), "total".to_owned()]
    );
    assert_eq!(typed.rows[0][0].as_deref(), Some("甲"));
    assert_eq!(typed.rows[0][1].as_deref(), Some("1.5"));
    assert_eq!(typed.rows[0][2].as_deref(), Some("true"));
    assert_eq!(typed.rows[0][3], None);
    assert_eq!(typed.rows[0][4].as_deref(), Some("3"));
    assert_ne!(typed.rows[0][4].as_deref(), Some("=1+2"));

    let before = workbook_initializations();
    let chart = read_xlsx(&chart_first_zip()).unwrap_err();
    assert!(chart.contains("不是表"), "{chart}");
    assert!(!chart.contains("只在第二张表"), "{chart}");
    assert_eq!(workbook_initializations(), before);
    let corrupt = read_xlsx(b"PK\x03\x04broken").unwrap_err();
    assert!(corrupt.contains("损坏"), "{corrupt}");
    assert!(read_xlsx(b"").unwrap_err().contains("空"));
    assert!(read_xlsx(b"hello").unwrap_err().contains("不是表"));
    assert!(read_xlsx(&write_xlsx(&["email".into(), "email".into()], &[]).unwrap()).unwrap_err().contains("重复"));
}
