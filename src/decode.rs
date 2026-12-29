//! Layer decompression. The format is detected from the content because media types are often wrong.

use std::io::{self, BufRead, Chain, Cursor, Read};

use flate2::bufread::GzDecoder;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

const GZIP: [u8; 2] = [0x1f, 0x8b];
const ZSTD: u32 = 0xfd2f_b528;
/// Skippable frames use the magic numbers 0x184D2A50 to 0x184D2A5F. Chunked zstd layers contain them.
const ZSTD_SKIPPABLE: u32 = 0x184d_2a50;

type WithMagic<R> = Chain<Cursor<[u8; 4]>, R>;

/// Returns a reader over the uncompressed bytes of `input`.
pub fn decoder<'a, R: BufRead + Send + 'a>(mut input: R) -> io::Result<Box<dyn Read + Send + 'a>> {
    let mut magic = [0; 4];
    let read = read_up_to(&mut input, &mut magic)?;
    let whole = Cursor::new(magic).take(read as u64).chain(input);
    if is_compressed(&magic[..read]) {
        return Ok(Box::new(Frames { state: Some(State::Between(whole)), ended: false }));
    }
    Ok(Box::new(whole))
}

pub fn is_compressed(magic: &[u8]) -> bool {
    magic.starts_with(&GZIP) || magic.first_chunk().is_some_and(|m| is_zstd(*m))
}

fn is_zstd(magic: [u8; 4]) -> bool {
    let number = u32::from_le_bytes(magic);
    number == ZSTD || number & !0xf == ZSTD_SKIPPABLE
}

/// Fills the buffer unless the input ends before.
pub fn read_up_to(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// A layer can consist of many gzip members or zstd frames. Zero bytes may follow them as padding.
struct Frames<R: BufRead> {
    state: Option<State<R>>,
    /// Without a state, tells the end from an earlier error.
    ended: bool,
}

enum State<R: BufRead> {
    Between(R),
    Gzip(Box<GzDecoder<WithMagic<R>>>),
    Zstd(Box<StreamingDecoder<WithMagic<R>, FrameDecoder>>),
}

impl<R: BufRead> Frames<R> {
    /// Reads the start of the next frame. Returns nothing at the end of the input.
    fn start(mut input: R) -> io::Result<Option<State<R>>> {
        let mut magic = [0; 4];
        let read = read_up_to(&mut input, &mut magic)?;
        if magic == [0; 4] {
            return only_zeros(input).map(|()| None);
        }
        if read < 4 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if magic.starts_with(&GZIP) {
            return Ok(Some(State::Gzip(Box::new(GzDecoder::new(Cursor::new(magic).chain(input))))));
        }
        if !is_zstd(magic) {
            return Err(invalid("unknown data follows the compressed data"));
        }
        if u32::from_le_bytes(magic) == ZSTD {
            let decoder = StreamingDecoder::new(Cursor::new(magic).chain(input));
            return Ok(Some(State::Zstd(Box::new(decoder.map_err(|e| invalid(&e.to_string()))?))));
        }
        let mut length = [0; 4];
        input.read_exact(&mut length)?;
        let length = u64::from(u32::from_le_bytes(length));
        if io::copy(&mut input.by_ref().take(length), &mut io::sink())? < length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(Some(State::Between(input)))
    }
}

impl<R: BufRead> Read for Frames<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            match self.state.take() {
                None if self.ended => return Ok(0),
                None => return Err(invalid("reading failed before")),
                Some(State::Between(input)) => {
                    self.state = Self::start(input)?;
                    self.ended = self.state.is_none();
                }
                Some(State::Gzip(mut decoder)) => {
                    let n = decoder.read(buffer)?;
                    if n > 0 {
                        self.state = Some(State::Gzip(decoder));
                        return Ok(n);
                    }
                    self.state = Some(State::Between(decoder.into_inner().into_inner().1));
                }
                Some(State::Zstd(mut decoder)) => {
                    let n = decoder.read(buffer)?;
                    if n > 0 {
                        self.state = Some(State::Zstd(decoder));
                        return Ok(n);
                    }
                    // The decoder computes the checksum but leaves the comparison to its user.
                    let frame = &decoder.decoder;
                    if frame
                        .get_checksum_from_data()
                        .is_some_and(|sum| frame.get_calculated_checksum() != Some(sum))
                    {
                        return Err(invalid("the zstd checksum does not match"));
                    }
                    self.state = Some(State::Between(decoder.into_inner().into_inner().1));
                }
            }
        }
    }
}

fn only_zeros(mut input: impl BufRead) -> io::Result<()> {
    loop {
        let data = input.fill_buf()?;
        if data.iter().any(|&b| b != 0) {
            return Err(invalid("unknown data follows the compressed data"));
        }
        match data.len() {
            0 => return Ok(()),
            n => input.consume(n),
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    use std::io::Write;

    fn decode(bytes: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        decoder(bytes)?.read_to_end(&mut out)?;
        Ok(out)
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd(bytes: &[u8]) -> Vec<u8> {
        compress_to_vec(bytes, CompressionLevel::Fastest)
    }

    #[test]
    fn plain_input_passes_through_even_when_shorter_than_a_magic_number() {
        for input in [&b""[..], b"a", b"abc", b"plain text"] {
            assert_eq!(decode(input).unwrap(), input);
        }
    }

    #[test]
    fn joined_gzip_members_and_zstd_frames_are_read_to_the_end() {
        assert_eq!(decode(&[gzip(b"one "), gzip(b"two")].concat()).unwrap(), b"one two");
        let skippable = [&ZSTD_SKIPPABLE.to_le_bytes()[..], &3u32.to_le_bytes(), b"xyz"].concat();
        let frames = [skippable.clone(), zstd(b"one "), skippable, zstd(b"two")].concat();
        assert_eq!(decode(&frames).unwrap(), b"one two");
    }

    #[test]
    fn cut_off_input_is_an_error() {
        let text = b"some text that is long enough to matter".repeat(50);
        for full in [gzip(&text), zstd(&text)] {
            for cut in [1, 4, 8, full.len() / 2] {
                assert!(decode(&full[..full.len() - cut]).is_err(), "{cut}");
            }
        }
    }

    #[test]
    fn wrong_checksums_are_errors() {
        for mut full in [gzip(b"some text"), zstd(b"some text")] {
            // Both formats end with a checksum. The one of gzip is followed by the length.
            let at = full.len() - if full.starts_with(&GZIP) { 8 } else { 4 };
            full[at] ^= 1;
            assert!(decode(&full).is_err());
        }
    }

    #[test]
    fn only_zeros_may_follow() {
        for full in [gzip(b"text"), zstd(b"text")] {
            for zeros in [1, 4, 600] {
                assert_eq!(decode(&[full.clone(), vec![0; zeros]].concat()).unwrap(), b"text");
            }
            assert!(decode(&[&full[..], b"garbage"].concat()).is_err());
            assert!(decode(&[&full[..], &[0; 9], b"garbage"].concat()).is_err());
        }
    }
}
