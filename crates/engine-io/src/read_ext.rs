use std::io::{self, Read};

/// Fixed-width integer reads for binary container parsing.
///
/// Implemented for every `Read`, so it works on files, cursors and
/// `Read::take` adapters alike.
pub trait ReadBytesExt: Read {
    fn read_byte_array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut buf = [0u8; N];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.read_byte_array::<1>()?[0])
    }

    fn read_u16_be(&mut self) -> io::Result<u16> {
        self.read_byte_array().map(u16::from_be_bytes)
    }

    fn read_u16_le(&mut self) -> io::Result<u16> {
        self.read_byte_array().map(u16::from_le_bytes)
    }

    fn read_u24_be(&mut self) -> io::Result<u32> {
        let [a, b, c] = self.read_byte_array()?;
        Ok(u32::from_be_bytes([0, a, b, c]))
    }

    fn read_u32_be(&mut self) -> io::Result<u32> {
        self.read_byte_array().map(u32::from_be_bytes)
    }

    fn read_u32_le(&mut self) -> io::Result<u32> {
        self.read_byte_array().map(u32::from_le_bytes)
    }

    fn read_i32_be(&mut self) -> io::Result<i32> {
        self.read_byte_array().map(i32::from_be_bytes)
    }

    fn read_u64_be(&mut self) -> io::Result<u64> {
        self.read_byte_array().map(u64::from_be_bytes)
    }

    fn read_i64_be(&mut self) -> io::Result<i64> {
        self.read_byte_array().map(i64::from_be_bytes)
    }

    fn read_u64_le(&mut self) -> io::Result<u64> {
        self.read_byte_array().map(u64::from_le_bytes)
    }

    /// Reads exactly `len` bytes into a new vector.
    ///
    /// Memory grows with the data actually read, so a corrupt length field
    /// fails with `UnexpectedEof` instead of attempting a huge allocation.
    fn read_vec(&mut self, len: u64) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(usize::try_from(len.min(64 * 1024)).unwrap_or(0));
        let got = Read::take(&mut *self, len).read_to_end(&mut out)?;
        if got as u64 != len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("expected {len} bytes, got {got}"),
            ));
        }
        Ok(out)
    }
}

impl<R: Read + ?Sized> ReadBytesExt for R {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn endian_reads() -> io::Result<()> {
        let mut c = Cursor::new([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
        assert_eq!(c.read_u16_be()?, 0x0102);
        assert_eq!(c.read_u16_le()?, 0x0403);
        assert_eq!(c.read_u24_be()?, 0x050607);
        assert_eq!(c.read_u8()?, 0x08);
        assert!(c.read_u8().is_err());
        Ok(())
    }

    #[test]
    fn read_vec_rejects_truncated_input_without_huge_allocation() {
        let mut c = Cursor::new(vec![0u8; 10]);
        let err = c.read_vec(u64::MAX).err().map(|e| e.kind());
        assert_eq!(err, Some(io::ErrorKind::UnexpectedEof));
    }
}
