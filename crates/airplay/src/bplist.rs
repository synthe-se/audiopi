//! Apple binary property lists (`bplist00`), what AirPlay's RTSP bodies are made of.

use std::cell::Cell;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i128),
    Real(f64),
    Date(f64),
    Data(Vec<u8>),
    String(String),
    Uid(u64),
    Array(Vec<Self>),
    /// Insertion order is kept: it is the order written back.
    Dict(Vec<(String, Self)>),
}

impl Value {
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Dict(d) => d.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    #[must_use]
    pub const fn as_int(&self) -> Option<i128> {
        match *self {
            Self::Int(i) => Some(i),
            Self::Bool(b) => Some(b as i128),
            _ => None,
        }
    }
    #[must_use]
    pub fn as_u64(&self) -> Option<u64> {
        self.as_int().and_then(|i| u64::try_from(i).ok())
    }
    #[must_use]
    pub fn as_u32(&self) -> Option<u32> {
        self.as_int().and_then(|i| u32::try_from(i).ok())
    }
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }
    #[must_use]
    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Self::Data(d) => Some(d),
            _ => None,
        }
    }
    #[must_use]
    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}
impl From<Vec<u8>> for Value {
    fn from(d: Vec<u8>) -> Self {
        Self::Data(d)
    }
}
macro_rules! int_value {
    ($($t:ty),*) => { $(impl From<$t> for Value { fn from(i: $t) -> Self { Self::Int(i.into()) } })* };
}
int_value!(u8, u16, u32, u64, i32, i64);

/// `dict! { "a" => 1u8, "b" => "x" }`: a [`Value::Dict`], values converted with `From`.
#[macro_export]
macro_rules! dict {
    ($($k:expr => $v:expr),* $(,)?) => {
        $crate::bplist::Value::Dict(vec![$(($k.to_string(), $crate::bplist::Value::from($v))),*])
    };
}

#[derive(Debug, PartialEq, Eq)]
pub struct Error(&'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bplist: {}", self.0)
    }
}
impl std::error::Error for Error {}

const MAX_DEPTH: usize = 64;
/// Objects read from one document, shared ones counted each time they are reached: two
/// references to one array at every level would otherwise double the work at every level.
const MAX_OBJECTS: usize = 65_536;

fn be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |acc, &b| (acc << 8) | u64::from(b))
}

fn usize_of(v: u64) -> Result<usize, Error> {
    usize::try_from(v).map_err(|_| Error("size out of range"))
}

/// Parses a `bplist00` document.
///
/// # Errors
///
/// When `data` is not a well-formed binary plist: bad header or trailer, references or
/// lengths out of range, unknown object types, nesting deeper than 64, more than 65 536
/// objects.
pub fn parse(data: &[u8]) -> Result<Value, Error> {
    let (magic, rest) = data.split_at_checked(8).ok_or(Error("too short"))?;
    if magic != b"bplist00" || rest.len() < 32 {
        return Err(Error("not a bplist00"));
    }
    let t = &data[data.len() - 32..];
    let (offset_size, ref_size) = (usize::from(t[6]), usize::from(t[7]));
    let count = usize_of(be(&t[8..16]))?;
    let top = usize_of(be(&t[16..24]))?;
    let table = usize_of(be(&t[24..32]))?;
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) {
        return Err(Error("bad trailer"));
    }
    let table_bytes = count
        .checked_mul(offset_size)
        .and_then(|n| data.get(table..table.checked_add(n)?))
        .ok_or(Error("offset table out of range"))?;
    let offsets = table_bytes.chunks_exact(offset_size).map(|c| usize_of(be(c))).collect::<Result<_, _>>()?;
    Reader { data, offsets, ref_size, read: Cell::new(0) }.object(top, 0)
}

struct Reader<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
    ref_size: usize,
    /// Objects read so far
    read: Cell<usize>,
}

impl Reader<'_> {
    fn bytes(&self, at: usize, n: usize) -> Result<&[u8], Error> {
        self.data.get(at..at.checked_add(n).ok_or(Error("overflow"))?).ok_or(Error("truncated"))
    }

    fn byte(&self, at: usize) -> Result<u8, Error> {
        self.data.get(at).copied().ok_or(Error("truncated"))
    }

    /// A collection's or blob's length: the marker's low nibble, or an int object after it.
    fn length(&self, at: usize) -> Result<(usize, usize), Error> {
        let low = self.byte(at)? & 0x0F;
        if low != 0x0F {
            return Ok((usize::from(low), at + 1));
        }
        let marker = self.byte(at + 1)?;
        if marker >> 4 != 0x1 {
            return Err(Error("bad length"));
        }
        let n = 1usize << (marker & 0x0F);
        Ok((usize_of(be(self.bytes(at + 2, n)?))?, at + 2 + n))
    }

    fn refs(&self, at: usize, n: usize) -> Result<Vec<usize>, Error> {
        let b = self.bytes(at, n.checked_mul(self.ref_size).ok_or(Error("overflow"))?)?;
        b.chunks_exact(self.ref_size).map(|c| usize_of(be(c))).collect()
    }

    fn object(&self, idx: usize, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error("nested too deep"));
        }
        self.read.set(self.read.get() + 1);
        if self.read.get() > MAX_OBJECTS {
            return Err(Error("too many objects"));
        }
        let at = *self.offsets.get(idx).ok_or(Error("bad object reference"))?;
        let marker = self.byte(at)?;
        let fixed = |n: usize| self.bytes(at + 1, n);
        Ok(match marker >> 4 {
            0x0 => match marker {
                0x08 => Value::Bool(false),
                0x09 => Value::Bool(true),
                _ => return Err(Error("unsupported simple object")),
            },
            0x1 => {
                let b = fixed(1 << (marker & 0x0F))?;
                Value::Int(match b.len() {
                    1 | 2 | 4 => i128::from(be(b)),
                    8 => i128::from(i64::from_be_bytes(b.try_into().map_err(|_| Error("int"))?)),
                    16 => i128::from_be_bytes(b.try_into().map_err(|_| Error("int"))?),
                    _ => return Err(Error("bad int size")),
                })
            }
            0x2 => {
                let b = fixed(1 << (marker & 0x0F))?;
                Value::Real(match b.len() {
                    4 => f64::from(f32::from_be_bytes(b.try_into().map_err(|_| Error("real"))?)),
                    8 => f64::from_be_bytes(b.try_into().map_err(|_| Error("real"))?),
                    _ => return Err(Error("bad real size")),
                })
            }
            0x3 => Value::Date(f64::from_be_bytes(fixed(8)?.try_into().map_err(|_| Error("date"))?)),
            0x4 => {
                let (n, start) = self.length(at)?;
                Value::Data(self.bytes(start, n)?.to_vec())
            }
            0x5 => {
                let (n, start) = self.length(at)?;
                Value::String(String::from_utf8_lossy(self.bytes(start, n)?).into_owned())
            }
            0x6 => {
                let (n, start) = self.length(at)?;
                let b = self.bytes(start, n.checked_mul(2).ok_or(Error("overflow"))?)?;
                let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
                Value::String(String::from_utf16_lossy(&units))
            }
            0x8 => Value::Uid(be(fixed(usize::from(marker & 0x0F) + 1)?)),
            0xA => {
                let (n, start) = self.length(at)?;
                let items = self.refs(start, n)?;
                Value::Array(items.into_iter().map(|r| self.object(r, depth + 1)).collect::<Result<_, _>>()?)
            }
            0xD => {
                let (n, start) = self.length(at)?;
                let keys = self.refs(start, n)?;
                let vals = self.refs(start + n * self.ref_size, n)?;
                let mut d = Vec::with_capacity(n);
                for (k, v) in keys.into_iter().zip(vals) {
                    let Value::String(key) = self.object(k, depth + 1)? else {
                        return Err(Error("non-string dict key"));
                    };
                    d.push((key, self.object(v, depth + 1)?));
                }
                Value::Dict(d)
            }
            _ => return Err(Error("unknown object type")),
        })
    }
}

/// Serializes `v`, objects written depth-first with the top one first.
#[must_use]
pub fn write(v: &Value) -> Vec<u8> {
    fn count(v: &Value) -> usize {
        1 + match v {
            Value::Array(a) => a.iter().map(count).sum(),
            Value::Dict(d) => d.iter().map(|(_, v)| 1 + count(v)).sum(),
            _ => 0,
        }
    }
    let ref_size = width(count(v));
    let mut objects = Vec::new();
    flatten(v, &mut objects, ref_size);

    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for o in &objects {
        offsets.push(out.len());
        out.extend_from_slice(o);
    }
    let table = out.len();
    let offset_size = width(table);
    for off in offsets {
        out.extend_from_slice(&(off as u64).to_be_bytes()[8 - offset_size..]);
    }
    out.extend_from_slice(&[0; 6]);
    out.extend([offset_size, ref_size].map(|w| u8::try_from(w).unwrap_or(8)));
    out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes()); // the top object
    out.extend_from_slice(&(table as u64).to_be_bytes());
    out
}

/// Bytes needed to hold values up to `n`.
const fn width(n: usize) -> usize {
    match n as u64 {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFFFF_FFFF => 4,
        _ => 8,
    }
}

/// Writes `v` and then its children into `objects`; returns `v`'s index.
fn flatten(v: &Value, objects: &mut Vec<Vec<u8>>, ref_size: usize) -> usize {
    let idx = objects.len();
    objects.push(Vec::new());
    let mut o = Vec::new();
    let refs = |o: &mut Vec<u8>, children: Vec<usize>| {
        for r in children {
            o.extend_from_slice(&(r as u64).to_be_bytes()[8 - ref_size..]);
        }
    };
    match v {
        Value::Bool(b) => o.push(if *b { 0x09 } else { 0x08 }),
        Value::Int(i) => write_int(&mut o, *i),
        Value::Real(r) => {
            o.push(0x23);
            o.extend_from_slice(&r.to_be_bytes());
        }
        Value::Date(d) => {
            o.push(0x33);
            o.extend_from_slice(&d.to_be_bytes());
        }
        Value::Data(d) => {
            write_len(&mut o, 0x40, d.len());
            o.extend_from_slice(d);
        }
        Value::String(s) => write_string(&mut o, s),
        Value::Uid(u) => {
            o.push(0x87);
            o.extend_from_slice(&u.to_be_bytes());
        }
        Value::Array(a) => {
            write_len(&mut o, 0xA0, a.len());
            let children = a.iter().map(|c| flatten(c, objects, ref_size)).collect();
            refs(&mut o, children);
        }
        Value::Dict(d) => {
            write_len(&mut o, 0xD0, d.len());
            let keys = d.iter().map(|(k, _)| flatten(&Value::String(k.clone()), objects, ref_size));
            let mut children: Vec<usize> = keys.collect();
            children.extend(d.iter().map(|(_, c)| flatten(c, objects, ref_size)));
            refs(&mut o, children);
        }
    }
    objects[idx] = o;
    idx
}

fn write_int(o: &mut Vec<u8>, i: i128) {
    if let Ok(v) = u8::try_from(i) {
        o.push(0x10);
        o.push(v);
    } else if let Ok(v) = u16::try_from(i) {
        o.push(0x11);
        o.extend_from_slice(&v.to_be_bytes());
    } else if let Ok(v) = u32::try_from(i) {
        o.push(0x12);
        o.extend_from_slice(&v.to_be_bytes());
    } else if let Ok(v) = i64::try_from(i) {
        o.push(0x13);
        o.extend_from_slice(&v.to_be_bytes());
    } else {
        o.push(0x14);
        o.extend_from_slice(&i.to_be_bytes());
    }
}

fn write_len(o: &mut Vec<u8>, marker: u8, n: usize) {
    match u8::try_from(n) {
        Ok(small) if small < 0x0F => o.push(marker | small),
        _ => {
            o.push(marker | 0x0F);
            write_int(o, n as i128);
        }
    }
}

fn write_string(o: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        write_len(o, 0x50, s.len());
        o.extend_from_slice(s.as_bytes());
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        write_len(o, 0x60, units.len());
        o.extend(units.iter().flat_map(|u| u.to_be_bytes()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let v = dict! {
            "name" => "audiopi",
            "ünï" => "çà",
            "n" => -3i32,
            "big" => 1u64 << 40,
            "f" => Value::Real(1.5),
            "ok" => true,
            "d" => (0..40).collect::<Vec<u8>>(),
            "a" => Value::Array((0..20).map(Value::from).collect()),
            "nested" => dict! { "x" => 7u8 },
        };
        assert_eq!(parse(&write(&v)).expect("round trip"), v);
    }

    #[test]
    fn many_objects_use_wider_references() {
        let v = Value::Array((0..300u32).map(Value::from).collect());
        assert_eq!(parse(&write(&v)).expect("round trip"), v);
    }

    /// Twenty arrays, each holding the next one twice: a million objects from 80 bytes.
    #[test]
    fn shared_references_do_not_multiply() {
        let mut b = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for next in 1..=20u8 {
            offsets.push(u8::try_from(b.len()).unwrap_or(0));
            b.extend_from_slice(&[0xA2, next, next]);
        }
        offsets.push(u8::try_from(b.len()).unwrap_or(0));
        b.push(0x09);
        let table = b.len() as u64;
        b.extend_from_slice(&offsets);
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]); // offsets and references of one byte
        for word in [21, 0, table] {
            b.extend_from_slice(&word.to_be_bytes());
        }
        assert_eq!(parse(&b), Err(Error("too many objects")));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"bplist00").is_err());
        let mut b = write(&Value::from(1u8));
        let n = b.len();
        b[n - 9] = 0xFF; // the offset table pointer, far out
        assert!(parse(&b).is_err());
    }
}
