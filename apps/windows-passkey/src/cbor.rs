//! Allocation-bounded definite CBOR. Unsupported CBOR forms never fall through.
use crate::{MAX_PACKET, Reject, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Value {
    Integer(i128),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    Bool(bool),
    Null,
}

struct Reader<'a> {
    bytes: &'a [u8],
    nodes: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.bytes.len() {
            return Err(Reject::Invalid);
        }
        let (part, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(part)
    }
    fn argument(&mut self, code: u8) -> Result<u64> {
        Ok(match code {
            0..=23 => u64::from(code),
            24 => u64::from(self.take(1)?[0]),
            25 => u64::from(u16::from_be_bytes(self.take(2)?.try_into().unwrap())),
            26 => u64::from(u32::from_be_bytes(self.take(4)?.try_into().unwrap())),
            27 => u64::from_be_bytes(self.take(8)?.try_into().unwrap()),
            31 => return Err(Reject::Unsupported),
            _ => return Err(Reject::Invalid),
        })
    }
    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > 16 || self.nodes >= 4096 {
            return Err(Reject::Invalid);
        }
        self.nodes += 1;
        let byte = self.take(1)?[0];
        if byte == 0xf4 || byte == 0xf5 {
            return Ok(Value::Bool(byte == 0xf5));
        }
        if byte == 0xf6 {
            return Ok(Value::Null);
        }
        let major = byte >> 5;
        if major >= 6 {
            return Err(Reject::Unsupported);
        }
        let argument = self.argument(byte & 31)?;
        match major {
            0 => Ok(Value::Integer(i128::from(argument))),
            1 => Ok(Value::Integer(-1 - i128::from(argument))),
            2 | 3 => {
                let count = usize::try_from(argument).map_err(|_| Reject::Invalid)?;
                // Check available bytes before any allocation, including an
                // attacker-supplied u64 length in a physically tiny packet.
                let bytes = self.take(count)?;
                if major == 2 {
                    Ok(Value::Bytes(bytes.to_vec()))
                } else {
                    Ok(Value::Text(
                        std::str::from_utf8(bytes)
                            .map_err(|_| Reject::Invalid)?
                            .into(),
                    ))
                }
            }
            4 => {
                if argument > 1024 || argument > self.bytes.len() as u64 {
                    return Err(Reject::Invalid);
                }
                let mut values = Vec::new();
                for _ in 0..argument {
                    values.push(self.value(depth + 1)?);
                }
                Ok(Value::Array(values))
            }
            5 => {
                if argument > 128 || argument.saturating_mul(2) > self.bytes.len() as u64 {
                    return Err(Reject::Invalid);
                }
                let mut pairs: Vec<(Value, Value)> = Vec::new();
                for _ in 0..argument {
                    let key = self.value(depth + 1)?;
                    if !matches!(key, Value::Integer(_) | Value::Text(_)) {
                        return Err(Reject::Unsupported);
                    }
                    if pairs.iter().any(|(previous, _)| previous == &key) {
                        return Err(Reject::Invalid);
                    }
                    pairs.push((key, self.value(depth + 1)?));
                }
                Ok(Value::Map(pairs))
            }
            _ => unreachable!(),
        }
    }
}
pub(crate) fn decode(bytes: &[u8]) -> Result<Value> {
    if bytes.is_empty() || bytes.len() > MAX_PACKET {
        return Err(Reject::Invalid);
    }
    let mut reader = Reader { bytes, nodes: 0 };
    let value = reader.value(0)?;
    if !reader.bytes.is_empty() {
        return Err(Reject::Invalid);
    }
    Ok(value)
}
impl Value {
    pub(crate) fn text(&self) -> Result<&str> {
        match self {
            Self::Text(v) => Ok(v),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn bytes(&self) -> Result<&[u8]> {
        match self {
            Self::Bytes(v) => Ok(v),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn uint(&self) -> Result<u32> {
        match self {
            Self::Integer(v) => u32::try_from(*v).map_err(|_| Reject::Invalid),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn u64(&self) -> Result<u64> {
        match self {
            Self::Integer(v) => u64::try_from(*v).map_err(|_| Reject::Invalid),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn boolean(&self) -> Result<bool> {
        match self {
            Self::Bool(v) => Ok(*v),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn array(&self) -> Result<&[Value]> {
        match self {
            Self::Array(v) => Ok(v),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn map(&self) -> Result<&[(Value, Value)]> {
        match self {
            Self::Map(v) => Ok(v),
            _ => Err(Reject::Invalid),
        }
    }
    pub(crate) fn field(&self, name: &str) -> Option<&Value> {
        self.map()
            .ok()?
            .iter()
            .find_map(|(key, value)| (key == &Value::Text(name.into())).then_some(value))
    }
    pub(crate) fn number(&self, number: i128) -> Option<&Value> {
        self.map()
            .ok()?
            .iter()
            .find_map(|(key, value)| (key == &Value::Integer(number)).then_some(value))
    }
    pub(crate) fn required(&self, name: &str) -> Result<&Value> {
        self.field(name).ok_or(Reject::Invalid)
    }
    pub(crate) fn required_number(&self, number: i128) -> Result<&Value> {
        self.number(number).ok_or(Reject::Invalid)
    }
    pub(crate) fn fields(&self, allowed: &[&str]) -> Result<()> {
        for (key, _) in self.map()? {
            if !allowed.contains(&key.text()?) {
                return Err(Reject::Unsupported);
            }
        }
        Ok(())
    }
    pub(crate) fn numbers(&self, allowed: &[i128]) -> Result<()> {
        for (key, _) in self.map()? {
            if !matches!(key,Value::Integer(n) if allowed.contains(n)) {
                return Err(Reject::Unsupported);
            }
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
pub(crate) fn encode(value: &Value) -> Vec<u8> {
    fn arg(out: &mut Vec<u8>, major: u8, n: u64) {
        if n < 24 {
            out.push(major << 5 | n as u8);
        } else if n <= u8::MAX as u64 {
            out.extend([major << 5 | 24, n as u8]);
        } else if n <= u16::MAX as u64 {
            out.push(major << 5 | 25);
            out.extend((n as u16).to_be_bytes());
        } else if n <= u32::MAX as u64 {
            out.push(major << 5 | 26);
            out.extend((n as u32).to_be_bytes());
        } else {
            out.push(major << 5 | 27);
            out.extend(n.to_be_bytes());
        }
    }
    fn append(out: &mut Vec<u8>, v: &Value) {
        match v {
            Value::Integer(n) if *n >= 0 => arg(out, 0, *n as u64),
            Value::Integer(n) => arg(out, 1, (-1 - *n) as u64),
            Value::Bytes(b) => {
                arg(out, 2, b.len() as u64);
                out.extend(b);
            }
            Value::Text(s) => {
                arg(out, 3, s.len() as u64);
                out.extend(s.as_bytes());
            }
            Value::Array(a) => {
                arg(out, 4, a.len() as u64);
                for v in a {
                    append(out, v);
                }
            }
            Value::Map(m) => {
                arg(out, 5, m.len() as u64);
                for (k, v) in m {
                    append(out, k);
                    append(out, v);
                }
            }
            Value::Bool(v) => out.push(if *v { 0xf5 } else { 0xf4 }),
            Value::Null => out.push(0xf6),
        }
    }
    let mut out = Vec::new();
    append(&mut out, value);
    out
}
