/// Quote a Postgres identifier, splitting optional `schema.table` on `.`.
pub fn quote_pg_ident(name: &str) -> String {
    quote_dotted(name, '"', |c| c.replace('"', "\"\""))
}

/// Quote a MySQL identifier, splitting optional `schema.table` on `.`.
pub fn quote_mysql_ident(name: &str) -> String {
    quote_dotted(name, '`', |c| c.replace('`', "``"))
}

/// Quote a MSSQL identifier, splitting optional `schema.table` on `.`.
pub fn quote_mssql_ident(name: &str) -> String {
    quote_dotted(name, '[', |c| c.replace(']', "]]"))
}

/// Quote a ClickHouse identifier, splitting optional `db.table` on `.`.
pub fn quote_ch_ident(name: &str) -> String {
    quote_dotted(name, '`', |c| c.replace('`', "``"))
}

fn quote_dotted(name: &str, delim: char, escape: fn(&str) -> String) -> String {
    name.split('.')
        .map(|part| quote_part(part, delim, escape))
        .collect::<Vec<_>>()
        .join(".")
}

fn quote_part(part: &str, delim: char, escape: fn(&str) -> String) -> String {
    let escaped = escape(part);
    match delim {
        '[' => format!("[{escaped}]"),
        other => format!("{other}{escaped}{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_quotes_schema_table_and_embedded_quotes() {
        assert_eq!(quote_pg_ident("orders"), "\"orders\"");
        assert_eq!(quote_pg_ident("sales.orders"), "\"sales\".\"orders\"");
        assert_eq!(quote_pg_ident("weird\"name"), "\"weird\"\"name\"");
    }

    #[test]
    fn mysql_and_clickhouse_escape_backticks() {
        assert_eq!(quote_mysql_ident("db.tbl"), "`db`.`tbl`");
        assert_eq!(quote_mysql_ident("a`b"), "`a``b`");
        assert_eq!(quote_ch_ident("db.tbl"), "`db`.`tbl`");
    }

    #[test]
    fn mssql_escapes_brackets() {
        assert_eq!(quote_mssql_ident("dbo.orders"), "[dbo].[orders]");
        assert_eq!(quote_mssql_ident("a]b"), "[a]]b]");
    }
}
