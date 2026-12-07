use std::io::{self, Read, Write};

/// The byte that starts a frame. A JSON line never starts with it.
pub const FRAME_MARKER: u8 = 0x00;

/// Terminal bytes for one tab: output from the daemon, input to it.
/// On the wire: the marker, the tab id as `u64` big-endian, the length as
/// `u32` big-endian, then the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub tab: u64,
    pub bytes: Vec<u8>,
}

impl Frame {
    pub fn write_to(&self, writer: &mut impl Write) -> io::Result<()> {
        let len = u32::try_from(self.bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame over 4 GiB"))?;
        let mut header = [0u8; 13];
        header[0] = FRAME_MARKER;
        header[1..9].copy_from_slice(&self.tab.to_be_bytes());
        header[9..].copy_from_slice(&len.to_be_bytes());
        writer.write_all(&header)?;
        writer.write_all(&self.bytes)?;
        writer.flush()
    }

    pub fn read_from(reader: &mut impl Read) -> io::Result<Frame> {
        let mut header = [0u8; 13];
        reader.read_exact(&mut header)?;
        if header[0] != FRAME_MARKER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame starts with {:#04x}", header[0]),
            ));
        }
        let tab = u64::from_be_bytes(header[1..9].try_into().unwrap());
        let len = u32::from_be_bytes(header[9..].try_into().unwrap());
        let mut bytes = Vec::new();
        reader.take(u64::from(len)).read_to_end(&mut bytes)?;
        if bytes.len() != len as usize {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Frame { tab, bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips_in_the_milestone_layout() {
        let frame = Frame {
            tab: 7,
            bytes: b"hi".to_vec(),
        };
        let mut wire = Vec::new();
        frame.write_to(&mut wire).unwrap();
        assert_eq!(wire, [0x00, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 2, 0x68, 0x69]);
        assert_eq!(Frame::read_from(&mut wire.as_slice()).unwrap(), frame);
    }

    #[test]
    fn a_short_frame_is_an_error() {
        let wire = [0x00, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 5, 0x68];
        let err = Frame::read_from(&mut wire.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
