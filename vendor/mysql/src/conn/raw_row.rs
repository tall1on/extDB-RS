// extDB-RS patch: this file is not part of upstream `mysql`.
//
//! Rows as they arrive on the wire. Upstream copies every row into a `Row`
//! (one allocation for the row plus one per non-empty text cell); extDB-RS
//! formats cells straight into its reply, so it reads them borrowed from the
//! packet instead. See `ResultSet::for_each_raw_row`.

use mysql_common::{
    constants::ColumnType,
    io::ParseBuf,
    packets::{Column, NullBitmap},
    value::{BinValue, ServerSide, Value, ValueDeserializer},
};

use std::io;

/// One cell, borrowed from the row packet. Fractional seconds are dropped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RawCell<'a> {
    Null,
    Bytes(&'a [u8]),
    Int(i64),
    UInt(u64),
    Float(f32),
    Double(f64),
    /// year, month, day, hour, minute, second
    Date(u16, u8, u8, u8, u8, u8),
    /// is negative, days, hours, minutes, seconds
    Time(bool, u32, u8, u8, u8),
}

impl<'a> From<&'a Value> for RawCell<'a> {
    fn from(value: &'a Value) -> Self {
        match *value {
            Value::NULL => RawCell::Null,
            Value::Bytes(ref bytes) => RawCell::Bytes(bytes),
            Value::Int(x) => RawCell::Int(x),
            Value::UInt(x) => RawCell::UInt(x),
            Value::Float(x) => RawCell::Float(x),
            Value::Double(x) => RawCell::Double(x),
            Value::Date(y, mo, d, h, mi, s, _) => RawCell::Date(y, mo, d, h, mi, s),
            Value::Time(neg, d, h, m, s, _) => RawCell::Time(neg, d, h, m, s),
        }
    }
}

#[derive(Debug, Clone)]
enum Encoding<'a> {
    Text,
    Binary(NullBitmap<ServerSide, &'a [u8]>),
}

/// Iterator over the cells of one row packet, in column order.
#[derive(Debug, Clone)]
pub struct RawRow<'a> {
    columns: &'a [Column],
    index: usize,
    buf: ParseBuf<'a>,
    encoding: Encoding<'a>,
}

fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated row packet")
}

impl<'a> RawRow<'a> {
    /// Row of a text protocol result set.
    pub fn text(columns: &'a [Column], packet: &'a [u8]) -> Self {
        RawRow {
            columns,
            index: 0,
            buf: ParseBuf(packet),
            encoding: Encoding::Text,
        }
    }

    /// Row of a binary protocol (prepared statement) result set.
    pub fn binary(columns: &'a [Column], packet: &'a [u8]) -> io::Result<Self> {
        let mut buf = ParseBuf(packet);
        buf.checked_eat_u8().ok_or_else(truncated)?;
        let len = NullBitmap::<ServerSide, &[u8]>::bitmap_len(columns.len());
        let nulls = buf.checked_eat(len).ok_or_else(truncated)?;
        Ok(RawRow {
            columns,
            index: 0,
            buf,
            encoding: Encoding::Binary(NullBitmap::from_bytes(nulls)),
        })
    }

    #[inline]
    fn cell(&mut self, index: usize) -> io::Result<RawCell<'a>> {
        // Nearly every text cell: a length below 251 in one byte.
        if let (Encoding::Text, Some((&len, rest))) = (&self.encoding, self.buf.0.split_first()) {
            if len < 0xfb {
                let (bytes, rest) = rest.split_at_checked(len.into()).ok_or_else(truncated)?;
                self.buf.0 = rest;
                return Ok(RawCell::Bytes(bytes));
            }
        }
        self.other_cell(index)
    }

    fn other_cell(&mut self, index: usize) -> io::Result<RawCell<'a>> {
        let is_null = match self.encoding {
            Encoding::Text => {
                let is_null = *self.buf.0.first().ok_or_else(truncated)? == 0xfb;
                if is_null {
                    self.buf.skip(1);
                }
                is_null
            }
            Encoding::Binary(ref nulls) => nulls.is_null(index),
        };
        if is_null {
            return Ok(RawCell::Null);
        }
        let column = &self.columns[index];
        if matches!(self.encoding, Encoding::Text) || is_bytes(column.column_type()) {
            let bytes = self.buf.checked_eat_lenenc_str().ok_or_else(truncated)?;
            return Ok(RawCell::Bytes(bytes));
        }
        let ctx = (column.column_type(), column.flags());
        let value = self.buf.parse::<ValueDeserializer<BinValue>>(ctx)?.0;
        match value {
            // `is_bytes` covers every type that decodes to bytes.
            Value::Bytes(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected bytes value in binary row",
            )),
            Value::NULL => Ok(RawCell::Null),
            Value::Int(x) => Ok(RawCell::Int(x)),
            Value::UInt(x) => Ok(RawCell::UInt(x)),
            Value::Float(x) => Ok(RawCell::Float(x)),
            Value::Double(x) => Ok(RawCell::Double(x)),
            Value::Date(y, mo, d, h, mi, s, _) => Ok(RawCell::Date(y, mo, d, h, mi, s)),
            Value::Time(neg, d, h, m, s, _) => Ok(RawCell::Time(neg, d, h, m, s)),
        }
    }
}

impl<'a> Iterator for RawRow<'a> {
    type Item = io::Result<(ColumnType, RawCell<'a>)>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let index = self.index;
        let column_type = self.columns.get(index)?.column_type();
        self.index += 1;
        Some(self.cell(index).map(|cell| (column_type, cell)))
    }
}

/// Column types the binary protocol sends as length-encoded bytes (the same
/// list as in `Value::deserialize_bin`).
fn is_bytes(column_type: ColumnType) -> bool {
    use ColumnType::*;
    matches!(
        column_type,
        MYSQL_TYPE_STRING
            | MYSQL_TYPE_VAR_STRING
            | MYSQL_TYPE_BLOB
            | MYSQL_TYPE_TINY_BLOB
            | MYSQL_TYPE_MEDIUM_BLOB
            | MYSQL_TYPE_LONG_BLOB
            | MYSQL_TYPE_SET
            | MYSQL_TYPE_ENUM
            | MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_VARCHAR
            | MYSQL_TYPE_BIT
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_GEOMETRY
            | MYSQL_TYPE_VECTOR
            | MYSQL_TYPE_JSON
    )
}
