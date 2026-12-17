//! MySQL 8 and MariaDB, which speak the same protocol and share information_schema;
//! where they differ, `is_mariadb` picks the way. A MySQL database is what
//! PostgreSQL calls a schema, so the explorer
//! lists databases and then their tables, and a table's `TableRef` carries the
//! database name in both `database` and `schema`.

mod admin;
mod diagram;
mod edit;
mod explain;
mod read_only;
mod structure;

pub use admin::{create_object, database_exists, drop_database};
pub use diagram::schema_diagram;
pub use edit::{apply_changes, import_rows, preview_changes};
pub use explain::explain;
pub use read_only::run_read_only;
pub use structure::table_structure;

use std::time::Instant;

use either::Either;
use futures_util::TryStreamExt;
use futures_util::stream::BoxStream;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlQueryResult, MySqlRow, MySqlSslMode};
use sqlx::{AssertSqlSafe, Column as _, Connection as _, Row, TypeInfo};

use super::logged::Logged;
use super::row_filter::{RowFilter, sql_clauses};
use super::{
    Column, DbObject, ObjectKind, QueryOutcome, Relation, RelationList, RowSink, RowsPage, TableRef, hex, with_timeout,
};
use crate::connections::model::{Connection, Engine};
use crate::connections::transport::{Ssl, SslMode};
use crate::drivers::Ran;
use crate::error::{AppError, Result};

/// A MySQL or MariaDB connection whose statements are recorded in the statement log.
pub(super) type Conn = Logged<MySqlConnection>;

/// Schemas the server keeps for itself; never shown.
const SYSTEM_DATABASES: &str = "('mysql', 'information_schema', 'performance_schema', 'sys')";

async fn connect(connection: &Connection, password: Option<&str>, database: Option<&str>) -> Result<Conn> {
    let route = crate::tunnel::route(connection).await?;
    let mut options = with_ssl(
        MySqlConnectOptions::new().host(&route.host).port(route.port).username(&connection.username),
        &connection.ssl,
    );
    let database = database.unwrap_or(&connection.database);
    if !database.is_empty() {
        options = options.database(database);
    }
    if let Some(password) = password {
        options = options.password(password);
    }
    Ok(Logged::new(MySqlConnection::connect_with(&options).await?, Some(database)))
}

/// `options` using SSL as `ssl` says, with its certificate files.
fn with_ssl(options: MySqlConnectOptions, ssl: &Ssl) -> MySqlConnectOptions {
    if ssl.mode.encrypts() {
        super::install_crypto();
    }
    let mut options = options.ssl_mode(match ssl.mode {
        SslMode::Disable => MySqlSslMode::Disabled,
        SslMode::Prefer => MySqlSslMode::Preferred,
        SslMode::Require => MySqlSslMode::Required,
        SslMode::VerifyCa => MySqlSslMode::VerifyCa,
        SslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
    });
    if !ssl.ca_file.is_empty() {
        options = options.ssl_ca(&ssl.ca_file);
    }
    if !ssl.cert_file.is_empty() {
        options = options.ssl_client_cert(&ssl.cert_file).ssl_client_key(&ssl.key_file);
    }
    options
}

/// MariaDB reports a version like `11.4.13-MariaDB-ubu2404`; only the number is kept.
pub async fn server_version(connection: &Connection, password: Option<&str>) -> Result<String> {
    let mut conn = connect(connection, password, None).await?;
    let version: String = sqlx::query_scalar("SELECT CAST(VERSION() AS CHAR)").fetch_one(&mut conn).await?;
    conn.close().await?;
    let number = version.split('-').next().unwrap_or(&version);
    Ok(format!("{} {number}", connection.engine.label()))
}

fn is_mariadb(connection: &Connection) -> bool {
    connection.engine == Engine::Mariadb
}

/// `[]` → databases, `[database]` → its tables and views.
pub async fn list_objects(connection: &Connection, password: Option<&str>, path: &[String]) -> Result<Vec<DbObject>> {
    let mut conn = connect(connection, password, None).await?;
    let objects = match path {
        [] => {
            let names: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata
                 WHERE schema_name NOT IN {SYSTEM_DATABASES} ORDER BY schema_name"
            )))
            .fetch_all(&mut conn)
            .await?;
            names.into_iter().map(|name| DbObject::new(name, ObjectKind::Database)).collect()
        }
        [database] => {
            // table_rows is InnoDB's estimate, like PostgreSQL's reltuples; NULL for views.
            let rows: Vec<(String, String, Option<i64>)> = sqlx::query_as(
                "SELECT CAST(table_name AS CHAR), CAST(table_type AS CHAR), CAST(table_rows AS SIGNED)
                 FROM information_schema.tables WHERE table_schema = ? ORDER BY table_name",
            )
            .bind(database)
            .fetch_all(&mut conn)
            .await?;
            rows.into_iter()
                .map(|(name, kind, rows)| DbObject {
                    name,
                    kind: if kind == "VIEW" { ObjectKind::View } else { ObjectKind::Table },
                    row_estimate: if kind == "VIEW" { None } else { rows },
                })
                .collect()
        }
        _ => return Err(AppError::Invalid(format!("Unexpected path: {}", path.join("/")))),
    };
    conn.close().await?;
    Ok(objects)
}

/// Every table and view of `database` (the connection's own when `None`), for search.
pub async fn list_relations(
    connection: &Connection,
    password: Option<&str>,
    database: Option<&str>,
) -> Result<RelationList> {
    let mut conn = connect(connection, password, database).await?;
    let database: Option<String> = sqlx::query_scalar("SELECT CAST(DATABASE() AS CHAR)").fetch_one(&mut conn).await?;
    let database = database.ok_or_else(|| AppError::Invalid("Select a database to search its tables.".into()))?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT CAST(table_name AS CHAR), CAST(table_type AS CHAR)
         FROM information_schema.tables WHERE table_schema = ? ORDER BY table_name",
    )
    .bind(&database)
    .fetch_all(&mut conn)
    .await?;
    conn.close().await?;
    let relations = rows
        .into_iter()
        .map(|(name, kind)| Relation {
            schema: database.clone(),
            name,
            kind: if kind == "VIEW" { ObjectKind::View } else { ObjectKind::Table },
        })
        .collect();
    Ok(RelationList { database, relations })
}

/// Every column of every table and view of the database, for completion. In
/// MySQL a database is its only schema, so the schema is the database.
pub async fn completion_rows(
    connection: &Connection,
    password: Option<&str>,
    database: Option<&str>,
) -> Result<(String, Vec<super::CompletionRow>)> {
    let mut conn = connect(connection, password, database).await?;
    let database: Option<String> = sqlx::query_scalar("SELECT CAST(DATABASE() AS CHAR)").fetch_one(&mut conn).await?;
    let Some(database) = database else {
        conn.close().await?;
        return Ok((String::new(), Vec::new()));
    };
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT CAST(c.table_name AS CHAR), CAST(t.table_type AS CHAR), CAST(c.column_name AS CHAR),
                CAST(c.column_type AS CHAR)
         FROM information_schema.columns c
         JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name
         WHERE c.table_schema = ?
         ORDER BY c.table_name, c.ordinal_position
         LIMIT ?",
    )
    .bind(&database)
    .bind(super::COMPLETION_COLUMNS as u64)
    .fetch_all(&mut conn)
    .await?;
    conn.close().await?;
    let rows = rows
        .into_iter()
        .map(|(table, kind, column, data_type)| (database.clone(), table, kind != "VIEW", column, data_type))
        .collect();
    Ok((database, rows))
}

/// Reads one page of a table or view, ordered by primary key when there is one.
pub async fn fetch_rows(
    connection: &Connection,
    password: Option<&str>,
    table: &TableRef,
    filter: &RowFilter,
    offset: u64,
    limit: u32,
) -> Result<RowsPage> {
    let mut conn = connect(connection, password, Some(&table.database)).await?;
    let columns = table_columns(&mut conn, table).await?;
    let sql = format!("{} LIMIT ? OFFSET ?", select_as_text(&columns, table, filter));
    let mut query = sqlx::query(AssertSqlSafe(sql)).bind(u64::from(limit) + 1).bind(offset).fetch(&mut conn);
    let mut rows = Vec::new();
    while let Some(row) = query.try_next().await? {
        rows.push(text_values(&row));
    }
    drop(query);
    conn.close().await?;

    // One extra row was fetched to know whether another page exists.
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    Ok(RowsPage { columns, rows, has_more, documents: None })
}

/// Sends every row to `sink` as it arrives, so memory stays flat for any table size.
pub async fn stream_table(
    connection: &Connection,
    password: Option<&str>,
    table: &TableRef,
    filter: &RowFilter,
    sink: &mut impl RowSink,
) -> Result<()> {
    let mut conn = with_timeout(connect(connection, password, Some(&table.database))).await?;
    let columns = with_timeout(table_columns(&mut conn, table)).await?;
    sink.columns(&columns)?;
    let sql = select_as_text(&columns, table, filter);
    let mut rows = sqlx::query(AssertSqlSafe(sql)).fetch(&mut conn);
    while let Some(row) = rows.try_next().await? {
        sink.row(&text_values(&row))?;
    }
    drop(rows);
    conn.close().await?;
    Ok(())
}

/// Whether a column belongs to its table's primary key. Not `column_key = 'PRI'`:
/// MySQL shows that for a unique index too when the table has no primary key,
/// and such a table's rows can't be told apart for editing.
pub(super) const IN_PRIMARY_KEY: &str = "EXISTS (SELECT 1 FROM information_schema.statistics s
     WHERE s.table_schema = c.table_schema AND s.table_name = c.table_name
       AND s.index_name = 'PRIMARY' AND s.column_name = c.column_name)";

/// The table's columns, in order, the primary key's marked. The grid and the
/// editor read the same ones, so a table the grid lets you edit can be edited.
pub(super) async fn table_columns(conn: &mut Conn, table: &TableRef) -> Result<Vec<Column>> {
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT CAST(c.column_name AS CHAR), CAST(c.column_type AS CHAR), CAST({IN_PRIMARY_KEY} AS SIGNED),
                CAST(c.extra AS CHAR)
         FROM information_schema.columns c
         WHERE c.table_schema = ? AND c.table_name = ? ORDER BY c.ordinal_position"
    )))
    .bind(&table.schema)
    .bind(&table.name)
    .fetch_all(conn)
    .await?;
    if rows.is_empty() {
        return Err(AppError::Invalid(format!("Table {}.{} not found", table.schema, table.name)));
    }
    Ok(rows
        .into_iter()
        .map(|(name, data_type, primary, extra)| Column {
            name,
            data_type,
            primary_key: primary != 0,
            generated: is_generated(&extra),
            default: None,
        })
        .collect())
}

/// `VIRTUAL GENERATED` or `STORED GENERATED` in `extra`; `DEFAULT_GENERATED` only
/// marks a default written as an expression, which can still be overridden.
fn is_generated(extra: &str) -> bool {
    let extra = extra.to_uppercase();
    extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED")
}

/// How a column's values travel as text, to the grid and back from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum TextForm {
    /// Their own text.
    Plain,
    /// Bytes, as `0x` and hex digits: any other text would lose those that aren't characters.
    Hex,
    /// Bits, as the whole number they spell.
    Bits,
}

impl TextForm {
    /// The form of a column, from its type as the catalog writes it: `varbinary(8)`.
    pub(super) fn of(data_type: &str) -> Self {
        let base = data_type.split('(').next().unwrap_or(data_type).trim().to_ascii_lowercase();
        match base.as_str() {
            "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => Self::Hex,
            "bit" => Self::Bits,
            _ => Self::Plain,
        }
    }

    /// The expression that reads `column` in this form.
    fn read(self, column: &str) -> String {
        match self {
            Self::Plain => format!("CAST({column} AS CHAR)"),
            Self::Hex => format!("CONCAT('0x', HEX({column}))"),
            Self::Bits => format!("CAST({column} + 0 AS CHAR)"),
        }
    }

    /// The expression that turns the text bound to `marker` back into the column's value.
    pub(super) fn write(self, marker: &str) -> String {
        match self {
            Self::Plain => marker.to_string(),
            Self::Hex => format!("UNHEX(SUBSTR({marker}, 3))"),
            Self::Bits => format!("CAST({marker} AS UNSIGNED)"),
        }
    }
}

/// Every value read as text, so any column type can be shown, exported and written back.
fn select_as_text(columns: &[Column], table: &TableRef, filter: &RowFilter) -> String {
    let values: Vec<String> = columns.iter().map(|c| TextForm::of(&c.data_type).read(&quote_ident(&c.name))).collect();
    let order_by: Vec<String> = columns.iter().filter(|c| c.primary_key).map(|c| quote_ident(&c.name)).collect();
    format!(
        "SELECT {} FROM {}.{}{}",
        values.join(", "),
        quote_ident(&table.schema),
        quote_ident(&table.name),
        sql_clauses(filter, &order_by),
    )
}

/// A connection kept open between runs, so transactions, variables and
/// temporary tables carry over from one run to the next.
pub struct Session {
    conn: Conn,
    /// The server thread serving this connection; `KILL QUERY` targets it.
    id: u64,
}

pub async fn open_session(connection: &Connection, password: Option<&str>, database: Option<&str>) -> Result<Session> {
    let mut conn = connect(connection, password, database).await?;
    let id: u64 = sqlx::query_scalar("SELECT CONNECTION_ID()").fetch_one(&mut conn).await?;
    Ok(Session { conn, id })
}

impl Session {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Runs a script with the text protocol, which allows several statements and
    /// returns every value as text. All rows are read so the script completes,
    /// but only the first `row_limit` of each result are kept.
    pub async fn run(&mut self, sql: &str, row_limit: usize) -> Result<QueryOutcome> {
        let started = Instant::now();
        let ran = read_results(sqlx::raw_sql(AssertSqlSafe(sql)).fetch_many(&mut self.conn), row_limit).await;
        QueryOutcome::of(ran, started)
    }

    pub async fn is_alive(&mut self) -> bool {
        self.conn.ping().await.is_ok()
    }
}

/// Stops what connection `id` is running; the connection itself stays open.
pub async fn cancel(connection: &Connection, password: Option<&str>, id: u64) -> Result<()> {
    let mut conn = connect(connection, password, None).await?;
    sqlx::raw_sql(AssertSqlSafe(format!("KILL QUERY {id}"))).execute(&mut conn).await?;
    conn.close().await?;
    Ok(())
}

/// Values in their text form. The text protocol sends every value as text, so
/// the bytes are read as such: bits as the number they spell, and bytes that
/// aren't UTF-8 (binary data) as `0x` and hex digits, never with characters lost.
fn text_values(row: &MySqlRow) -> Vec<Option<String>> {
    row.columns()
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let bytes = row.try_get_unchecked::<Option<Vec<u8>>, _>(i).ok().flatten()?;
            Some(if column.type_info().name() == "BIT" {
                bytes.iter().fold(0u64, |number, byte| (number << 8) | u64::from(*byte)).to_string()
            } else {
                String::from_utf8(bytes).unwrap_or_else(|binary| hex(binary.as_bytes()))
            })
        })
        .collect()
}

/// What a script returns, with values read as this engine writes them as text.
async fn read_results(
    stream: BoxStream<'_, sqlx::Result<Either<MySqlQueryResult, MySqlRow>>>,
    row_limit: usize,
) -> Ran {
    super::sqlx_results::read_results::<sqlx::MySql>(stream, row_limit, |row| Ok(text_values(row))).await
}

/// Quotes an identifier so any table or column name is safe inside SQL.
fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Runs against a real server. Start one and run `cargo test -- --ignored`:
/// `docker run -d --name dbforge-test-mysql -e MYSQL_ROOT_PASSWORD=dbforge -e MYSQL_DATABASE=shop -p 53306:3306 mysql:8.4`
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::connections::model::Engine;

    pub(crate) const PASSWORD: Option<&str> = Some("dbforge");

    #[tokio::test]
    #[ignore = "needs the TLS MySQL container on port 53316"]
    async fn ssl_modes_check_what_they_say() {
        use crate::connections::transport::SslMode::*;
        use crate::drivers::test_certs::{as_certuser, trusting};
        let server = |ssl: Ssl, host: &str| Connection {
            host: host.into(),
            port: 53316,
            database: String::new(),
            ssl,
            ..local()
        };
        let ok = async |ssl: Ssl, host: &str| server_version(&server(ssl, host), PASSWORD).await;

        assert!(ok(Ssl { mode: Require, ..Ssl::default() }, "127.0.0.1").await.is_ok(), "any certificate");
        assert!(ok(Ssl { mode: VerifyCa, ..Ssl::default() }, "127.0.0.1").await.is_err(), "unknown authority");
        assert!(ok(trusting(VerifyCa), "127.0.0.1").await.is_ok(), "the CA, whatever the name");
        assert!(ok(trusting(VerifyFull), "127.0.0.1").await.is_err(), "the certificate names localhost");
        assert!(ok(trusting(VerifyFull), "localhost").await.is_ok());

        // certuser is created REQUIRE X509, with no password.
        let certuser = |ssl: Ssl| Connection { username: "certuser".into(), ..server(ssl, "localhost") };
        assert!(server_version(&certuser(trusting(VerifyFull)), None).await.is_err());
        assert!(server_version(&certuser(as_certuser(VerifyFull)), None).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "needs the SSH bastion on port 52222 and MySQL on 53306"]
    async fn goes_through_an_ssh_tunnel() {
        use crate::connections::transport::SshAuth;
        use crate::tunnel::tests::{bastion, setup};
        setup();
        let tunnelled = Connection {
            id: "password".into(),
            host: "host.docker.internal".into(),
            ssh: bastion(SshAuth::Password, ""),
            ..local()
        };
        assert!(server_version(&tunnelled, PASSWORD).await.unwrap().contains("8."));
    }

    pub(crate) fn local() -> Connection {
        Connection {
            id: "test-mysql".into(),
            name: "test-mysql".into(),
            engine: Engine::Mysql,
            environment: None,
            // Not `localhost`: Docker on macOS answers slowly on IPv6, which is tried first.
            host: "127.0.0.1".into(),
            port: 53306,
            database: "shop".into(),
            username: "root".into(),
            auth: Default::default(),
            ssl: crate::connections::transport::Ssl {
                mode: crate::connections::transport::SslMode::Prefer,
                ..Default::default()
            },
            ssh: Default::default(),
            srv: false,
            agent_access: Default::default(),
        }
    }

    /// MariaDB on 127.0.0.1:53307 (`docker run -d --name dbforge-test-mariadb
    /// -e MARIADB_ROOT_PASSWORD=dbforge -e MARIADB_DATABASE=shop -p 53307:3306 mariadb:11.4`).
    pub(crate) fn mariadb() -> Connection {
        Connection {
            id: "test-mariadb".into(),
            name: "test-mariadb".into(),
            engine: Engine::Mariadb,
            port: 53307,
            ..local()
        }
    }

    /// The tests that hold for both engines run against each of these.
    pub(super) fn servers() -> [Connection; 2] {
        [local(), mariadb()]
    }

    pub(super) async fn run(server: &Connection, sql: &str) -> Conn {
        let mut conn = connect(server, PASSWORD, None).await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut conn).await.unwrap();
        conn
    }

    pub(super) fn table(database: &str, name: &str) -> TableRef {
        TableRef { database: database.into(), schema: database.into(), name: name.into() }
    }

    #[test]
    fn identifiers_are_quoted_with_backticks() {
        assert_eq!(quote_ident("we`ird"), "`we``ird`");
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn reports_the_server_version() {
        assert!(server_version(&local(), PASSWORD).await.unwrap().starts_with("MySQL 8."));
        assert!(server_version(&mariadb(), PASSWORD).await.unwrap().starts_with("MariaDB 11."));
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn lists_databases_then_tables_and_views() {
        for server in servers() {
            // Each test reads `local()`; here it means the server under test.
            let local = || server.clone();
            let _conn = run(
                &server,
                "DROP DATABASE IF EXISTS dbforge_list;
             CREATE DATABASE dbforge_list;
             CREATE TABLE dbforge_list.orders (id int PRIMARY KEY);
             CREATE VIEW dbforge_list.recent AS SELECT id FROM dbforge_list.orders;",
            )
            .await;

            let databases = list_objects(&local(), PASSWORD, &[]).await.unwrap();
            let names: Vec<_> = databases.iter().map(|d| d.name.as_str()).collect();
            assert!(names.contains(&"dbforge_list") && !names.contains(&"mysql"), "{names:?}");

            let objects = list_objects(&local(), PASSWORD, &["dbforge_list".into()]).await.unwrap();
            let kinds: Vec<_> = objects.iter().map(|o| (o.name.as_str(), o.kind)).collect();
            assert_eq!(kinds, [("orders", ObjectKind::Table), ("recent", ObjectKind::View)]);

            let relations = list_relations(&local(), PASSWORD, Some("dbforge_list")).await.unwrap();
            assert_eq!(relations.database, "dbforge_list");
            assert_eq!(relations.relations[0].schema, "dbforge_list");
        }
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn completion_lists_the_database_tables_and_their_columns() {
        for server in servers() {
            let _conn = run(
                &server,
                "DROP DATABASE IF EXISTS dbforge_complete;
                 CREATE DATABASE dbforge_complete;
                 CREATE TABLE dbforge_complete.orders (id int PRIMARY KEY, status varchar(12));
                 CREATE VIEW dbforge_complete.recent AS SELECT id FROM dbforge_complete.orders;",
            )
            .await;
            let schema = super::super::completion_schema(&server, PASSWORD, Some("dbforge_complete")).await.unwrap();
            assert_eq!(schema.database, "dbforge_complete");
            // MariaDB spells int as int(11); MySQL 8 dropped the display width.
            let shape: Vec<_> = schema
                .tables
                .iter()
                .map(|t| {
                    let columns: Vec<_> =
                        t.columns.iter().map(|c| (c.name.as_str(), c.data_type.trim_end_matches("(11)"))).collect();
                    (t.schema.as_str(), t.name.as_str(), t.kind, columns)
                })
                .collect();
            assert_eq!(
                shape,
                [
                    ("dbforge_complete", "orders", ObjectKind::Table, vec![("id", "int"), ("status", "varchar(12)")]),
                    ("dbforge_complete", "recent", ObjectKind::View, vec![("id", "int")]),
                ],
                "{}",
                server.name
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn pages_rows_as_text_in_primary_key_order() {
        for server in servers() {
            // Each test reads `local()`; here it means the server under test.
            let local = || server.clone();
            let _conn = run(&server,
            "DROP DATABASE IF EXISTS dbforge_rows;
             CREATE DATABASE dbforge_rows;
             CREATE TABLE dbforge_rows.items (id int PRIMARY KEY, label varchar(20), price decimal(6,2), at datetime);
             INSERT INTO dbforge_rows.items VALUES (3, 'c', 1.50, '2026-11-05 10:00:00'), (1, 'a', NULL, NULL), (2, 'b', 2, NULL);",
        )
        .await;
            let items = table("dbforge_rows", "items");

            let page =
                fetch_rows(&local(), PASSWORD, &items, &crate::drivers::RowFilter::default(), 1, 1).await.unwrap();
            assert_eq!(page.rows, [vec![Some("2".into()), Some("b".into()), Some("2.00".into()), None]]);
            assert!(page.has_more);
            assert!(page.columns[0].primary_key);
            assert_eq!(page.columns[2].data_type, "decimal(6,2)");

            let last =
                fetch_rows(&local(), PASSWORD, &items, &crate::drivers::RowFilter::default(), 2, 5).await.unwrap();
            assert_eq!(last.rows[0][3].as_deref(), Some("2026-11-05 10:00:00"));
            assert!(!last.has_more);
        }
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn flags_columns_the_database_computes() {
        for server in servers() {
            let _conn = run(
                &server,
                "DROP DATABASE IF EXISTS dbforge_generated;
                 CREATE DATABASE dbforge_generated;
                 CREATE TABLE dbforge_generated.items (
                     id int AUTO_INCREMENT PRIMARY KEY,
                     qty int DEFAULT 1,
                     at datetime DEFAULT CURRENT_TIMESTAMP,
                     doubled int AS (qty * 2) STORED,
                     halved int AS (qty / 2) VIRTUAL
                 );",
            )
            .await;
            let page = fetch_rows(
                &server,
                PASSWORD,
                &table("dbforge_generated", "items"),
                &crate::drivers::RowFilter::default(),
                0,
                1,
            )
            .await
            .unwrap();
            let flags: Vec<_> = page.columns.iter().map(|c| (c.name.as_str(), c.generated)).collect();
            // AUTO_INCREMENT and expression defaults (MySQL's DEFAULT_GENERATED) can still be set.
            assert_eq!(
                flags,
                [("id", false), ("qty", false), ("at", false), ("doubled", true), ("halved", true)],
                "{}",
                server.engine.label()
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn sessions_run_scripts_keep_state_and_can_be_cancelled() {
        for server in servers() {
            // Each test reads `local()`; here it means the server under test.
            let local = || server.clone();
            let mut session = open_session(&local(), PASSWORD, None).await.unwrap();
            let outcome = session
            .run("CREATE TEMPORARY TABLE t (a int, b text); INSERT INTO t VALUES (1, 'x'), (2, NULL); SELECT * FROM t ORDER BY a", 10)
            .await
            .unwrap();
            let [_, insert, select] = outcome.results.as_slice() else { panic!("{:?}", outcome.results) };
            assert_eq!(insert.rows_affected, 2);
            assert_eq!(select.rows, [vec![Some("1".into()), Some("x".into())], vec![Some("2".into()), None]]);
            assert_eq!(select.rows_affected, 2);

            // The temporary table survives into the next run: same session.
            let again = session.run("SELECT count(*) FROM t", 10).await.unwrap();
            assert_eq!(again.results[0].rows, [vec![Some("2".into())]]);

            let id = session.id();
            let cancel_soon = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                cancel(&local(), PASSWORD, id).await
            };
            let (outcome, cancelled) = tokio::join!(session.run("SELECT SLEEP(30)", 10), cancel_soon);
            cancelled.unwrap();
            // MySQL ends an interrupted SLEEP early and returns 1 instead of failing.
            assert!(outcome.map_or(true, |o| o.results[0].rows == [vec![Some("1".into())]]));
            assert!(session.is_alive().await, "the session stays usable after a cancel");
        }
    }
    #[tokio::test]
    #[ignore = "needs a local MySQL on port 53306"]
    async fn filters_and_orders_rows_as_typed() {
        for server in servers() {
            let _conn = run(
                &server,
                "DROP DATABASE IF EXISTS dbforge_filter;
                 CREATE DATABASE dbforge_filter;
                 CREATE TABLE dbforge_filter.items (id int PRIMARY KEY, paid decimal(10,2));
                 INSERT INTO dbforge_filter.items VALUES (1, 12.50), (2, 0), (3, NULL);",
            )
            .await;
            let items = table("dbforge_filter", "items");
            let f =
                |filter: &str, order: &str| crate::drivers::RowFilter { filter: filter.into(), order: order.into() };
            let ids = |page: &RowsPage| page.rows.iter().map(|r| r[0].clone().unwrap()).collect::<Vec<_>>();

            let page = fetch_rows(&server, PASSWORD, &items, &f("paid IS NOT NULL -- priced only", "paid DESC"), 0, 10)
                .await
                .unwrap();
            assert_eq!(ids(&page), ["1", "2"]);
            let page = fetch_rows(&server, PASSWORD, &items, &f("id = 1 OR id = 3", ""), 0, 1).await.unwrap();
            assert_eq!((ids(&page), page.has_more), (vec!["1".to_string()], true));
            let error = fetch_rows(&server, PASSWORD, &items, &f("nope = 1", ""), 0, 10).await.unwrap_err();
            assert!(error.to_string().contains("nope"), "{error}");
        }
    }
}
