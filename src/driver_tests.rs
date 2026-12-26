/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Tests of our patches to the vendored driver crates. They live here
//! because `cargo test` does not run the tests of path dependencies.

use crate::format::{append_sql_cell, format_sql_cell};
use mysql::consts::{ColumnFlags, ColumnType};
use mysql::{Column, RawCell, RawRow, Value};
use mysql_common::io::ParseBuf;
use mysql_common::packets::HandshakePacket;
use mysql_common::proto::sync_framed::MySyncFramed;
use std::io::{ErrorKind, Read, Write};

const SMALL: usize = 8 * 1024;
const LARGE: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Raw rows
// ---------------------------------------------------------------------------

fn columns(types: &[ColumnType]) -> Vec<Column> {
    types.iter().map(|t| Column::new(*t)).collect()
}

/// Appends a length-encoded string.
fn put_str(out: &mut Vec<u8>, s: &[u8]) {
    match s.len() {
        n @ 0..=250 => out.push(n as u8),
        n @ 251..=0xffff => {
            out.push(0xfc);
            out.extend_from_slice(&(n as u16).to_le_bytes());
        }
        n => {
            out.push(0xfd);
            out.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
        }
    }
    out.extend_from_slice(s);
}

fn cells(row: RawRow<'_>) -> Vec<RawCell<'_>> {
    row.map(|cell| cell.unwrap().1).collect()
}

#[test]
fn text_row_cells() {
    use ColumnType::*;
    let cols = columns(&[
        MYSQL_TYPE_LONG,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_BLOB,
        MYSQL_TYPE_BLOB,
        MYSQL_TYPE_VAR_STRING,
    ]);
    // Lengths on both sides of each length encoding.
    let (long, longer) = (vec![b'a'; 251], vec![b'b'; 70_000]);
    let mut packet = Vec::new();
    put_str(&mut packet, b"-42");
    packet.push(0xfb); // NULL
    put_str(&mut packet, b"");
    put_str(&mut packet, &long);
    put_str(&mut packet, &longer);
    put_str(&mut packet, "héllo".as_bytes());

    let row = RawRow::text(&cols, &packet);
    let types: Vec<ColumnType> = row.clone().map(|cell| cell.unwrap().0).collect();
    assert_eq!(types[..2], [MYSQL_TYPE_LONG, MYSQL_TYPE_VAR_STRING]);
    assert_eq!(
        cells(row),
        [
            RawCell::Bytes(b"-42"),
            RawCell::Null,
            RawCell::Bytes(b""),
            RawCell::Bytes(&long),
            RawCell::Bytes(&longer),
            RawCell::Bytes("héllo".as_bytes()),
        ]
    );
}

#[test]
fn binary_row_cells() {
    use ColumnType::*;
    let mut cols = columns(&[
        MYSQL_TYPE_LONG,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_LONGLONG,
        MYSQL_TYPE_DOUBLE,
        MYSQL_TYPE_DATETIME,
        MYSQL_TYPE_TIME,
        MYSQL_TYPE_TINY,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_FLOAT,
    ]);
    cols[2] = Column::new(MYSQL_TYPE_LONGLONG).with_flags(ColumnFlags::UNSIGNED_FLAG);
    // Header, then the NULL bitmap, which starts at bit 2: columns 1 and 7.
    let mut packet = vec![0x00, 1 << 3, 1 << 1];
    packet.extend_from_slice(&(-7i32).to_le_bytes());
    packet.extend_from_slice(&u64::MAX.to_le_bytes());
    packet.extend_from_slice(&1.5f64.to_le_bytes());
    packet.extend_from_slice(&[7, 0xe8, 0x07, 2, 29, 1, 2, 3]);
    packet.extend_from_slice(&[8, 1, 34, 0, 0, 0, 22, 59, 58]);
    packet.push(0xff);
    packet.extend_from_slice(&0.25f32.to_le_bytes());

    let row = RawRow::binary(&cols, &packet).unwrap();
    assert_eq!(
        cells(row),
        [
            RawCell::Int(-7),
            RawCell::Null,
            RawCell::UInt(u64::MAX),
            RawCell::Double(1.5),
            RawCell::Date(2024, 2, 29, 1, 2, 3),
            RawCell::Time(true, 34, 22, 59, 58),
            RawCell::Int(-1),
            RawCell::Null,
            RawCell::Float(0.25),
        ]
    );
}

#[test]
fn truncated_rows_are_errors() {
    use ColumnType::*;
    let cols = columns(&[MYSQL_TYPE_VAR_STRING, MYSQL_TYPE_LONG]);
    let mut text = Vec::new();
    put_str(&mut text, b"hello");
    put_str(&mut text, b"12");
    let mut binary = vec![0x00, 0x00];
    put_str(&mut binary, b"hello");
    binary.extend_from_slice(&12i32.to_le_bytes());

    let read_all = |row: RawRow<'_>| row.map(|c| c.map(drop)).collect::<Result<Vec<_>, _>>();
    assert_eq!(read_all(RawRow::text(&cols, &text)).unwrap().len(), 2);
    let row = RawRow::binary(&cols, &binary).unwrap();
    assert_eq!(read_all(row).unwrap().len(), 2);
    for n in 0..text.len() {
        let e = read_all(RawRow::text(&cols, &text[..n])).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnexpectedEof, "text {n}");
    }
    for n in 0..binary.len() {
        let result = RawRow::binary(&cols, &binary[..n]).and_then(read_all);
        assert_eq!(
            result.unwrap_err().kind(),
            ErrorKind::UnexpectedEof,
            "binary {n}"
        );
    }
}

/// A borrowed cell must be formatted exactly like the owned driver value.
#[test]
fn raw_cells_format_like_values() {
    use ColumnType::*;
    let text: [(ColumnType, &[u8]); 9] = [
        (MYSQL_TYPE_DATE, b"2024-02-29"),
        (MYSQL_TYPE_DATE, b"0000-00-00"),
        (MYSQL_TYPE_DATETIME, b"2024-02-29 01:02:03"),
        (MYSQL_TYPE_TIME, b"-838:59:59"),
        (MYSQL_TYPE_FLOAT, b"1.5"),
        (MYSQL_TYPE_NEWDECIMAL, b"123.4500"),
        (MYSQL_TYPE_VAR_STRING, b"a\"b"),
        (MYSQL_TYPE_VAR_STRING, b""),
        (MYSQL_TYPE_BIT, b"\0"),
    ];
    for (col, bytes) in text {
        let cols = columns(&[col]);
        let mut packet = Vec::new();
        put_str(&mut packet, bytes);
        for mode in 0..=2 {
            let (col, cell) = RawRow::text(&cols, &packet).next().unwrap().unwrap();
            let mut out = Vec::new();
            append_sql_cell(&mut out, col, cell, mode, false);
            let value = Value::Bytes(bytes.to_vec());
            assert_eq!(out, format_sql_cell(col, &value, mode, false), "{col:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// Stream buffering
// ---------------------------------------------------------------------------

/// Server side of a connection: hands out `data`, at most `chunk` bytes per
/// read, and records how much each read asked for.
struct Server {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
    asked: Vec<usize>,
    seq: u8,
}

impl Server {
    fn new(chunk: usize) -> Server {
        Server {
            data: Vec::new(),
            pos: 0,
            chunk,
            asked: Vec::new(),
            seq: 0,
        }
    }

    fn packet(&mut self, payload: &[u8]) {
        let header = (payload.len() as u32).to_le_bytes();
        self.data.extend_from_slice(&header[..3]);
        self.data.push(self.seq);
        self.data.extend_from_slice(payload);
        self.seq = self.seq.wrapping_add(1);
    }
}

impl Read for Server {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.asked.push(buf.len());
        let n = buf.len().min(self.chunk).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for Server {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn next(stream: &mut MySyncFramed<Server>) -> Vec<u8> {
    let mut packet = Vec::new();
    assert!(stream.next_packet(&mut packet).unwrap());
    packet
}

/// Sends `count` packets of 1000 bytes and reads them back.
fn transfer(stream: &mut MySyncFramed<Server>, count: usize) {
    for i in 0..count {
        stream.get_mut().packet(&[i as u8; 1000]);
    }
    for i in 0..count {
        assert_eq!(next(stream), [i as u8; 1000], "packet {i}");
    }
}

#[test]
fn packets_survive_every_buffer_boundary() {
    let sizes: Vec<usize> = [1, 0, 4, 300]
        .into_iter()
        .chain(SMALL - 10..SMALL + 10)
        .chain([3, LARGE - 5, LARGE - 4, LARGE - 3, LARGE, LARGE + 1])
        .chain([300_000, 1, 2 * LARGE, 0, 17])
        .collect();
    for chunk in [1, 7, 1000, SMALL - 1, SMALL, 2 * SMALL, LARGE, usize::MAX] {
        let mut stream = MySyncFramed::new(Server::new(chunk));
        for (i, size) in sizes.iter().enumerate() {
            stream.get_mut().packet(&vec![i as u8; *size]);
        }
        for (i, size) in sizes.iter().enumerate() {
            let packet = next(&mut stream);
            assert_eq!(packet.len(), *size, "chunk {chunk}, packet {i}");
            assert!(packet.iter().all(|b| *b == i as u8));
            if i % 5 == 0 {
                // Must not lose packets that are already buffered.
                stream.end_of_result();
            }
        }
    }
}

/// Rows are read from the buffer in place where possible; the caller falls
/// back to `next_packet` for everything else.
#[test]
fn buffered_and_copied_packets_mix() {
    let sizes: Vec<usize> = [5, 0, 300]
        .into_iter()
        .chain(SMALL - 10..SMALL + 10)
        .chain([1, LARGE - 4, LARGE, LARGE + 1, 2, 300_000, 0, 17])
        .chain([100; 300]) // sequence id wraps around
        .collect();
    for chunk in [1, 7, 1000, SMALL, LARGE, usize::MAX] {
        for every in [1, 2, 3] {
            let mut stream = MySyncFramed::new(Server::new(chunk));
            for (i, size) in sizes.iter().enumerate() {
                stream.get_mut().packet(&vec![i as u8; *size]);
            }
            let mut in_place = 0;
            for (i, size) in sizes.iter().enumerate() {
                let expected = vec![i as u8; *size];
                let buffered = stream.buffered_packet().map(<[u8]>::to_vec);
                match buffered {
                    Some(packet) if i % every == 0 => {
                        assert!(packet == expected, "chunk {chunk}, packet {i}");
                        stream.consume_buffered(packet.len());
                        in_place += 1;
                    }
                    // Looking at a packet must not consume it.
                    _ => assert!(next(&mut stream) == expected, "chunk {chunk}, packet {i}"),
                }
            }
            assert!(stream.buffered_packet().is_none());
            assert!(chunk < SMALL || in_place > 50, "{in_place}");
        }
    }
}

/// The version decides how a connection is set up and reset.
#[test]
fn server_versions() {
    type Version = Option<(u16, u16, u16)>;
    let cases: [(&str, Version, Version); 12] = [
        ("8.4.3", Some((8, 4, 3)), None),
        ("9.7.4-log", Some((9, 7, 4)), None),
        ("5.7.44-0ubuntu0.18.04.1", Some((5, 7, 44)), None),
        ("5.5.5-10.1.29-MariaDB", Some((5, 5, 5)), Some((10, 1, 29))),
        (
            "5.5.5-10.11.6-MariaDB-log",
            Some((5, 5, 5)),
            Some((10, 11, 6)),
        ),
        ("11.4.2-MariaDB-ubu2404", Some((11, 4, 2)), Some((11, 4, 2))),
        ("8.0.36-28", Some((8, 0, 36)), None),
        ("8.0.1234", Some((8, 0, 123)), None),
        ("8.0", None, None),
        ("8.0.", None, None),
        ("100.1.1", None, None),
        ("", None, None),
    ];
    for (text, server, mariadb) in cases {
        let mut packet = vec![0x0a];
        packet.extend_from_slice(text.as_bytes());
        packet.extend_from_slice(&[0, 1, 0, 0, 0]); // end of text, connection id
        packet.extend_from_slice(&[b'x'; 8]); // scramble
        packet.extend_from_slice(&[0; 32]); // no capabilities
        let packet: HandshakePacket<'_> = ParseBuf(&packet).parse(()).unwrap();
        assert_eq!(packet.server_version_parsed(), server, "{text}");
        assert_eq!(packet.maria_db_server_version_parsed(), mariadb, "{text}");
    }
}

/// The key a MySQL 8+ server sends for `caching_sha2_password` logins.
#[test]
fn server_public_keys() {
    use mysql_common::crypto::der::{pem_to_der, PubKeyFileType};
    let key = |kind: &str, body: &str| {
        format!("-----BEGIN {kind}-----\n{body}\n-----END {kind}-----\n").into_bytes()
    };
    let pkcs8 = key("PUBLIC KEY", "AQID\r\nBAUG");
    assert_eq!(
        pem_to_der(&pkcs8),
        (vec![1, 2, 3, 4, 5, 6], PubKeyFileType::Pkcs8)
    );
    let pkcs1 = key("RSA PUBLIC KEY", "AQID");
    assert_eq!(pem_to_der(&pkcs1), (vec![1, 2, 3], PubKeyFileType::Pkcs1));
    // Text around the key, and an unfinished one before it.
    let mut noisy = b"\x01-----BEGIN PUBLIC KEY-----AAAA-----BEGIN".to_vec();
    noisy.extend_from_slice(&pkcs8);
    noisy.push(0);
    assert_eq!(pem_to_der(&noisy).0, [1, 2, 3, 4, 5, 6]);
}

/// There is no second buffer behind the framed stream: a read that asks for
/// a few bytes would cost a system call for next to nothing.
#[test]
fn reads_never_ask_for_a_few_bytes() {
    for chunk in [700, 1460, SMALL - 1, 9000] {
        let mut stream = MySyncFramed::new(Server::new(chunk));
        transfer(&mut stream, 300);
        let asked = &stream.get_ref().asked;
        assert!(asked.iter().all(|n| *n >= 1024), "chunk {chunk}: {asked:?}");
        let least = (300 * 1004usize).div_ceil(chunk);
        assert!(
            asked.len() <= least + least / 3 + 2,
            "chunk {chunk}: {}",
            asked.len()
        );
    }
}

#[test]
fn only_complete_packets_in_sequence_are_read_in_place() {
    let mut stream = MySyncFramed::new(Server::new(usize::MAX));
    stream.get_mut().packet(b"first");
    stream.get_mut().packet(b"second");
    assert!(stream.buffered_packet().is_none(), "nothing was read yet");
    assert_eq!(next(&mut stream), b"first");
    assert_eq!(stream.buffered_packet(), Some(&b"second"[..]));
    // Out of sequence: left to `next_packet`, which reports it.
    stream.codec_mut().reset_seq_id();
    assert!(stream.buffered_packet().is_none());
    assert!(stream.next_packet(&mut Vec::new()).is_err());
}

/// Every result set brings one definition per column.
#[test]
fn column_definitions_are_small_and_skip_the_names() {
    assert!(std::mem::size_of::<Column>() <= 24);
    let mut packet = b"\x03def".to_vec();
    for name in ["schema", "table", "org_table", "", "org_name"] {
        put_str(&mut packet, name.as_bytes());
    }
    // length, charset 33, 255 bytes, VAR_STRING, NOT_NULL, 0 decimals, filler
    packet.extend_from_slice(&[0x0c, 33, 0, 255, 0, 0, 0, 0xfd, 1, 0, 0, 0, 0]);
    let column: Column = ParseBuf(&packet).parse(()).unwrap();
    assert_eq!(column.column_type(), ColumnType::MYSQL_TYPE_VAR_STRING);
    assert_eq!(column.flags().bits(), 1);
    assert_eq!((column.character_set(), column.column_length()), (33, 255));
    assert_eq!(column.org_name_ref(), b"");
    for len in 0..packet.len() {
        assert!(
            ParseBuf(&packet[..len]).parse::<Column>(()).is_err(),
            "{len}"
        );
    }
}

#[test]
fn small_results_keep_the_small_buffer() {
    let mut stream = MySyncFramed::new(Server::new(usize::MAX));
    for _ in 0..50 {
        transfer(&mut stream, 3);
        stream.end_of_result();
    }
    // One read per result, never more than the small buffer.
    let asked = &stream.get_ref().asked;
    assert_eq!(asked.len(), 50);
    assert!(asked.iter().all(|n| *n <= SMALL), "{asked:?}");
}

#[test]
fn large_results_use_large_reads_until_they_end() {
    let mut stream = MySyncFramed::new(Server::new(usize::MAX));
    transfer(&mut stream, 400);
    let asked = std::mem::take(&mut stream.get_mut().asked);
    assert!(asked[0] <= SMALL, "{asked:?}");
    // 64 KiB less what is left over from the first read.
    assert!(asked[1] > LARGE / 2, "{asked:?}");
    // 400 KB took about 50 reads of 8 KiB before.
    assert!(asked.len() <= 16, "{asked:?}");

    stream.end_of_result();
    transfer(&mut stream, 3);
    let asked = std::mem::take(&mut stream.get_mut().asked);
    assert!(asked.iter().all(|n| *n <= SMALL), "{asked:?}");
}

/// A result that ends in an error has no terminator packet; the next
/// command then resets the buffer.
#[test]
fn next_command_resets_the_buffer() {
    let mut stream = MySyncFramed::new(Server::new(usize::MAX));
    transfer(&mut stream, 100);
    stream.codec_mut().reset_seq_id();
    stream.send(&mut &b"\x03SELECT 1"[..]).unwrap();
    let server = stream.get_mut();
    server.seq = 1;
    server.asked.clear();
    transfer(&mut stream, 3);
    let asked = &stream.get_ref().asked;
    assert!(asked.iter().all(|n| *n <= SMALL), "{asked:?}");
}
