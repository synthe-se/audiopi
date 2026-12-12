//! TLV8, the pairing messages' encoding: type, length (≤ 255), value. A longer value is
//! split into consecutive items of the same type.

pub const METHOD: u8 = 0x00;
pub const SALT: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const PROOF: u8 = 0x04;
pub const STATE: u8 = 0x06;
pub const ERROR: u8 = 0x07;
pub const FLAGS: u8 = 0x13;

pub const ERROR_AUTHENTICATION: u8 = 0x02;
/// `FLAGS`: transient pairing (no keys stored, the fixed setup code)
pub const FLAG_TRANSIENT: u8 = 0x10;

pub struct Items(Vec<(u8, Vec<u8>)>);

impl Items {
    #[must_use]
    pub fn decode(mut data: &[u8]) -> Self {
        let mut items: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut continues = None;
        while let [t, n, rest @ ..] = data {
            let Some((v, next)) = rest.split_at_checked(usize::from(*n)) else { break };
            match items.last_mut() {
                Some((lt, lv)) if continues == Some(*t) && lt == t => lv.extend_from_slice(v),
                _ => items.push((*t, v.to_vec())),
            }
            // Only a full 255-byte item continues into the next one of its type.
            continues = (*n == u8::MAX).then_some(*t);
            data = next;
        }
        Self(items)
    }

    #[must_use]
    pub fn get(&self, t: u8) -> Option<&[u8]> {
        self.0.iter().find(|(it, _)| *it == t).map(|(_, v)| v.as_slice())
    }

    #[must_use]
    pub fn byte(&self, t: u8) -> Option<u8> {
        self.get(t)?.first().copied()
    }
}

#[must_use]
pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.iter().map(|(_, v)| v.len() + 2).sum());
    for &(t, v) in items {
        if v.is_empty() {
            out.extend_from_slice(&[t, 0]);
        }
        for chunk in v.chunks(255) {
            out.push(t);
            out.push(u8::try_from(chunk.len()).unwrap_or(u8::MAX));
            out.extend_from_slice(chunk);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_split_and_join() {
        let key = [7u8; 384];
        let items = Items::decode(&encode(&[(STATE, &[2]), (PUBLIC_KEY, &key), (SALT, &[1; 16])]));
        assert_eq!(items.byte(STATE), Some(2));
        assert_eq!(items.get(PUBLIC_KEY), Some(&key[..]));
        assert_eq!(items.get(SALT).map(<[u8]>::len), Some(16));
    }

    #[test]
    fn truncated_input_stops() {
        assert_eq!(Items::decode(&[STATE, 5, 1]).get(STATE), None);
    }
}
