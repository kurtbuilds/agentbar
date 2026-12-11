//! Minimal protobuf wire-format reader (no schema, no codegen).
//!
//! Ported from tokscale (MIT): the `ProtoReader` / `*_field` helpers in
//! `crates/tokscale-core/src/sessions/antigravity_cli.rs`.
//!
//! Antigravity stores usage as protobuf blobs; we only need a handful of
//! fields, so this reads the wire format directly. Every function is total:
//! malformed, truncated or hostile input ends iteration (or yields `None`)
//! and never panics or reads out of bounds.

/// One field value, borrowed from the input buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire<'a> {
    /// Wire type 0.
    Varint(u64),
    /// Wire type 1, little-endian.
    Fixed64(u64),
    /// Wire type 2: sub-message, string or bytes.
    Len(&'a [u8]),
    /// Wire type 5, little-endian.
    Fixed32(u32),
}

/// Decode a base-128 varint at `*pos`, advancing it. `None` if the buffer
/// ends mid-varint or the value needs more than 64 bits (over 10 bytes).
pub fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// Iterator over the `(field_number, value)` pairs of one message, in wire
/// order. It stops at the end of the buffer or at the first malformed field
/// (truncated value, field number 0, or the deprecated group wire types 3/4),
/// since there is no way to resynchronize after that.
#[derive(Debug, Clone)]
pub struct Fields<'a> {
    buf: &'a [u8],
    pos: usize,
    malformed: bool,
}

impl<'a> Fields<'a> {
    pub fn new(buf: &'a [u8]) -> Fields<'a> {
        Fields {
            buf,
            pos: 0,
            malformed: false,
        }
    }

    /// True if iteration stopped on malformed input rather than at the end.
    pub fn malformed(&self) -> bool {
        self.malformed
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len())?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Some(bytes)
    }

    fn read_field(&mut self) -> Option<(u64, Wire<'a>)> {
        let tag = read_varint(self.buf, &mut self.pos)?;
        let field = tag >> 3;
        if field == 0 {
            return None;
        }
        let wire = match tag & 0x7 {
            0 => Wire::Varint(read_varint(self.buf, &mut self.pos)?),
            1 => Wire::Fixed64(u64::from_le_bytes(self.take(8)?.try_into().ok()?)),
            2 => {
                let len = usize::try_from(read_varint(self.buf, &mut self.pos)?).ok()?;
                Wire::Len(self.take(len)?)
            }
            5 => Wire::Fixed32(u32::from_le_bytes(self.take(4)?.try_into().ok()?)),
            _ => return None,
        };
        Some((field, wire))
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Wire<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.malformed || self.pos >= self.buf.len() {
            return None;
        }
        let item = self.read_field();
        if item.is_none() {
            self.malformed = true;
        }
        item
    }
}

/// Iterate the fields of `buf`.
pub fn fields(buf: &[u8]) -> Fields<'_> {
    Fields::new(buf)
}

// Repeated occurrences of a non-repeated field follow proto3 semantics:
// scalars (varints, fixed64, strings) take the **last** value on the wire;
// embedded messages are merged by real decoders, and `message_field` returns
// the first occurrence (Antigravity never repeats them). `*_values` return
// every occurrence, for genuinely repeated (unpacked) fields.

/// Every (unpacked) varint value of `field`, in wire order.
pub fn varint_values(buf: &[u8], field: u64) -> impl Iterator<Item = u64> + '_ {
    fields(buf).filter_map(move |(f, w)| match w {
        Wire::Varint(v) if f == field => Some(v),
        _ => None,
    })
}

/// Every length-delimited value of `field`, in wire order.
pub fn len_values(buf: &[u8], field: u64) -> impl Iterator<Item = &[u8]> + '_ {
    fields(buf).filter_map(move |(f, w)| match w {
        Wire::Len(b) if f == field => Some(b),
        _ => None,
    })
}

/// Varint value of `field` (the last, if repeated).
pub fn varint_field(buf: &[u8], field: u64) -> Option<u64> {
    varint_values(buf, field).last()
}

/// `fixed64` value of `field` (the last, if repeated).
pub fn fixed64_field(buf: &[u8], field: u64) -> Option<u64> {
    fields(buf)
        .filter_map(|(f, w)| match w {
            Wire::Fixed64(v) if f == field => Some(v),
            _ => None,
        })
        .last()
}

/// First length-delimited value (sub-message, string or bytes) of `field`.
pub fn message_field(buf: &[u8], field: u64) -> Option<&[u8]> {
    len_values(buf, field).next()
}

/// String value of `field` (the last, if repeated), if it is valid UTF-8.
pub fn string_field(buf: &[u8], field: u64) -> Option<&str> {
    len_values(buf, field)
        .last()
        .and_then(|b| std::str::from_utf8(b).ok())
}

/// [`string_field`], treating a blank string as absent.
pub fn non_empty_string_field(buf: &[u8], field: u64) -> Option<&str> {
    string_field(buf, field).filter(|s| !s.trim().is_empty())
}

/// Test-only encoders, shared with the Antigravity parser's tests.
#[cfg(test)]
pub(crate) mod encode {
    pub fn varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    pub fn tag(field: u64, wire: u64) -> Vec<u8> {
        varint((field << 3) | wire)
    }

    pub fn varint_field(field: u64, v: u64) -> Vec<u8> {
        [tag(field, 0), varint(v)].concat()
    }

    pub fn len_field(field: u64, payload: &[u8]) -> Vec<u8> {
        [
            tag(field, 2),
            varint(payload.len() as u64),
            payload.to_vec(),
        ]
        .concat()
    }

    pub fn fixed64_field(field: u64, v: u64) -> Vec<u8> {
        [tag(field, 1), v.to_le_bytes().to_vec()].concat()
    }

    pub fn fixed32_field(field: u64, v: u32) -> Vec<u8> {
        [tag(field, 5), v.to_le_bytes().to_vec()].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::encode as e;
    use super::*;

    fn sample() -> Vec<u8> {
        let inner = [e::varint_field(1, 7), e::len_field(2, b"hi")].concat();
        [
            e::varint_field(1, 150),
            e::fixed64_field(2, 0x0102_0304_0506_0708),
            e::len_field(3, b"model-x"),
            e::fixed32_field(4, 0xdead_beef),
            e::len_field(5, &inner),
            e::varint_field(1, 99), // repeated scalar: last wins
            e::len_field(3, b"model-y"),
            e::len_field(5, &e::varint_field(1, 8)), // repeated message: first
            e::len_field(6, b"   "),
            e::len_field(7, &[0xff, 0xfe]),
        ]
        .concat()
    }

    #[test]
    fn varints() {
        for v in [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            let buf = e::varint(v);
            let mut pos = 0;
            assert_eq!(read_varint(&buf, &mut pos), Some(v));
            assert_eq!(pos, buf.len());
        }
        // 150 = 0x96 0x01 (the protobuf docs example)
        assert_eq!(read_varint(&[0x96, 0x01], &mut 0), Some(150));
        // Truncated mid-varint.
        assert_eq!(read_varint(&[0x96], &mut 0), None);
        // 11 continuation bytes: over 64 bits.
        assert_eq!(read_varint(&[0xff; 11], &mut 0), None);
        assert_eq!(read_varint(&[], &mut 0), None);
    }

    #[test]
    fn iterates_all_wire_types() {
        let buf = sample();
        let got: Vec<_> = fields(&buf).collect();
        assert_eq!(got.len(), 10);
        assert_eq!(got[0], (1, Wire::Varint(150)));
        assert_eq!(got[1], (2, Wire::Fixed64(0x0102_0304_0506_0708)));
        assert_eq!(got[2], (3, Wire::Len(b"model-x")));
        assert_eq!(got[3], (4, Wire::Fixed32(0xdead_beef)));
        let mut it = fields(&buf);
        it.by_ref().for_each(drop);
        assert!(!it.malformed());
    }

    #[test]
    fn field_helpers() {
        let buf = sample();
        assert_eq!(varint_field(&buf, 1), Some(99));
        assert_eq!(varint_values(&buf, 1).collect::<Vec<_>>(), [150, 99]);
        assert_eq!(fixed64_field(&buf, 2), Some(0x0102_0304_0506_0708));
        assert_eq!(string_field(&buf, 3), Some("model-y"));
        assert_eq!(
            len_values(&buf, 3).collect::<Vec<_>>(),
            [&b"model-x"[..], &b"model-y"[..]]
        );
        let inner = message_field(&buf, 5).unwrap();
        assert_eq!(varint_field(inner, 1), Some(7));
        assert_eq!(string_field(inner, 2), Some("hi"));
        // Wrong wire type for the field → absent.
        assert_eq!(varint_field(&buf, 3), None);
        assert_eq!(message_field(&buf, 1), None);
        // Missing field.
        assert_eq!(varint_field(&buf, 42), None);
        // Blank and non-UTF-8 strings.
        assert_eq!(string_field(&buf, 6), Some("   "));
        assert_eq!(non_empty_string_field(&buf, 6), None);
        assert_eq!(string_field(&buf, 7), None);
        assert!(message_field(&buf, 7).is_some());
    }

    #[test]
    fn every_truncation_is_safe() {
        let buf = sample();
        for cut in 0..buf.len() {
            let prefix = &buf[..cut];
            let n = fields(prefix).count();
            assert!(n <= 10);
            // Helpers never return data that wasn't fully present.
            if let Some(s) = message_field(prefix, 3) {
                assert_eq!(s, b"model-x");
            }
            if let Some(s) = string_field(prefix, 3) {
                assert!(s == "model-x" || s == "model-y");
            }
            let _ = varint_field(prefix, 1);
            let _ = fixed64_field(prefix, 2);
            let _ = string_field(prefix, 5);
        }
    }

    #[test]
    fn truncated_values_stop_iteration() {
        // Length says 10, only 3 bytes follow.
        let buf = [e::tag(1, 2), vec![10, b'a', b'b', b'c']].concat();
        let mut it = fields(&buf);
        assert_eq!(it.next(), None);
        assert!(it.malformed());
        // fixed64 with 7 bytes.
        let buf = [e::tag(1, 1), vec![0; 7]].concat();
        assert_eq!(fixed64_field(&buf, 1), None);
        // fixed32 with 3 bytes.
        let buf = [e::tag(1, 5), vec![0; 3]].concat();
        assert_eq!(fields(&buf).count(), 0);
        // A good field before the damage is still returned.
        let buf = [e::varint_field(1, 5), e::tag(2, 2), vec![200]].concat();
        assert_eq!(varint_field(&buf, 1), Some(5));
        assert_eq!(message_field(&buf, 2), None);
    }

    #[test]
    fn hostile_input_is_rejected() {
        // Huge length prefix (u64::MAX) must not overflow.
        let buf = [e::tag(1, 2), e::varint(u64::MAX)].concat();
        assert_eq!(message_field(&buf, 1), None);
        // Group wire types and field number 0 stop iteration.
        assert_eq!(fields(&e::tag(1, 3)).count(), 0);
        assert_eq!(fields(&e::tag(1, 4)).count(), 0);
        assert_eq!(fields(&e::varint_field(0, 1)).count(), 0);
        // Wire types 6 and 7 don't exist.
        assert_eq!(fields(&[0x0e, 0x00]).count(), 0);
        assert_eq!(fields(&[0x0f, 0x00]).count(), 0);
    }

    #[test]
    fn pseudo_random_bytes_never_panic() {
        // Deterministic xorshift so the test is reproducible.
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for len in 0..512 {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            for (_, w) in fields(&buf) {
                if let Wire::Len(b) = w {
                    let _ = fields(b).count();
                }
            }
            for f in 0..20 {
                let _ = varint_field(&buf, f);
                let _ = fixed64_field(&buf, f);
                let _ = message_field(&buf, f);
                let _ = string_field(&buf, f);
            }
        }
    }
}
