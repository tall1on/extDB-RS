/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Gated integration tests (require a real MySQL/MariaDB server):
//!
//!   EXTDB_TEST_DB=1 EXTDB_TEST_PORT=13306 cargo test --test integration -- --ignored
//!
//! Env: EXTDB_TEST_HOST (127.0.0.1), EXTDB_TEST_PORT (3306),
//! EXTDB_TEST_ROOT_USER (root), EXTDB_TEST_ROOT_PASS (rootpw).
//! See docker-compose.yml for the server matrix. The test provisions its
//! own users (fresh `caching_sha2_password` user => first login forces the
//! RSA full-auth path on a cold cache), schema and protocols via the
//! public `Ext` API, then asserts wire-format goldens.

use extdb3::Ext;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("extdb3rs-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_ini(dir: &Path, user: &str, pass: &str, db: &str) {
    let port = env_or("EXTDB_TEST_PORT", "3306");
    let host = env_or("EXTDB_TEST_HOST", "127.0.0.1");
    let ini = format!(
        "[Main]\nVersion = 1\nThread = 2\n\n[Log]\nFlush = true\n\n[TestDB]\nIP = {host}\nPort = {port}\nUsername = {user}\nPassword = {pass}\nDatabase = {db}\n"
    );
    std::fs::write(dir.join("extdb3-conf.ini"), ini).unwrap();
}

fn make_ext(tag: &str, user: &str, pass: &str, db: &str) -> (Ext, PathBuf) {
    let dir = temp_dir(tag);
    write_ini(&dir, user, pass, db);
    (Ext::new_at_base(&dir), dir)
}

fn call(ext: &Ext, input: &str) -> String {
    String::from_utf8_lossy(&ext.call(input.as_bytes(), 8192)).into_owned()
}

fn call_small(ext: &Ext, input: &str, limit: usize) -> Vec<u8> {
    ext.call(input.as_bytes(), limit)
}

fn make_ext_slow_log(tag: &str) -> (Ext, PathBuf) {
    let dir = temp_dir(tag);
    let port = env_or("EXTDB_TEST_PORT", "3306");
    let host = env_or("EXTDB_TEST_HOST", "127.0.0.1");
    let ini = format!(
        "[Main]\nVersion = 1\nThread = 2\n\n[Log]\nFlush = true\nSlow Query Log = true\n\n[TestDB]\nIP = {host}\nPort = {port}\nUsername = {}\nPassword = {}\nDatabase = mysql\n",
        env_or("EXTDB_TEST_ROOT_USER", "root"),
        env_or("EXTDB_TEST_ROOT_PASS", "rootpw"),
    );
    std::fs::write(dir.join("extdb3-conf.ini"), ini).unwrap();
    (Ext::new_at_base(&dir), dir)
}

fn read_all_logs(dir: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![dir.join("logs")];
    while let Some(d) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&d) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(text) = std::fs::read_to_string(&path) {
                    out.push_str(&text);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn cleanup(ext: Ext, dir: &Path) {
    ext.stop();
    drop(ext);
    let _ = std::fs::remove_dir_all(dir);
}

const CUSTOM_INI: &str = "\
[Default]
Version = 1
Number of Retrys = 1

[GetTypes]
SQL1_1 = SELECT f, dt, ts, tm, txt FROM types_test WHERE id = ?
SQL1_INPUTS = 1
OUTPUT = string-1,string-2,string-3,string-4,string-5
Prepared Statement = true

[GetTypesText]
SQL1_1 = SELECT f, dt, ts, tm, txt FROM types_test WHERE id = $CUSTOM_1$
SQL1_INPUTS = string-1
OUTPUT =
Prepared Statement = false

[InsertRow]
SQL1_1 = INSERT INTO types_test (f, txt) VALUES (?, ?)
SQL1_INPUTS = 1,2
OUTPUT =
Prepared Statement = true
Return InsertID = true

[InsertRowStr]
SQL1_1 = INSERT INTO types_test (f, txt) VALUES (?, ?)
SQL1_INPUTS = 1,2
OUTPUT =
Prepared Statement = true
Return InsertID String = true

[InsertThenSelect]
SQL1_1 = INSERT INTO types_test (txt) VALUES (?)
SQL1_INPUTS = 1
SQL2_1 = SELECT 5
OUTPUT =
Prepared Statement = true
Return InsertID = true

[InsertThenSelectText]
SQL1_1 = INSERT INTO types_test (txt) VALUES ($CUSTOM_1$)
SQL1_INPUTS = string-1
SQL2_1 = SELECT 5
OUTPUT =
Prepared Statement = false
Return InsertID = true

[TwoSelectsText]
SQL1_1 = SELECT 11
SQL2_1 = SELECT 22
Prepared Statement = false

[TwoSelectsPrep]
SQL1_1 = SELECT 11
SQL2_1 = SELECT 22
Prepared Statement = true

[QuotedPrep]
SQL1_1 = SELECT CAST(? AS CHAR(20))
SQL1_INPUTS = string-1
Prepared Statement = true

[Unquoted]
SQL1_1 = SELECT $CUSTOM_1$
SQL1_INPUTS = 1
Prepared Statement = false

[StripText]
SQL1_1 = SELECT $CUSTOM_1$
SQL1_INPUTS = strip-1
OUTPUT =
Prepared Statement = false
Strip Chars = ;
Strip Chars Mode = 2

[StripPrep]
SQL1_1 = SELECT ?
SQL1_INPUTS = strip-1
OUTPUT =
Prepared Statement = true
Strip Chars = ;
Strip Chars Mode = 2

[ColonPrep]
SQL1_1 = SELECT 4 /'2', ':x', DATE_FORMAT(?, '%H:%i')
SQL1_INPUTS = 1
Prepared Statement = true

[RepeatPrep]
SQL1_1 = SELECT REPEAT('p', ?), 7, NULL, ''
SQL1_INPUTS = 1
Prepared Statement = true

[RowsPrep]
SQL1_1 = SELECT CONCAT(a.n, b.n, c.n), a.n, NULL FROM digits a, digits b, digits c ORDER BY 1
Prepared Statement = true

[RejectedRowText]
SQL1_1 = SELECT REPEAT('a;', 6000) UNION ALL SELECT REPEAT('b;', 90000) UNION ALL SELECT 'c'
OUTPUT = strip-1
Prepared Statement = false
Strip Chars = ;
Strip Chars Mode = 2

[RejectedRowPrep]
SQL1_1 = SELECT REPEAT('a;', 6000) UNION ALL SELECT REPEAT('b;', 90000) UNION ALL SELECT 'c'
OUTPUT = strip-1
Prepared Statement = true
Strip Chars = ;
Strip Chars Mode = 2
";

fn setup_root_ext() -> (Ext, PathBuf, bool) {
    let (ext, dir) = make_ext(
        "root",
        &env_or("EXTDB_TEST_ROOT_USER", "root"),
        &env_or("EXTDB_TEST_ROOT_PASS", "rootpw"),
        "mysql",
    );
    assert_eq!(
        call(&ext, "9:ADD_DATABASE:TestDB"),
        "[1]",
        "root ADD_DATABASE"
    );
    assert_eq!(
        call(&ext, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:ROOTSQL"),
        "[1]"
    );
    let version = call(&ext, "0:ROOTSQL:SELECT VERSION()");
    let is_mariadb = version.to_lowercase().contains("mariadb");
    (ext, dir, is_mariadb)
}

fn try_sql(ext: &Ext, sql: &str) -> String {
    call(ext, &format!("0:ROOTSQL:{sql}"))
}

fn user_case(tag: &str, user: &str, pass: &str, expect_sha2_cold: bool) {
    let (ext, dir) = make_ext(tag, user, pass, "extdbtest");
    // First login with a fresh caching_sha2_password user forces full auth
    // (RSA key exchange over plaintext when no TLS). This ADD_DATABASE is
    // the headline MySQL 8.4 scenario.
    let added = call(&ext, "9:ADD_DATABASE:TestDB");
    assert_eq!(added, "[1]", "{user}: ADD_DATABASE (first login) failed");
    if expect_sha2_cold {
        eprintln!("{user}: cold-cache caching_sha2_password login OK");
    }
    assert_eq!(call(&ext, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:SQLR"), "[1]");
    assert_eq!(
        call(&ext, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:SQLT:TEXT-NULL"),
        "[1]"
    );

    // Schema (idempotent per-user run is fine: same table reused).
    // NB: the DECIMAL column must not be named `dec` — DEC is a DECIMAL
    // synonym/type keyword, so a bare `dec` column name is a syntax error
    // on every MySQL/MariaDB version (ERROR 1064 near 'dec DECIMAL...').
    let ddl = "CREATE TABLE IF NOT EXISTS types_test (id INT PRIMARY KEY AUTO_INCREMENT, f FLOAT, d DOUBLE, decv DECIMAL(10,4), dt DATE, ts DATETIME, tm TIME, txt VARCHAR(50), bl BLOB, js JSON, en ENUM('a','b'), st SET('x','y'))";
    let r = call(&ext, &format!("0:SQLR:{ddl}"));
    assert!(r.starts_with("[1,"), "DDL failed: {r}");

    // Clean slate for deterministic goldens (TRUNCATE resets AUTO_INCREMENT).
    let _ = call(&ext, "0:SQLR:TRUNCATE TABLE types_test");
    let ins = "INSERT INTO types_test (f,d,decv,dt,ts,tm,txt,bl,js,en,st) VALUES (1.5,2.25,123.4500,'2024-02-29','2024-02-29 01:02:03','838:59:59','héllo','blobdata','{\"k\":1}','a','x,y')";
    let r = call(&ext, &format!("0:SQLR:{ins}"));
    assert!(r.starts_with("[1,"), "INSERT failed: {r}");

    // Numeric/date goldens via raw SQL protocol (exact).
    let r = call(
        &ext,
        "0:SQLR:SELECT f,d,decv,dt,ts,tm FROM types_test WHERE id=1",
    );
    assert_eq!(
        r, "[1,[[1.5,2.25,123.4500,[2024,2,29],[2024,2,29,1,2,3],[838,59,59]]]]",
        "SQLR numeric/date golden"
    );

    // TEXT mode quoting + non-ASCII + JSON/ENUM/SET content checks.
    let r = call(
        &ext,
        "0:SQLT:SELECT txt,en,st,bl FROM types_test WHERE id=1",
    );
    assert!(r.contains("\"héllo\""), "TEXT quoting/non-ASCII: {r}");
    assert!(r.contains("\"a\"") || r.contains(",a,"), "ENUM: {r}");
    assert!(r.contains("x,y") || r.contains("\"x,y\""), "SET: {r}");
    assert!(r.contains("blobdata"), "BLOB: {r}");
    let r = call(&ext, "0:SQLR:SELECT js FROM types_test WHERE id=1");
    assert!(r.contains("\"k\"") && r.contains("1"), "JSON content: {r}");

    // NULL vs empty: NULL in TEXT-NULL mode -> objNull; empty string -> "".
    let r = call(&ext, "0:SQLT:SELECT NULL, ''");
    assert_eq!(r, "[1,[[objNull,\"\"]]]", "NULL vs empty golden: {r}");

    // SQL_CUSTOM text + prepared goldens.
    let custom_dir = dir.join("sql_custom");
    std::fs::create_dir_all(&custom_dir).unwrap();
    std::fs::write(custom_dir.join("test.ini"), CUSTOM_INI).unwrap();
    assert_eq!(
        call(
            &ext,
            "9:ADD_DATABASE_PROTOCOL:TestDB:SQL_CUSTOM:CUSTOM:test.ini"
        ),
        "[1]",
        "register SQL_CUSTOM"
    );
    let r = call(&ext, "0:CUSTOM:GetTypes:1");
    assert_eq!(
        r, "[1,[[\"1.5\",[2024,2,29],[2024,2,29,1,2,3],[838,59,59],\"héllo\"]]]",
        "SQL_CUSTOM prepared golden: {r}"
    );
    let r = call(&ext, "0:CUSTOM:GetTypesText:1");
    assert_eq!(
        r, "[1,[[1.5,[2024,2,29],[2024,2,29,1,2,3],[838,59,59],héllo]]]",
        "SQL_CUSTOM text golden: {r}"
    );

    // InsertID forms.
    let r = call(&ext, "0:CUSTOM:InsertRow:3.5:newrow");
    assert!(
        r.starts_with("[1,[") && r.ends_with(",[]]]"),
        "InsertID shape: {r}"
    );
    let id_part = r
        .trim_start_matches("[1,[")
        .trim_end_matches(",[]]]")
        .to_string();
    assert!(
        !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()),
        "InsertID numeric: {r}"
    );
    let r = call(&ext, "0:CUSTOM:InsertRowStr:4.5:newrow2");
    assert!(
        r.starts_with("[1,[\"") && r.ends_with("\",[]]]"),
        "InsertID String shape: {r}"
    );

    // A SELECT after the INSERT keeps the id (original).
    for name in ["InsertThenSelect", "InsertThenSelectText"] {
        let r = call(&ext, &format!("0:CUSTOM:{name}:idcheck"));
        let last = call(&ext, "0:SQLR:SELECT MAX(id) FROM types_test");
        let id = last.trim_start_matches("[1,[[").trim_end_matches("]]]");
        assert_eq!(r, format!("[1,[{id},[[5]]]]"), "{name}");
    }

    // Text mode returns the last statement's rows, prepared mode all.
    assert_eq!(call(&ext, "0:CUSTOM:TwoSelectsText"), "[1,[[22]]]");
    assert_eq!(call(&ext, "0:CUSTOM:TwoSelectsPrep"), "[1,[[11],[22]]]");

    // Prepared `string` inputs bind the quotes too (original).
    assert_eq!(call(&ext, "0:CUSTOM:QuotedPrep:abc"), "[1,[[\"abc\"]]]");

    // Stacked statements are rejected by the server.
    let query_error = "[0,\"Error MariaDBQueryException Exception\"]";
    assert_eq!(call(&ext, "0:SQLR:SELECT 1; SELECT 2"), query_error);
    let inject = "0:CUSTOM:Unquoted:1; INSERT INTO types_test (txt) VALUES (0x50574e)";
    assert_eq!(call(&ext, inject), query_error);
    assert_eq!(
        call(
            &ext,
            "0:SQLR:SELECT COUNT(*) FROM types_test WHERE txt='PWN'"
        ),
        "[1,[[0]]]"
    );

    // NUL bytes end the cell instead of the whole reply.
    assert_eq!(
        call(&ext, "0:SQLR:SELECT CONCAT('a', CHAR(0), 'b'), 5"),
        "[1,[[a,5]]]"
    );

    // The reason for a failed query is in the log.
    assert_eq!(call(&ext, "0:SQLR:SELECT nosuch"), query_error);
    let logs = read_all_logs(&dir);
    assert!(logs.contains("Unknown column 'nosuch'"), "reason: {logs}");
    assert!(logs.contains("Input: SELECT nosuch"), "input: {logs}");

    // Strip mode 2 aborts in both modes (deliberate fix).
    assert_eq!(
        call(&ext, "0:CUSTOM:StripText:1;2"),
        "[0,\"Error Strip Char Found\"]"
    );
    assert_eq!(
        call(&ext, "0:CUSTOM:StripPrep:1;2"),
        "[0,\"Error Strip Char Found\"]"
    );

    // Multi-result merge (stored procedure).
    let _ = call(&ext, "0:SQLR:DROP PROCEDURE IF EXISTS multi_test");
    let r = call(
        &ext,
        "0:SQLR:CREATE PROCEDURE multi_test() BEGIN SELECT 11; SELECT 22; END",
    );
    assert!(r.starts_with("[1,"), "CREATE PROCEDURE: {r}");
    let r = call(&ext, "0:SQLR:CALL multi_test()");
    assert_eq!(r, "[1,[[11],[22]]]", "multi-result merge: {r}");

    // Large result reassembly through small-limit multi-part polling.
    let expected = format!("[1,[[{}]]]", "x".repeat(500));
    let first = call_small(&ext, "0:SQLR:SELECT REPEAT('x',500)", 32);
    let first_s = String::from_utf8_lossy(&first).into_owned();
    assert!(
        first_s.starts_with("[2,\""),
        "big sync should spill to stored result: {first_s}"
    );
    let id = first_s
        .trim_start_matches("[2,\"")
        .trim_end_matches("\"]")
        .to_string();
    let mut joined = Vec::new();
    for _ in 0..100 {
        let chunk = call_small(&ext, &format!("5:{id}"), 32);
        if chunk.is_empty() {
            break;
        }
        assert!(chunk.len() <= 32);
        joined.extend_from_slice(&chunk);
    }
    assert_eq!(
        String::from_utf8_lossy(&joined).into_owned(),
        expected,
        "chunk reassembly"
    );

    // Colons and quotes in prepared SQL are the server's business. SQF
    // parser off: the input itself must not contain a colon.
    for _ in 0..2 {
        assert_eq!(
            call(&ext, "0:CUSTOM:ColonPrep:20240229010203"),
            "[1,[[2,:x,01:02]]]"
        );
    }

    large_results(&ext);

    // Sync call must not deadlock while async workers are busy.
    let started = Instant::now();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let r = call(&ext, "2:SQLR:SELECT SLEEP(0.5)");
        assert!(r.starts_with("[2,\""), "async submit: {r}");
        ids.push(
            r.trim_start_matches("[2,\"")
                .trim_end_matches("\"]")
                .to_string(),
        );
    }
    let r = call(&ext, "0:SQLR:SELECT 1");
    assert_eq!(r, "[1,[[1]]]", "sync-under-load result");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "sync-under-load took too long: {:?}",
        started.elapsed()
    );
    for id in &ids {
        for _ in 0..200 {
            let out = call(&ext, &format!("4:{id}"));
            if out != "[3]" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    cleanup(ext, &dir);
}

/// Results around and far above the driver's read buffer sizes (8 and
/// 64 KiB), each followed by a small one on the same connection.
fn large_results(ext: &Ext) {
    const NO_LIMIT: usize = 64 * 1024 * 1024;
    // Not `assert_eq!`: a mismatch would print megabytes.
    let check = |input: &str, expected: &str| {
        let got = call_small(ext, input, NO_LIMIT);
        assert!(
            got == expected.as_bytes(),
            "{input}: got {} bytes, expected {}: {}",
            got.len(),
            expected.len(),
            String::from_utf8_lossy(&got[..got.len().min(200)])
        );
    };
    let sizes = (8000..8200)
        .step_by(7)
        .chain((65_300..65_600).step_by(11))
        .chain([131_072, 1_000_000, 0, 1]);
    for n in sizes {
        let (x, p) = ("x".repeat(n), "p".repeat(n));
        let x = if n == 0 { "\"\"" } else { &x };
        let p = if n == 0 { "\"\"" } else { &p };
        check(
            &format!("0:SQLR:SELECT REPEAT('x',{n}), 7, NULL, ''"),
            &format!("[1,[[{x},7,\"\",\"\"]]]"),
        );
        check("0:SQLR:SELECT 1", "[1,[[1]]]");
        check(
            &format!("0:CUSTOM:RepeatPrep:{n}"),
            &format!("[1,[[{p},7,\"\",\"\"]]]"),
        );
    }

    // Many small rows.
    let _ = call(ext, "0:SQLR:DROP TABLE IF EXISTS digits");
    let _ = call(ext, "0:SQLR:CREATE TABLE digits (n INT)");
    let _ = call(
        ext,
        "0:SQLR:INSERT INTO digits VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)",
    );
    let rows: Vec<String> = (0..10_000)
        .map(|i| format!("[{i:04},{}]", "y".repeat(40)))
        .collect();
    check(
        "0:SQLR:SELECT CONCAT(a.n,b.n,c.n,d.n), REPEAT('y',40) FROM digits a, digits b, digits c, digits d ORDER BY 1",
        &format!("[1,[{}]]", rows.join(",")),
    );
    let rows: Vec<String> = (0..1000)
        .map(|i| format!("[{i:03},{},\"\"]", i / 100))
        .collect();
    check("0:CUSTOM:RowsPrep", &format!("[1,[{}]]", rows.join(",")));

    // A further result set behind a large one.
    let _ = call(ext, "0:SQLR:DROP PROCEDURE IF EXISTS big_test");
    let _ = call(
        ext,
        "0:SQLR:CREATE PROCEDURE big_test() BEGIN SELECT REPEAT('x',100000); SELECT 7; SELECT 8; END",
    );
    let expected = format!("[1,[[{}],[7],[8]]]", "x".repeat(100_000));
    check("0:SQLR:CALL big_test()", &expected);

    // A row rejected while large rows are still coming in: the rest must be
    // skipped, or the next call reads them as its own result.
    for name in ["RejectedRowText", "RejectedRowPrep"] {
        for _ in 0..3 {
            check(
                &format!("0:CUSTOM:{name}"),
                "[0,\"Error extDB3Exception Exception\"]",
            );
            check("0:SQLR:SELECT 1", "[1,[[1]]]");
        }
    }
    check(
        "0:SQLR:SELECT no_such_column",
        "[0,\"Error MariaDBQueryException Exception\"]",
    );

    // Different results on all workers at once: buffers must never mix.
    let jobs: Vec<(String, String)> = (0..200)
        .map(|i| {
            let (c, n) = ((b'a' + (i % 26) as u8) as char, 1 + (i * 997) % 90_000);
            let handle = call(ext, &format!("2:SQLR:SELECT REPEAT('{c}',{n}), {i}"));
            let id = handle
                .trim_start_matches("[2,\"")
                .trim_end_matches("\"]")
                .to_string();
            let expected = format!("[1,[[{},{i}]]]", c.to_string().repeat(n));
            (id, expected)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    for (id, expected) in &jobs {
        let poll = format!("4:{id}");
        let got = loop {
            let got = call_small(ext, &poll, NO_LIMIT);
            if got != b"[3]" {
                break got;
            }
            assert!(Instant::now() < deadline, "job {id} never finished");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(got == expected.as_bytes(), "job {id}: {} bytes", got.len());
    }
}

fn kill_recovery(root: &Ext, user: &str) {
    // Find one of the test user's connections and KILL it; the next call
    // through that pool must succeed (dead conn discarded / replaced).
    let r = try_sql(
        root,
        &format!("SELECT id FROM information_schema.processlist WHERE user='{user}' LIMIT 1"),
    );
    let digits: String = r
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        eprintln!("kill_recovery: no pooled connection found for {user}, skipping ({r})");
        return;
    }
    let _ = try_sql(root, &format!("KILL {digits}"));
    eprintln!("kill_recovery: killed connection {digits} of {user}");
}

#[test]
#[ignore = "requires a live MySQL/MariaDB server (see docker-compose.yml)"]
fn full_matrix() {
    if std::env::var_os("EXTDB_TEST_DB").is_none() {
        eprintln!("EXTDB_TEST_DB not set; skipping integration matrix");
        return;
    }
    let (root, root_dir, is_mariadb) = setup_root_ext();
    eprintln!("server mariadb={is_mariadb}");

    let _ = try_sql(&root, "CREATE DATABASE IF NOT EXISTS extdbtest");

    // --- caching_sha2_password (MySQL only; MariaDB lacks the plugin) ---
    let sha2_created = if !is_mariadb {
        let r = try_sql(
            &root,
            "CREATE USER 'extdb_sha2'@'%' IDENTIFIED WITH caching_sha2_password BY 'sha2pw'",
        );
        eprintln!("create caching_sha2 user: {r}");
        r.starts_with("[1,")
    } else {
        false
    };
    if sha2_created {
        let _ = try_sql(&root, "GRANT ALL ON extdbtest.* TO 'extdb_sha2'@'%'");
        user_case("sha2", "extdb_sha2", "sha2pw", true);
    } else {
        eprintln!(
            "skipping caching_sha2_password case (server={})",
            if is_mariadb {
                "MariaDB"
            } else {
                "create failed"
            }
        );
    }

    // --- mysql_native_password ---
    let native_created = {
        let attempts = [
            "CREATE USER 'extdb_native'@'%' IDENTIFIED WITH mysql_native_password BY 'nativepw'",
            "CREATE USER 'extdb_native'@'%' IDENTIFIED BY 'nativepw'",
        ];
        let mut ok = false;
        for sql in attempts {
            let r = try_sql(&root, sql);
            if r.starts_with("[1,") {
                ok = true;
                break;
            }
        }
        ok
    };
    if native_created {
        let _ = try_sql(&root, "GRANT ALL ON extdbtest.* TO 'extdb_native'@'%'");
        // MySQL 8.4 disables the plugin by default; if login fails there,
        // the ADD_DATABASE inside user_case would panic — probe first with
        // a throwaway ext and skip cleanly on failure.
        let (probe, probe_dir) = make_ext("nativeprobe", "extdb_native", "nativepw", "extdbtest");
        let added = call(&probe, "9:ADD_DATABASE:TestDB");
        cleanup(probe, &probe_dir);
        if added == "[1]" {
            user_case("native", "extdb_native", "nativepw", false);
        } else {
            eprintln!(
                "skipping mysql_native_password login (plugin disabled on this server?): {added}"
            );
        }
    } else {
        eprintln!("skipping mysql_native_password case (create failed)");
    }

    // --- MariaDB ed25519 ---
    if is_mariadb {
        let attempts = [
            "CREATE USER 'extdb_ed'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('edpw')",
            "CREATE USER 'extdb_ed'@'%' IDENTIFIED VIA ed25519 USING 'edpw'",
        ];
        let mut ok = false;
        for sql in attempts {
            let r = try_sql(&root, sql);
            eprintln!("create ed25519 user ({sql}): {r}");
            if r.starts_with("[1,") {
                ok = true;
                break;
            }
        }
        if ok {
            let _ = try_sql(&root, "GRANT ALL ON extdbtest.* TO 'extdb_ed'@'%'");
            user_case("ed25519", "extdb_ed", "edpw", false);
        } else {
            eprintln!("skipping ed25519 case (create failed on all forms)");
        }
    }

    // --- Connection-kill recovery (native user pool, if present) ---
    // user_case already dropped its own ext; verify recovery generically:
    // connect as native (if login worked), kill pooled conns, then query.
    let (probe, probe_dir) = make_ext("killprobe", "extdb_native", "nativepw", "extdbtest");
    if call(&probe, "9:ADD_DATABASE:TestDB") == "[1]"
        && call(&probe, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:SQLR") == "[1]"
    {
        assert_eq!(call(&probe, "0:SQLR:SELECT 1"), "[1,[[1]]]");
        kill_recovery(&root, "extdb_native");
        // The very first call after the connection died must succeed: it is
        // repeated on a new connection.
        {
            let r = call(&probe, "2:SQLR:SELECT 1");
            assert!(r.starts_with("[2,\""), "async after KILL: {r}");
            let id = r
                .trim_start_matches("[2,\"")
                .trim_end_matches("\"]")
                .to_string();
            let mut out = String::new();
            for _ in 0..100 {
                out = call(&probe, &format!("4:{id}"));
                if out != "[3]" {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(out, "[1,[[1]]]", "first pooled query after KILL");
        }
    }
    cleanup(probe, &probe_dir);

    cleanup(root, &root_dir);
}

#[test]
#[ignore = "requires a live MySQL/MariaDB server (see docker-compose.yml)"]
fn slow_query_log_end_to_end() {
    if std::env::var_os("EXTDB_TEST_DB").is_none() {
        eprintln!("EXTDB_TEST_DB not set; skipping slow-query-log test");
        return;
    }
    let (ext, dir) = make_ext_slow_log("slowlog");
    assert!(ext.info().slow_query_log, "Slow Query Log opt-in parsed");
    assert_eq!(call(&ext, "9:ADD_DATABASE:TestDB"), "[1]");
    assert_eq!(call(&ext, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:SQLR"), "[1]");

    // Baseline: >64 fast statements form the global typical time.
    for _ in 0..80 {
        assert_eq!(call(&ext, "0:SQLR:SELECT 1"), "[1,[[1]]]");
    }

    // Raw SQL path: a 200ms sleep is a very-slow outlier vs ~sub-ms typical.
    let r = call(&ext, "0:SQLR:SELECT SLEEP(0.2)");
    assert!(r.starts_with("[1,"), "sleep result: {r}");

    // SQL_CUSTOM text + prepared paths (labels use the ini template).
    let custom_dir = dir.join("sql_custom");
    std::fs::create_dir_all(&custom_dir).unwrap();
    std::fs::write(
        custom_dir.join("sleep.ini"),
        "[Default]\nVersion = 1\n\n\
         [SleepPrep]\nSQL1_1 = SELECT SLEEP(?)\nSQL1_INPUTS = 1\nOUTPUT =\nPrepared Statement = true\n\n\
         [SleepText]\nSQL1_1 = SELECT SLEEP($CUSTOM_1$)\nSQL1_INPUTS = string-1\nOUTPUT =\nPrepared Statement = false\n",
    )
    .unwrap();
    assert_eq!(
        call(
            &ext,
            "9:ADD_DATABASE_PROTOCOL:TestDB:SQL_CUSTOM:CUSTOM:sleep.ini"
        ),
        "[1]"
    );
    assert!(call(&ext, "0:CUSTOM:SleepText:0.2").starts_with("[1,"));
    assert!(call(&ext, "0:CUSTOM:SleepPrep:0.2").starts_with("[1,"));

    ext.stop();
    let logs = read_all_logs(&dir);
    let slow_lines: Vec<&str> = logs.lines().filter(|l| l.contains("SlowQuery[")).collect();
    assert!(
        slow_lines.iter().any(|l| l.contains("SlowQuery[very-slow]")
            && l.contains("duration=")
            && l.contains("typical=")
            && l.contains("stmt=\"SQL: SELECT SLEEP(0.2)\"")),
        "raw SQL slow line missing; lines={slow_lines:?}\nlogs:\n{logs}"
    );
    assert!(
        slow_lines
            .iter()
            .any(|l| l.contains("SQL_CUSTOM SleepText#1 (text): SELECT SLEEP($CUSTOM_1$)")),
        "text slow line missing; lines={slow_lines:?}"
    );
    assert!(
        slow_lines
            .iter()
            .any(|l| l.contains("SQL_CUSTOM SleepPrep#1 (prepared): SELECT SLEEP(?)")),
        "prepared slow line missing; lines={slow_lines:?}"
    );
    cleanup(ext, &dir);
}
