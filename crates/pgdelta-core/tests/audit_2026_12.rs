//! PostgreSQL behavior vectors for the December 2026 audit.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use pgdelta_core::connection::{TlsMode, parse_connection};
use pgdelta_core::{catalog_from_sql, plan, split_sql_statements};

#[test]
fn lint_requires_a_current_check_that_proves_non_nullness() {
    use pgdelta_core::{StatementInput, analyze_statements};

    // ALTER TABLE SET NOT NULL skips the scan only when an existing,
    // valid check proves that no NULL can exist.
    // https://www.postgresql.org/docs/18/sql-altertable.html
    let has_scan = |script: &str| {
        let statements = split_sql_statements(script).unwrap();
        let inputs: Vec<_> = statements
            .iter()
            .map(|sql| StatementInput::sql(sql))
            .collect();
        analyze_statements(&inputs)
            .last()
            .unwrap()
            .iter()
            .any(|hazard| hazard.code == "not-null-scan")
    };
    assert!(!has_scan(
        "ALTER TABLE a.t ADD CONSTRAINT c CHECK (i IS NOT NULL);
                      ALTER TABLE a.t ALTER COLUMN i SET NOT NULL;"
    ));
    assert!(has_scan(
        "ALTER TABLE a.t ADD CONSTRAINT c CHECK (i IS NOT NULL OR true);
                     ALTER TABLE a.t ALTER COLUMN i SET NOT NULL;"
    ));
    assert!(has_scan(
        "ALTER TABLE a.t ADD CONSTRAINT c CHECK (i IS NOT NULL);
                     ALTER TABLE b.t ALTER COLUMN i SET NOT NULL;"
    ));
    assert!(has_scan(
        "ALTER TABLE a.t ADD CONSTRAINT c CHECK (i IS NOT NULL);
                     ALTER TABLE a.t DROP CONSTRAINT c;
                     ALTER TABLE a.t ALTER COLUMN i SET NOT NULL;"
    ));
    assert!(has_scan(
        "BEGIN;
                     ALTER TABLE a.t ADD CONSTRAINT c CHECK (i IS NOT NULL);
                     ROLLBACK;
                     ALTER TABLE a.t ALTER COLUMN i SET NOT NULL;"
    ));
}

#[test]
fn lint_ignores_nested_comments_and_dollar_quoted_data() {
    use pgdelta_core::{StatementInput, analyze_statements};
    // https://www.postgresql.org/docs/18/sql-syntax-lexical.html
    // PostgreSQL nests block comments and treats an entire dollar-quoted
    // string as one literal, even when it contains DDL keywords.
    let hazards = analyze_statements(&[
        StatementInput::sql("/* outer /* inner */ comment */ DROP TABLE t;"),
        StatementInput::sql("COMMENT ON TABLE t IS $$ drop constraint example $$;"),
    ]);
    assert_eq!(hazards[0][0].code, "drop-table");
    assert_eq!(hazards[1], []);
}

#[test]
fn lint_tracks_explicit_transaction_forms() {
    use pgdelta_core::{StatementInput, analyze_statements};
    // START TRANSACTION means BEGIN; ROLLBACK TO only unwinds a
    // subtransaction. CREATE INDEX CONCURRENTLY requires autocommit.
    // https://www.postgresql.org/docs/18/sql-start-transaction.html
    // https://www.postgresql.org/docs/18/sql-rollback-to.html
    // https://www.postgresql.org/docs/18/sql-createindex.html
    let concurrent = StatementInput::sql("CREATE INDEX CONCURRENTLY i ON t (c);");
    let hazard = "concurrent-index-in-transaction";
    for prefix in [
        &["START TRANSACTION;"][..],
        &["BEGIN;", "SAVEPOINT s;", "ROLLBACK TO SAVEPOINT s;"],
        &["BEGIN;", "COMMIT AND CHAIN;"],
    ] {
        let mut inputs: Vec<_> = prefix.iter().map(|sql| StatementInput::sql(sql)).collect();
        inputs.push(concurrent);
        assert_eq!(
            analyze_statements(&inputs).last().unwrap()[0].code,
            hazard,
            "{prefix:?}"
        );
    }
    assert_eq!(
        analyze_statements(&[
            StatementInput::sql("START TRANSACTION;"),
            StatementInput::sql("ROLLBACK;"),
            concurrent,
        ])[2],
        []
    );
}

#[test]
fn unsupported_in_place_partitioning_conversions_fail_before_emitting_sql() {
    // PostgreSQL 13–18 lets ALTER TABLE attach or detach child tables.
    // It has no ALTER TABLE action to change the parent partition key.
    // https://www.postgresql.org/docs/18/sql-altertable.html
    let from = catalog_from_sql("CREATE TABLE t (i int);", "from.sql").unwrap();
    let to = catalog_from_sql("CREATE TABLE t (i int) PARTITION BY RANGE (i);", "to.sql").unwrap();
    assert!(
        plan(&from, &to, "from.sql", "to.sql")
            .unwrap_err()
            .to_string()
            .contains("partitioning")
    );
    assert!(
        catalog_from_sql(
            "CREATE TABLE t (i int); ALTER TABLE t PARTITION BY RANGE (i);",
            "source.sql"
        )
        .is_err()
    );
    assert!(
        catalog_from_sql(
            "CREATE TABLE t (i int) PARTITION BY RANGE (i); ALTER TABLE t REMOVE PARTITIONING;",
            "source.sql"
        )
        .is_err()
    );
    assert!(
        catalog_from_sql(
            "CREATE TABLE t (i int) PARTITION BY RANGE (missing);",
            "source.sql"
        )
        .is_err()
    );
}

#[test]
fn detaching_or_moving_a_partition_preserves_the_table() {
    // https://www.postgresql.org/docs/18/sql-altertable.html
    // DETACH makes a partition a standalone table. It keeps its rows,
    // which can then be attached to another parent with compatible bounds.
    let parents = "CREATE TABLE a (i int) PARTITION BY RANGE (i);
                   CREATE TABLE b (i int) PARTITION BY RANGE (i);";
    let catalog = |child| catalog_from_sql(&format!("{parents} {child}"), "partition.sql").unwrap();
    let from = catalog("CREATE TABLE child PARTITION OF a FOR VALUES FROM (0) TO (10);");
    let to = catalog("CREATE TABLE child (i int);");
    let statements = |target: &pgdelta_core::Catalog| {
        plan(&from, target, "old", "new")
            .unwrap()
            .statements()
            .iter()
            .map(|statement| statement.sql.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        statements(&to),
        ["ALTER TABLE \"public\".\"a\" DETACH PARTITION \"public\".\"child\";"]
    );
    let moved = catalog("CREATE TABLE child PARTITION OF b FOR VALUES FROM (0) TO (10);");
    assert_eq!(
        statements(&moved),
        [
            "ALTER TABLE \"public\".\"a\" DETACH PARTITION \"public\".\"child\";",
            "ALTER TABLE \"public\".\"b\" ATTACH PARTITION \"public\".\"child\" FOR VALUES FROM(0) TO(10);",
        ]
    );
}

#[test]
fn tls_options_follow_libpq_keyword_value_grammar() {
    // https://www.postgresql.org/docs/18/libpq-connect.html#LIBPQ-CONNSTRING
    // Whitespace around '=' is legal; quoted values can contain spaces.
    let strict = parse_connection(
        "host=db user=u password=synthetic sslmode = verify-full sslrootcert = 'test ca.pem'",
    )
    .unwrap();
    assert_eq!(strict.mode, TlsMode::VerifyFull);
    assert_eq!(strict.root_cert.as_deref(), Some(Path::new("test ca.pem")));

    let settings = parse_connection(
        "host=db user=u password='synthetic  value' application_name='before sslmode=disable after' sslmode=require",
    )
    .unwrap();
    assert_eq!(settings.mode, TlsMode::Require);
    assert_eq!(
        settings.config.get_password(),
        Some(b"synthetic  value".as_slice())
    );
    assert_eq!(
        settings.config.get_application_name(),
        Some("before sslmode=disable after")
    );
    assert!(parse_connection("host=db user=u password=synthetic sslmode = bogus").is_err());
}

#[test]
fn url_diagnostics_redact_encoded_secret_parameter_names() {
    // libpq-connect documents percent encoding in URI components. A key
    // encoded as 'pass%77ord' therefore carries a password.
    let source = "postgres://u@db/app?pass%77ord=synthetic%20password&invalid_setting=x";
    let error = parse_connection(source).unwrap_err().to_string();
    assert!(!error.contains("synthetic"), "{error}");
    assert_eq!(
        pgdelta_core::source::redact(source),
        "postgres://u@db/app?pass%77ord=***&invalid_setting=x"
    );
}

#[test]
fn sequence_options_accept_the_signed_bigint_boundary() {
    // https://www.postgresql.org/docs/18/datatype-numeric.html#DATATYPE-INT
    // bigint includes -9223372036854775808, but no smaller value.
    let catalog = catalog_from_sql(
        "CREATE SEQUENCE s AS bigint MINVALUE -9223372036854775808;",
        "sequence.sql",
    )
    .unwrap();
    assert_eq!(
        catalog.sequences[&("public".into(), "s".into())]
            .options
            .minvalue,
        i64::MIN
    );
    assert!(
        catalog_from_sql(
            "CREATE SEQUENCE s AS bigint MINVALUE -9223372036854775809;",
            "sequence.sql"
        )
        .is_err()
    );
}

#[test]
fn sequence_options_reject_invalid_ranges_and_cache() {
    // https://www.postgresql.org/docs/18/sql-createsequence.html
    // Bounds must fit AS data_type. START must be within the inclusive
    // bounds, and CACHE must be greater than zero.
    for sql in [
        "CREATE SEQUENCE s AS smallint MINVALUE -32769;",
        "CREATE SEQUENCE s AS smallint MAXVALUE 32768;",
        "CREATE SEQUENCE s MINVALUE 5 MAXVALUE 5;",
        "CREATE SEQUENCE s MINVALUE 5 MAXVALUE 10 START WITH 4;",
        "CREATE SEQUENCE s MINVALUE 5 MAXVALUE 10 START WITH 11;",
        "CREATE SEQUENCE s CACHE 0;",
        "CREATE SEQUENCE s; ALTER SEQUENCE s CACHE -1;",
        "CREATE TABLE t (id smallint GENERATED ALWAYS AS IDENTITY (MAXVALUE 32768));",
    ] {
        assert!(catalog_from_sql(sql, "sequence.sql").is_err(), "{sql}");
    }
    assert!(catalog_from_sql(
        "CREATE SEQUENCE s AS smallint MINVALUE -32768 MAXVALUE 32767 START WITH -32768 CACHE 1;",
        "sequence.sql",
    ).is_ok());
}

#[test]
fn generated_index_name_clips_at_a_utf8_boundary() {
    // PostgreSQL makeObjectName reserves 5 bytes for '_' and '_idx',
    // then shortens the 63-byte column component to 57 bytes because
    // the one-byte table name also has to fit. The second column starts
    // with a multibyte character that crosses the initial 63-byte limit.
    // https://github.com/postgres/postgres/blob/REL_18_STABLE/src/backend/commands/indexcmds.c
    let column = "x".repeat(61);
    let catalog = catalog_from_sql(
        &format!(
            "CREATE TABLE t ({column} integer, \"€\" integer); CREATE INDEX ON t ({column}, \"€\");"
        ),
        "index.sql",
    )
    .unwrap();
    let expected = format!("t_{}_idx", "x".repeat(57));
    assert!(catalog.indexes.contains_key(&("public".into(), expected)));
}

#[test]
fn expression_parser_rejects_a_query_clause_in_a_check() {
    // CHECK accepts a Boolean expression, not a SELECT projection and a
    // FROM clause: https://www.postgresql.org/docs/18/sql-createtable.html
    assert!(
        catalog_from_sql(
            "CREATE TABLE t (i int, CHECK (i > 0 FROM t));",
            "invalid-check.sql",
        )
        .is_err()
    );
    assert!(catalog_from_sql("CREATE TABLE t (i int CHECK (i > 0));", "check.sql").is_ok());
}

#[test]
fn expression_normalization_preserves_meaningful_casts_and_literal_text() {
    // https://www.postgresql.org/docs/18/sql-expressions.html#SQL-SYNTAX-TYPE-CASTS
    // 1.9 converted to integer rounds to 2 before the comparison.
    // A CAST spelling inside a string is literal data.
    let target = catalog_from_sql(
        "CREATE TABLE t (s text DEFAULT 'CAST(1 AS integer)', CHECK (CAST(1.9 AS integer) = 2));",
        "casts.sql",
    )
    .unwrap();
    let migration = plan(&pgdelta_core::Catalog::new(), &target, "old", "new").unwrap();
    let script = pgdelta_core::plan::render_sql(&migration);
    assert!(script.contains("DEFAULT 'CAST(1 AS integer)'"), "{script}");
    assert!(
        script.contains("CHECK (CAST(1.9 AS integer) = 2)"),
        "{script}"
    );
}

#[test]
fn postgres_deparsed_casts_match_authored_schema() {
    // Value Storage applies the column's length limit after the implicit
    // conversion of a string to varchar. Operator Type Resolution chooses
    // text for the unknown string opposite a text operand. CREATE CAST
    // explains why mixed integer/numeric arithmetic uses numeric.
    // https://www.postgresql.org/docs/18/typeconv-query.html
    // https://www.postgresql.org/docs/18/typeconv-oper.html
    // https://www.postgresql.org/docs/18/sql-createcast.html
    let authored = "CREATE TABLE t (
        total numeric(10,2) GENERATED ALWAYS AS (amount * 3) STORED,
        amount numeric(10,2),
        note varchar(500) DEFAULT 'x',
        label text,
        CONSTRAINT valid CHECK (label <> '' AND amount >= 0)
    );
    CREATE INDEX positive_amounts ON t (amount) WHERE amount >= 0;
    CREATE DOMAIN token AS text CHECK (VALUE ~ '^[a-z]+$');
    CREATE DOMAIN tag AS varchar(8) DEFAULT 'tag';";
    let deparsed = "CREATE TABLE t (
        total numeric(10,2) GENERATED ALWAYS AS ((amount * (3)::numeric)) STORED,
        amount numeric(10,2),
        note varchar(500) DEFAULT 'x'::character varying,
        label text,
        CONSTRAINT valid CHECK ((label <> ''::text) AND (amount >= (0)::numeric))
    );
    CREATE INDEX positive_amounts ON t (amount) WHERE (amount >= (0)::numeric);
    CREATE DOMAIN token AS text CHECK ((VALUE ~ '^[a-z]+$'::text));
    CREATE DOMAIN tag AS varchar(8);
    ALTER DOMAIN tag SET DEFAULT 'tag'::character varying;";

    for sql in [authored, deparsed] {
        let model = catalog_from_sql(sql, "casts.sql").unwrap();
        let table = model.table("public", "t").unwrap();
        assert_eq!(
            table.column("note").unwrap().default.as_deref(),
            Some("'x'")
        );
        assert_eq!(
            table
                .column("total")
                .unwrap()
                .generated
                .as_ref()
                .unwrap()
                .expr,
            "\"amount\" * 3"
        );
        assert_eq!(
            table.constraint("valid").unwrap().kind,
            pgdelta_core::ConstraintKind::Check {
                expr: "\"label\" <> '' and \"amount\" >= 0".to_owned(),
            }
        );
        let domain = &model.types[&("public".to_owned(), "token".to_owned())];
        let pgdelta_core::PgTypeKind::Domain { constraints, .. } = &domain.kind else {
            panic!("expected the token domain");
        };
        assert_eq!(
            constraints[0].kind,
            pgdelta_core::DomainConstraintKind::Check {
                expr: "\"value\" ~ '^[a-z]+$'".to_owned(),
            }
        );
        let tag = &model.types[&("public".to_owned(), "tag".to_owned())];
        assert!(
            matches!(&tag.kind, pgdelta_core::PgTypeKind::Domain { default: Some(default), .. } if default == "'tag'")
        );
    }

    let authored = catalog_from_sql(authored, "authored.sql").unwrap();
    let deparsed = catalog_from_sql(deparsed, "pg_dump.sql").unwrap();
    assert!(
        plan(&deparsed, &authored, "pg_dump", "authored")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn context_does_not_erase_casts_that_change_the_result() {
    // Integral division truncates toward zero (3 / 2 is 1), while numeric
    // division gives 1.5. An explicit varchar(2) cast truncates 'abc' to
    // 'ab' before assignment, which would otherwise reject the long value.
    // https://www.postgresql.org/docs/18/functions-math.html
    // https://www.postgresql.org/docs/18/datatype-character.html
    let model = catalog_from_sql(
        "CREATE TABLE t (i integer,
            result numeric GENERATED ALWAYS AS (i / 2::numeric) STORED,
            note varchar(2) DEFAULT 'abc'::varchar(2));",
        "meaningful-casts.sql",
    )
    .unwrap();
    let table = model.table("public", "t").unwrap();
    assert_eq!(
        table
            .column("result")
            .unwrap()
            .generated
            .as_ref()
            .unwrap()
            .expr,
        "\"i\" / CAST(2 AS numeric)"
    );
    assert_eq!(
        table.column("note").unwrap().default.as_deref(),
        Some("CAST('abc' AS character varying(2))")
    );
}

#[test]
fn large_invalid_sql_has_a_bounded_utf8_diagnostic() {
    // A tokenizer error can reference a large SQL source. The diagnostic
    // still needs the source location, but a bounded excerpt is enough.
    let sql = format!("CREATE TABLE t (s text DEFAULT '{}", "é".repeat(30_000));
    let error = catalog_from_sql(&sql, "invalid.sql")
        .unwrap_err()
        .to_string();
    assert!(error.contains("invalid.sql"), "{error}");
    assert!(error.contains("CREATE TABLE t"));
    assert!(error.len() < 2048, "{} diagnostic bytes", error.len());
}

#[test]
fn sql_splitting_preserves_lexical_boundaries() {
    // https://www.postgresql.org/docs/18/sql-syntax-lexical.html
    // Newline-separated strings concatenate; an apostrophe within a
    // string is doubled, and comments count as whitespace.
    let sql = "SELECT 'one;'\n/* adjacent */ 'O''Brien';\nSELECT $$two;$$;";
    assert_eq!(
        split_sql_statements(sql).unwrap(),
        [
            "SELECT 'one;'\n/* adjacent */ 'O''Brien'",
            "SELECT $$two;$$"
        ]
    );
    assert!(split_sql_statements("SELECT 'unclosed").is_err());
}

#[test]
fn multiline_plan_descriptions_stay_inside_sql_comments() {
    // A -- comment ends at the first line break in PostgreSQL.
    // https://www.postgresql.org/docs/18/sql-syntax-lexical.html
    let from = pgdelta_core::Catalog::new();
    let to = catalog_from_sql("CREATE TABLE t (i int);", "table.sql").unwrap();
    let migration = plan(&from, &to, "first\nsecond", "third\rfourth").unwrap();
    let script = pgdelta_core::plan::render_sql(&migration);
    let statements = split_sql_statements(&script).unwrap();
    assert_eq!(statements[0], "BEGIN");
    assert_eq!(statements.len(), 3);
    assert_eq!(statements[2], "COMMIT");
}

#[test]
fn function_return_type_change_recreates_dependent_views() {
    // CREATE OR REPLACE FUNCTION cannot change a return type. A view
    // referencing the old function prevents DROP FUNCTION (RESTRICT).
    // https://www.postgresql.org/docs/18/sql-createfunction.html
    // https://www.postgresql.org/docs/18/ddl-depend.html
    let source = |data_type: &str| {
        catalog_from_sql(
            &format!(
                "CREATE FUNCTION f() RETURNS {data_type} LANGUAGE sql AS $$ SELECT 1 $$;
                 CREATE VIEW v AS SELECT f() AS n;
                 CREATE VIEW a AS SELECT n FROM v;
                 COMMENT ON VIEW v IS 'synthetic';"
            ),
            "views.sql",
        )
        .unwrap()
    };
    let migration = plan(&source("integer"), &source("bigint"), "old", "new").unwrap();
    let script = pgdelta_core::plan::render_sql(&migration);
    let statements = [
        "DROP VIEW \"public\".\"a\";",
        "DROP VIEW \"public\".\"v\";",
        "DROP FUNCTION \"public\".\"f\"();",
        "CREATE OR REPLACE FUNCTION \"public\".\"f\" ()",
        "CREATE VIEW \"public\".\"v\"",
        "CREATE VIEW \"public\".\"a\"",
        "COMMENT ON VIEW \"public\".\"v\" IS 'synthetic';",
    ];
    let positions = statements.map(|sql| {
        script
            .find(sql)
            .unwrap_or_else(|| panic!("{sql}: {script}"))
    });
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{script}"
    );
}
