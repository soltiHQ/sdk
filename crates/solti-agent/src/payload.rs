//! Bound encoded payloads before storing or reporting them.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::{
    Serializer, Value,
    ser::{CompactFormatter, Formatter},
};

use crate::Failure;

// Leave space for the enclosing checkpoint and transport objects when
// deserializing with serde_json's default recursion limit.
const MAX_DEPTH: usize = 64;

fn shallow(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(array) => remaining > 0 && array.iter().all(|v| shallow(v, remaining - 1)),
        Value::Object(map) => remaining > 0 && map.values().all(|v| shallow(v, remaining - 1)),
        _ => true,
    }
}

struct Budget<W> {
    inner: W,
    remaining: usize,
}

impl<W: Write> Write for Budget<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.remaining {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.inner.write(data)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(super) fn fits(value: &Value, bytes: usize) -> bool {
    let counter = Budget {
        inner: io::sink(),
        remaining: bytes,
    };
    shallow(value, MAX_DEPTH) && serde_json::to_writer(counter, value).is_ok()
}

// Numeric outputs must fit the exact integer range of the JSON value model.
// An unguarded parse of a larger integer can silently round it to an f64.
// Numeric map keys are already quoted strings and therefore remain exact.
#[derive(Default)]
struct ExactIntegers {
    quoted: bool,
}

impl Formatter for ExactIntegers {
    fn begin_string<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.quoted = true;
        CompactFormatter.begin_string(writer)
    }

    fn end_string<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.quoted = false;
        CompactFormatter.end_string(writer)
    }

    fn write_i128<W: ?Sized + Write>(&mut self, writer: &mut W, value: i128) -> io::Result<()> {
        if !self.quoted && !(i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&value) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        CompactFormatter.write_i128(writer, value)
    }

    fn write_u128<W: ?Sized + Write>(&mut self, writer: &mut W, value: u128) -> io::Result<()> {
        if !self.quoted && value > u128::from(u64::MAX) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        CompactFormatter.write_u128(writer, value)
    }
}

pub(super) fn encode(output: impl Serialize, bytes: usize) -> Result<Value, Failure> {
    let mut writer = Budget {
        inner: Vec::new(),
        remaining: bytes,
    };
    let mut serializer = Serializer::with_formatter(&mut writer, ExactIntegers::default());
    output.serialize(&mut serializer).map_err(|error| {
        if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            Failure::OutputLimit
        } else {
            Failure::Encoding
        }
    })?;
    let value = serde_json::from_slice(&writer.inner).map_err(|_| Failure::Encoding)?;
    // A parsed value can serialize to more bytes than its source, e.g.
    // when a compact f32 exponent is stored as a fixed-point f64.
    if !fits(&value, bytes) {
        return Err(Failure::OutputLimit);
    }
    Ok(value)
}

pub(super) fn validate(request: &crate::Request, limit: usize) -> Result<(), crate::AgentError> {
    use crate::{AgentError, Request};
    request.validate().map_err(|_| AgentError::InvalidRequest)?;
    if let Request::Run { input, .. } | Request::Apply { input, .. } = request
        && !fits(input, limit)
    {
        return Err(AgentError::PayloadLimit);
    }
    Ok(())
}
