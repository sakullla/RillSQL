//! SQL Server 的表网格读写：描述表结构、读一页、计数、逐条执行、外键与导出。
//! tiberius 句柄经互斥锁串行使用同一条连接。

use crate::adapters::grid::{db_err, other_database, ExportSink};
use crate::connections::model::Engine;
use crate::grid::{assemble_foreign_keys, Cell, Column, ForeignKey, TableSchema};

pub(in crate::adapters) async fn describe(client: &TdsHandle, database: &str, schema: &str, table: &str) -> Result<TableSchema, String> {
    if database.is_empty() {
        return Err("需要数据库名，没有另开连接。".to_owned());
    }
    ensure_sqlserver_database(client, database).await?;
    if schema.is_empty() {
        return Err("SQL Server 需要指定 schema（表所在的分组名），没有另开连接。".to_owned());
    }
    describe_sqlserver(client, schema, table).await
}

pub(in crate::adapters) async fn fetch_cells(client: &TdsHandle, sql: &str) -> Result<Vec<Vec<Cell>>, String> {
    let (_names, rows) = sqlserver_rows(client, sql).await?;
    Ok(rows)
}

pub(in crate::adapters) async fn fetch_count(client: &TdsHandle, sql: &str) -> Result<i64, String> {
    let (_names, rows) = sqlserver_rows(client, sql).await?;
    match rows.first().and_then(|row| row.first()) {
        Some(Cell::Text(text)) => text.parse::<i64>().map_err(|_| format!("计数无效 {text}")),
        _ => Err("没有计数".to_owned()),
    }
}

/// execute 走 sp_executesql，返回受影响行数；结果流在下一条语句前会被 tiberius 排空。
pub(in crate::adapters) async fn execute(client: &TdsHandle, sql: &str) -> Result<u64, String> {
    let mut client = client.lock().await;
    client.execute(sql, &[]).await.map(|done| done.total()).map_err(db_err)
}

pub(in crate::adapters) async fn foreign_keys(client: &TdsHandle, database: &str, schema_name: &str, table: &str) -> Result<Vec<ForeignKey>, String> {
    if database.is_empty() || table.is_empty() {
        return Ok(Vec::new());
    }
    ensure_sqlserver_database(client, database).await?;
    // 与查询补全同一条 sys 目录语句，避免网格和外键提示各写一套。
    let sql = foreign_key_sql(schema_name, table);
    let (_names, rows) = sqlserver_rows(client, &sql).await?;
    Ok(assemble_foreign_keys(&rows))
}

/// 导出：持有业务句柄锁期间逐行取、逐行写，不把整批行收进内存。
///
/// - 流中途出错按失败处理（`sink.fail`）：不调 `finish`，不会把不完整的文件改名成最终文件。
/// - 取消只停本地写入并丢流（`proceed()` 返回 false）；tiberius 没有客户端 Attention 通道，
///   残留数据由下一条语句发出前的 `flush_stream` 排空。
/// - 列名已知（表导出）时直接用；否则取结果集元数据，没有元数据时按第一行的列数兜底。
pub(in crate::adapters) async fn stream(client: &TdsHandle, sql: &str, known_names: Option<Vec<String>>, sink: &mut dyn ExportSink) {
    let mut locked = client.lock().await;
    let mut stream = match locked.simple_query(sql).await {
        Ok(stream) => stream,
        Err(err) => return sink.fail(&crate::error_text::chain(&err)),
    };
    let mut names = known_names;
    let mut started = false;
    {
        use futures::TryStreamExt;
        // QueryItem 不公开导出，经 as_metadata/into_row 取内容。
        loop {
            if started && !sink.proceed() {
                return;
            }
            let item = match stream.try_next().await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                // 中途出错不能当读完：否则不完整的文件会被 finish 改名成最终文件并报成功。
                Err(err) => return sink.fail(&crate::error_text::chain(&err)),
            };
            if let Some(meta) = item.as_metadata() {
                if names.is_none() {
                    names = Some(meta.columns().iter().map(|column| column.name().to_owned()).collect());
                }
                continue;
            }
            let Some(row) = item.into_row() else { continue };
            if names.is_none() {
                names = Some((0..row.len()).map(|index| format!("col{}", index + 1)).collect());
            }
            let names = names.as_deref().unwrap_or_default();
            if !started {
                if !sink.start(names) {
                    return;
                }
                started = true;
                if !sink.proceed() {
                    return;
                }
            }
            let cells = match tds_row_cells(&row, names.len()) {
                Ok(cells) => cells,
                Err(message) => return sink.fail(&message),
            };
            if !sink.row(&cells) {
                return;
            }
        }
    }
    drop(stream);
    drop(locked);
    // 没有行（空结果集或没有结果集的语句）也要建文件写表头，行为与之前一致。
    if !started && !sink.start(names.as_deref().unwrap_or_default()) {
        return;
    }
    sink.finish()
}

pub(crate) type TdsHandle = std::sync::Arc<tokio::sync::Mutex<crate::connections::drivers::TdsClient>>;

/// TDS 行到 Cell：与查询窗口共用同一个转换（`exec::tds_string_cell`），
/// decimal/numeric、uniqueidentifier、xml 与日期时间不再「查询窗口看得到、导出成 NULL」；
/// NULL 仍导出为 NULL，列下标越界按缺失处理（不触碰 tiberius 的越界 panic）。
fn tds_cell(row: &tiberius::Row, index: usize) -> Cell {
    match super::exec::tds_string_cell(row, index) {
        Some(text) => Cell::Text(text),
        None => Cell::Null,
    }
}

/// 按列数把一行读成 Cell。行的实际列数与列名数不一致时给出明确错误，
/// 由调用方按失败处理——不崩溃，也不写出表头与数据对不上的文件。
fn tds_row_cells(row: &tiberius::Row, width: usize) -> Result<Vec<Cell>, String> {
    if row.len() != width {
        return Err(crate::i18n::fill(
            &crate::i18n::text(crate::i18n::interface_locale(), "export.sink.columnCountMismatch"),
            &[("actual", &row.len().to_string()), ("width", &width.to_string())],
        ));
    }
    Ok((0..width).map(|index| tds_cell(row, index)).collect())
}

pub(crate) async fn sqlserver_rows(client: &TdsHandle, sql: &str) -> Result<(Vec<String>, Vec<Vec<Cell>>), String> {
    let mut locked = client.lock().await;
    let mut stream = locked.simple_query(sql).await.map_err(db_err)?;
    let mut names: Vec<String> = Vec::new();
    let mut rows = Vec::new();
    {
        use futures::TryStreamExt;
        // QueryItem 不公开导出，经 as_metadata/into_row 取内容。
        while let Some(item) = stream.try_next().await.map_err(|err| db_err(crate::error_text::chain(&err)))? {
            if let Some(meta) = item.as_metadata() {
                if names.is_empty() {
                    names = meta.columns().iter().map(|column| column.name().to_owned()).collect();
                }
                continue;
            }
            if let Some(row) = item.into_row() {
                if names.is_empty() {
                    names = (0..row.len()).map(|index| format!("col{}", index + 1)).collect();
                }
                // 列数不一致时给出明确错误而不是越界 panic（tiberius 的 try_get 在越界时会崩）。
                rows.push(tds_row_cells(&row, names.len())?);
            }
        }
    }
    Ok((names, rows))
}

async fn ensure_sqlserver_database(client: &TdsHandle, database: &str) -> Result<(), String> {
    let (_names, rows) = sqlserver_rows(client, "SELECT DB_NAME()").await?;
    let current = match rows.first().and_then(|row| row.first()) {
        Some(Cell::Text(text)) => text.clone(),
        _ => String::new(),
    };
    if current != database {
        return Err(other_database(&current, database));
    }
    Ok(())
}

async fn describe_sqlserver(client: &TdsHandle, schema: &str, table: &str) -> Result<TableSchema, String> {
    let kind_rows = sqlserver_rows(
        client,
        &format!(
            "SELECT CASE WHEN o.type = 'V' THEN 'VIEW' ELSE 'BASE TABLE' END FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE s.name = N'{}' AND o.name = N'{}' AND o.type IN ('U', 'V')",
            escape_tds_text(schema),
            escape_tds_text(table)
        ),
    )
    .await?;
    let kind_text = match kind_rows.1.first().and_then(|row| row.first()) {
        Some(Cell::Text(text)) => text.clone(),
        _ => return Err(format!("找不到表或视图 {schema}.{table}")),
    };
    let kind = if kind_text.eq_ignore_ascii_case("VIEW") { "view" } else { "table" };
    let column_rows = sqlserver_rows(
        client,
        &format!(
            "SELECT c.name, TYPE_NAME(c.user_type_id), c.is_nullable, c.is_identity, dc.definition, c.is_computed FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id WHERE s.name = N'{}' AND o.name = N'{}' ORDER BY c.column_id",
            escape_tds_text(schema),
            escape_tds_text(table)
        ),
    )
    .await?;
    let pk_rows = sqlserver_rows(
        client,
        &format!(
            "SELECT c.name FROM sys.index_columns ic JOIN sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id JOIN sys.objects o ON o.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE i.is_primary_key = 1 AND s.name = N'{}' AND o.name = N'{}' ORDER BY ic.key_ordinal",
            escape_tds_text(schema),
            escape_tds_text(table)
        ),
    )
    .await?;
    let unique_rows = sqlserver_rows(
        client,
        &format!(
            "SELECT i.name, i.is_unique, ic.key_ordinal, c.name FROM sys.indexes i JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id JOIN sys.objects o ON o.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE i.is_unique = 1 AND i.is_primary_key = 0 AND s.name = N'{}' AND o.name = N'{}' ORDER BY i.name, ic.key_ordinal",
            escape_tds_text(schema),
            escape_tds_text(table)
        ),
    )
    .await?;
    let pk: Vec<String> = pk_rows
        .1
        .iter()
        .filter_map(|row| match row.first() {
            Some(Cell::Text(text)) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let mut groups: Vec<(String, bool, Vec<String>)> = Vec::new();
    for row in &unique_rows.1 {
        let cells: Vec<&Cell> = row.iter().collect();
        let name = match cells.first().and_then(|cell| match cell {
            Cell::Text(text) => Some(text.as_str()),
            _ => None,
        }) {
            Some(name) => name.to_owned(),
            None => continue,
        };
        let unique = cells.get(1).map(|cell| matches!(cell, Cell::Text(text) if text == "1")).unwrap_or(false);
        let column = cells
            .get(3)
            .and_then(|cell| match cell {
                Cell::Text(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(group) = groups.iter_mut().find(|group| group.0 == name) {
            group.2.push(column);
        } else {
            groups.push((name, unique, vec![column]));
        }
    }
    let key = if !pk.is_empty() {
        pk.clone()
    } else {
        groups.iter().find(|group| group.1).map(|group| group.2.clone()).unwrap_or_default()
    };
    let mut columns = Vec::new();
    for row in &column_rows.1 {
        let cells: Vec<&Cell> = row.iter().collect();
        let name = match cells.first().and_then(|cell| match cell {
            Cell::Text(text) => Some(text.clone()),
            _ => None,
        }) {
            Some(name) => name,
            None => return Err("列名是空的".to_owned()),
        };
        let type_name = cells.get(1).and_then(|cell| match cell {
            Cell::Text(text) => Some(text.clone()),
            _ => None,
        }).unwrap_or_default();
        let nullable = cells.get(2).map(|cell| matches!(cell, Cell::Text(text) if text == "1")).unwrap_or(true);
        let identity = cells.get(3).map(|cell| matches!(cell, Cell::Text(text) if text == "1")).unwrap_or(false);
        let primary = pk.iter().any(|item| item == &name);
        let unique = primary || groups.iter().any(|group| group.1 && group.2.len() == 1 && group.2[0] == name);
        let definition = cells.get(4).and_then(|cell| match cell {
            Cell::Text(text) => Some(text.clone()),
            _ => None,
        });
        let computed = cells.get(5).map(|cell| matches!(cell, Cell::Text(text) if text == "1")).unwrap_or(false);
        let (generated, default) = column_traits(&type_name, identity, computed, definition.as_deref());
        // IDENTITY 列即网格的自增列：插入时省略、UPDATE 不进 SET。
        columns.push(Column { name, type_name, nullable, primary, unique, auto: identity, default, generated, choices: Vec::new() });
    }
    Ok(TableSchema { engine: Engine::Sqlserver, schema: schema.to_owned(), name: table.to_owned(), kind, columns, key })
}

/// 元数据查询里内联的 N'...' 文本转义。标识符与表名来自用户输入。
fn escape_tds_text(value: &str) -> String {
    value.replace('\'', "''")
}

/// SQL Server 出向外键查询。只读 sys 目录，标识符按 N'...' 转义。
pub(crate) fn foreign_key_sql(schema: &str, table: &str) -> String {
    let mut sql = String::from(
        "SELECT fk.name, pc.name, rs.name, rt.name, rc.name \
         FROM sys.foreign_key_columns fkc \
         JOIN sys.foreign_keys fk ON fk.object_id = fkc.constraint_object_id \
         JOIN sys.tables pt ON pt.object_id = fkc.parent_object_id \
         JOIN sys.schemas ps ON ps.schema_id = pt.schema_id \
         JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
         JOIN sys.tables rt ON rt.object_id = fkc.referenced_object_id \
         JOIN sys.schemas rs ON rs.schema_id = rt.schema_id \
         JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
         WHERE pt.name = ",
    );
    sql.push_str(&format!("N'{}'", escape_tds_text(table)));
    if !schema.is_empty() {
        sql.push_str(" AND ps.name = ");
        sql.push_str(&format!("N'{}'", escape_tds_text(schema)));
    }
    sql.push_str(" ORDER BY fk.name, fkc.constraint_column_id");
    sql
}

/// 网格列的生成标记与默认值（R7）：计算列与 rowversion/timestamp 列由服务器给值，不能写；
/// 默认约束的定义（外层括号、N 前缀由类型规则剥掉）解析为 NULL 时不算默认值。
pub(crate) fn column_traits(type_name: &str, identity: bool, computed: bool, definition: Option<&str>) -> (bool, Option<String>) {
    let base = type_name.trim().to_ascii_lowercase();
    let generated = computed || base == "rowversion" || base == "timestamp";
    if identity || generated {
        return (generated, None);
    }
    let default = definition
        .filter(|raw| {
            !matches!(
                crate::ddl::sql::existing_default(Engine::Sqlserver, Some(raw)),
                crate::ddl::DefaultSpec::None | crate::ddl::DefaultSpec::Null
            )
        })
        .map(str::to_owned);
    (false, default)
}

#[cfg(test)]
mod column_trait_tests {
    use super::column_traits;

    #[test]
    fn describe_keeps_default_constraints_and_marks_computed_columns() {
        assert_eq!(column_traits("datetime2", false, false, Some("(getdate())")), (false, Some("(getdate())".to_owned())));
        assert_eq!(column_traits("int", false, false, Some("((0))")), (false, Some("((0))".to_owned())));
        assert_eq!(column_traits("nvarchar", false, false, Some("(NULL)")), (false, None));
        assert_eq!(column_traits("int", true, false, None), (false, None));
        assert_eq!(column_traits("int", false, true, None), (true, None));
        assert_eq!(column_traits("rowversion", false, false, None), (true, None));
        assert_eq!(column_traits("nvarchar", false, false, None), (false, None));
    }
}
