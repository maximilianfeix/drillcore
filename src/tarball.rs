//! A tar reader for untrusted archives. Where the format leaves room, it follows Go's `archive/tar`,
//! because that is what container engines use. If this reader saw other files than the engine does,
//! an image could hide them.

use std::{
    collections::HashMap,
    io::{self, BufReader, Read, Seek},
};

use crate::{archive::Kind, decode::read_up_to};

const BLOCK: usize = 512;
/// The same limit as in Go. It only concerns names and attributes, not file contents.
const MAX_EXTENSION: u64 = 1 << 20;
/// Linux cannot open longer paths.
const MAX_PATH: usize = 4096;

/// Moves forward without looking at the data.
pub trait Skip: Read {
    fn skip(&mut self, bytes: u64) -> io::Result<()>;
}

impl<R: Read + Seek> Skip for BufReader<R> {
    /// Can move past the end of the file. The caller has to compare positions with the file size.
    fn skip(&mut self, bytes: u64) -> io::Result<()> {
        self.seek_relative(i64::try_from(bytes).map_err(|_| invalid("a size is too large"))?)
    }
}

impl Skip for Box<dyn Read + Send + '_> {
    fn skip(&mut self, mut bytes: u64) -> io::Result<()> {
        let mut buffer = [0; 32 << 10];
        while bytes > 0 {
            let length = bytes.min(buffer.len() as u64) as usize;
            self.read_exact(&mut buffer[..length])?;
            bytes -= length as u64;
        }
        Ok(())
    }
}

pub struct Header {
    /// As stored, so it can contain `..` or start with `/`.
    pub path: Vec<u8>,
    pub link: Vec<u8>,
    pub kind: Kind,
    /// Size of the file once unpacked
    pub size: u64,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub mtime: u64,
    /// Position of the content in the archive
    pub offset: u64,
    /// Size of the content in the archive. It differs from `size` for sparse files.
    pub stored: u64,
    pub sparse: bool,
}

pub struct Tarball<R> {
    input: R,
    position: u64,
    /// Where the next header starts
    next: u64,
    /// End of the current content
    end: u64,
}

impl<R: Skip> Tarball<R> {
    pub fn new(input: R) -> Self {
        Self { input, position: 0, next: 0, end: 0 }
    }

    /// The content of the entry that `next_entry` returned last.
    pub fn content(&mut self) -> impl Read {
        Content(self)
    }

    /// Reads what follows the last entry. Compressed data is only verified when it is read to its end.
    pub fn finish(mut self) -> io::Result<()> {
        io::copy(&mut self.input, &mut io::sink()).map(drop)
    }

    pub fn next_entry(&mut self) -> io::Result<Option<Header>> {
        let (mut name, mut link, mut pax) = (None, None, HashMap::new());
        loop {
            self.input.skip(self.end - self.position)?;
            // The padding after the last entry can be missing.
            let padding = &mut [0; BLOCK][..(self.next - self.end) as usize];
            if read_up_to(&mut self.input, padding)? < padding.len() {
                self.position = self.end;
                self.next = self.end;
                return Ok(None);
            }
            self.position = self.next;
            let Some(block) = self.header_block()? else { return Ok(None) };
            let flag = block[156];
            let mut stored =
                number(&block[124..136]).ok_or_else(|| invalid("a header has an invalid size"))?;
            match flag {
                b'L' => name = Some(until_nul(&self.extension(stored)?).to_vec()).filter(|n| !n.is_empty()),
                b'K' => link = Some(until_nul(&self.extension(stored)?).to_vec()).filter(|n| !n.is_empty()),
                b'x' => pax = pax_records(&self.extension(stored)?)?,
                b'g' => {
                    self.content_is(stored)?;
                    // For Go this is an entry of its own, so what came before it is used up.
                    (name, link) = (None, None);
                    pax.clear();
                }
                _ => {
                    let text = |key: &str| pax.get(key).filter(|v| !v.is_empty());
                    let decimal = |key: &str| text(key).map(|value| pax_number(value)).transpose();
                    if let Some(size) = decimal("size")? {
                        stored = size;
                    }
                    let sparse = flag == b'S' || is_pax_sparse(&pax);
                    let sparse_name = text("GNU.sparse.name").filter(|_| sparse && flag != b'S').cloned();
                    let path = sparse_name
                        .or(name)
                        .or_else(|| text("path").cloned())
                        .unwrap_or_else(|| short_name(&block));
                    let link = link
                        .or_else(|| text("linkpath").cloned())
                        .unwrap_or_else(|| until_nul(&block[157..257]).to_vec());
                    if path.len().max(link.len()) > MAX_PATH {
                        return Err(invalid("a path is longer than 4096 bytes"));
                    }
                    let kind = match flag {
                        // Archives from before 1988 mark directories only by their name.
                        0 if path.ends_with(b"/") => Kind::Dir,
                        0 | b'0' | b'7' | b'S' => Kind::File,
                        b'1' => Kind::Hardlink,
                        b'2' => Kind::Symlink,
                        b'5' => Kind::Dir,
                        _ => Kind::Other,
                    };
                    // These never have content, whatever the size field claims.
                    if matches!(flag, b'1'..=b'6') || kind == Kind::Dir {
                        stored = 0;
                    }
                    let mut size = stored;
                    if flag == b'S' {
                        size = number(&block[483..495]).unwrap_or(size);
                        let mut more = block[482] != 0;
                        while more {
                            let mut map = [0; BLOCK];
                            self.input.read_exact(&mut map)?;
                            self.position += BLOCK as u64;
                            more = map[504] != 0;
                        }
                    } else if sparse {
                        if kind != Kind::File {
                            return Err(invalid("an entry without content claims to be sparse"));
                        }
                        size =
                            decimal("GNU.sparse.size")?.or(decimal("GNU.sparse.realsize")?).unwrap_or(size);
                    }
                    self.content_is(stored)?;
                    let field = |range: std::ops::Range<usize>| number(&block[range]).unwrap_or(0);
                    return Ok(Some(Header {
                        path,
                        link,
                        kind,
                        size,
                        mode: (field(100..108) & 0o7777) as u32,
                        uid: decimal("uid")?.unwrap_or_else(|| field(108..116)),
                        gid: decimal("gid")?.unwrap_or_else(|| field(116..124)),
                        // Times before 1970 are allowed but of no interest here.
                        mtime: decimal("mtime").ok().flatten().unwrap_or_else(|| field(136..148)),
                        offset: self.position,
                        stored,
                        sparse,
                    }));
                }
            }
        }
    }

    /// Returns nothing at the end of the archive. Like Go, it accepts archives without an end marker,
    /// because some image builders leave it out.
    fn header_block(&mut self) -> io::Result<Option<[u8; BLOCK]>> {
        let Some(block) = self.block()? else { return Ok(None) };
        if block == [0; BLOCK] {
            return match self.block()? {
                Some(second) if second != [0; BLOCK] => Err(invalid("data follows an empty header")),
                _ => Ok(None),
            };
        }
        let sum = |value: fn(u8) -> i64| -> i64 {
            block
                .iter()
                .enumerate()
                .map(|(i, &b)| value(if (148..156).contains(&i) { b' ' } else { b }))
                .sum()
        };
        let expected = number(&block[148..156]).and_then(|n| i64::try_from(n).ok());
        // Some old programs added signed bytes.
        if ![sum(i64::from), sum(|b| i64::from(b as i8))].map(Some).contains(&expected) {
            return Err(invalid("a header has a wrong checksum"));
        }
        Ok(Some(block))
    }

    fn block(&mut self) -> io::Result<Option<[u8; BLOCK]>> {
        let mut block = [0; BLOCK];
        match read_up_to(&mut self.input, &mut block)? {
            0 => Ok(None),
            BLOCK => {
                self.position += BLOCK as u64;
                Ok(Some(block))
            }
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }

    fn content_is(&mut self, stored: u64) -> io::Result<()> {
        let too_large = || invalid("a size is too large");
        self.end = self.position.checked_add(stored).ok_or_else(too_large)?;
        self.next = self.end.checked_next_multiple_of(BLOCK as u64).ok_or_else(too_large)?;
        Ok(())
    }

    fn extension(&mut self, size: u64) -> io::Result<Vec<u8>> {
        if size > MAX_EXTENSION {
            return Err(invalid("a name or attribute is longer than 1 MiB"));
        }
        self.content_is(size)?;
        let mut data = Vec::new();
        self.content().read_to_end(&mut data)?;
        Ok(data)
    }
}

struct Content<'a, R>(&'a mut Tarball<R>);

impl<R: Read> Read for Content<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let left = self.0.end - self.0.position;
        let length = left.min(buffer.len() as u64) as usize;
        let read = self.0.input.read(&mut buffer[..length])?;
        if read == 0 && length > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.0.position += read as u64;
        Ok(read)
    }
}

/// Go ignores the sparse records of any other version.
fn is_pax_sparse(pax: &HashMap<String, Vec<u8>>) -> bool {
    let value = |key: &str| pax.get(key).map_or(&b""[..], |v| v);
    match (value("GNU.sparse.major"), value("GNU.sparse.minor")) {
        (b"0", b"0" | b"1") | (b"1", b"0") => true,
        (b"", b"") => {
            let map = ["GNU.sparse.map", "GNU.sparse.offset", "GNU.sparse.numbytes"];
            map.iter().any(|key| !value(key).is_empty())
        }
        _ => false,
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn until_nul(field: &[u8]) -> &[u8] {
    field.split(|&b| b == 0).next().unwrap_or_default()
}

fn short_name(block: &[u8; BLOCK]) -> Vec<u8> {
    let name = until_nul(&block[..100]);
    // GNU archives use the prefix field for something else.
    let prefix = if &block[257..263] == b"ustar\0" { until_nul(&block[345..500]) } else { b"" };
    if prefix.is_empty() { name.to_vec() } else { [prefix, b"/", name].concat() }
}

/// Octal text, or a big-endian number if the first bit is set. Negative numbers are not accepted.
fn number(field: &[u8]) -> Option<u64> {
    if field[0] & 0x80 != 0 {
        let first = u64::from(field[0] & 0x7f);
        return field[1..].iter().try_fold(first, |n, &b| Some(n.checked_mul(256)? + u64::from(b)));
    }
    let text = std::str::from_utf8(field).ok()?.trim_matches([' ', '\0']);
    if text.is_empty() { Some(0) } else { u64::from_str_radix(text.split('\0').next()?, 8).ok() }
}

/// Values can have a fraction, which only matters for times.
fn pax_number(value: &[u8]) -> io::Result<u64> {
    let whole = value.split(|&b| b == b'.').next().and_then(|v| std::str::from_utf8(v).ok());
    whole.and_then(|v| v.parse().ok()).ok_or_else(|| invalid("an extended header has an invalid number"))
}

/// Records look like `30 mtime=1350244992.023960108\n`. Values can contain line breaks.
fn pax_records(mut data: &[u8]) -> io::Result<HashMap<String, Vec<u8>>> {
    let mut records = HashMap::new();
    while !data.is_empty() {
        let record = (|| {
            let space = data.iter().position(|&b| b == b' ')?;
            let length: usize = std::str::from_utf8(&data[..space]).ok()?.parse().ok()?;
            let record = data.get(space + 1..length)?.strip_suffix(b"\n")?;
            let equals = record.iter().position(|&b| b == b'=')?;
            let key = String::from_utf8_lossy(&record[..equals]).into_owned();
            Some((length, key, record[equals + 1..].to_vec()))
        })();
        let (length, key, value) = record.ok_or_else(|| invalid("an extended header is damaged"))?;
        records.insert(key, value);
        data = &data[length..];
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn header(flag: u8, name: &str, size: usize) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.as_mut_bytes()[156] = flag;
        header.set_size(size as u64);
        header.set_mode(0o644);
        header.set_cksum();
        header
    }

    fn member(flag: u8, name: &str, data: &[u8]) -> Vec<u8> {
        let mut member = [header(flag, name, data.len()).as_bytes().as_slice(), data].concat();
        member.resize(member.len().next_multiple_of(BLOCK), 0);
        member
    }

    fn pax(records: &[(&str, &[u8])]) -> Vec<u8> {
        let mut data = Vec::new();
        for (key, value) in records {
            let rest = [b" ", key.as_bytes(), b"=", value, b"\n"].concat();
            let length = (rest.len()..).find(|n| n.to_string().len() + rest.len() == *n).unwrap();
            data.extend([length.to_string().as_bytes(), &rest].concat());
        }
        member(b'x', "pax", &data)
    }

    fn list(data: &[u8]) -> io::Result<Vec<(String, Kind, u64)>> {
        let input: Box<dyn Read + Send> = Box::new(data);
        let mut tarball = Tarball::new(input);
        let mut found = Vec::new();
        while let Some(h) = tarball.next_entry()? {
            found.push((String::from_utf8_lossy(&h.path).into_owned(), h.kind, h.size));
        }
        Ok(found)
    }

    fn names(data: &[u8]) -> Vec<String> {
        list(data).unwrap().into_iter().map(|(name, ..)| name).collect()
    }

    #[test]
    fn entries_without_content_cannot_hide_what_follows() {
        for flag in b'1'..=b'6' {
            let mut header = header(flag, "x", 1024).as_bytes().to_vec();
            header.extend(member(b'0', "hidden", b"data"));
            assert_eq!(names(&header), ["x", "hidden"]);
        }
    }

    #[test]
    fn long_names_and_attributes_have_a_limit() {
        for flag in *b"LKx" {
            let error = list(header(flag, "x", 400 << 20).as_bytes()).unwrap_err();
            assert!(error.to_string().contains("1 MiB"));
        }
        let long = [member(b'L', "x", &[b'a'; 5000]), member(b'0', "x", b"")].concat();
        assert!(list(&long).is_err());
    }

    #[test]
    fn extended_headers_apply_to_the_next_entry() {
        let records: [(&str, &[u8]); 4] =
            [("SCHILY.xattr.a", b"1\n2"), ("path", b"long"), ("size", b"3"), ("uid", b"")];
        // The size in the header is wrong on purpose.
        let mut data = [pax(&records), header(b'0', "short", 0).as_bytes().to_vec()].concat();
        data.extend(b"abc");
        data.resize(data.len() + 509, 0);
        data.extend(member(b'g', "global", b"ignored"));
        data.extend(member(b'0', "next", b"12"));
        let expected = [("long".into(), Kind::File, 3), ("next".into(), Kind::File, 2)];
        assert_eq!(list(&data).unwrap(), expected);
        assert!(list(&member(b'x', "pax", b"99 path=x\n")).is_err());
    }

    #[test]
    fn old_directories_are_recognised() {
        let data = [member(0, "etc/", b""), member(0, "file", b"")].concat();
        assert_eq!(list(&data).unwrap(), [("etc/".into(), Kind::Dir, 0), ("file".into(), Kind::File, 0)]);
    }

    #[test]
    fn sparse_files_have_two_sizes() {
        let mut header = header(b'S', "s", 512);
        header.as_mut_bytes()[482] = 1;
        header.as_mut_bytes()[483..495].copy_from_slice(b"00000010000\0");
        header.set_cksum();
        let data = [header.as_bytes().as_slice(), &[0; 512], &[1; 512], &member(b'0', "next", b"")].concat();
        assert_eq!(list(&data).unwrap(), [("s".into(), Kind::File, 4096), ("next".into(), Kind::File, 0)]);
    }

    #[test]
    fn names_are_the_ones_that_go_uses() {
        let file = member(b'0', "real", b"1");
        for hidden in [
            member(b'L', "x", b"\0"),
            [member(b'L', "x", b"other"), member(b'g', "g", b"")].concat(),
            [pax(&[("path", b"other")]), member(b'g', "g", b"")].concat(),
            pax(&[("GNU.sparse.name", b"other"), ("GNU.sparse.realsize", b"999")]),
            pax(&[("GNU.sparse.major", b"9"), ("GNU.sparse.name", b"other")]),
        ] {
            assert_eq!(list(&[hidden, file.clone()].concat()).unwrap(), [("real".into(), Kind::File, 1)]);
        }
        let sparse = pax(&[
            ("GNU.sparse.major", b"1"),
            ("GNU.sparse.minor", b"0"),
            ("GNU.sparse.name", b"other"),
            ("GNU.sparse.realsize", b"999"),
        ]);
        assert_eq!(list(&[sparse.clone(), file].concat()).unwrap(), [("other".into(), Kind::File, 999)]);
        // The older format for sparse files does not use these attributes.
        assert_eq!(names(&[sparse, member(b'S', "real", b"")].concat()), ["real"]);
    }

    #[test]
    fn the_end_can_be_missing_but_not_ambiguous() {
        let file = member(b'0', "a", b"1");
        for end in [vec![], vec![0; 512], vec![0; 1024], [&[0; 1024][..], b"rest"].concat()] {
            assert_eq!(names(&[file.clone(), end].concat()), ["a"]);
        }
        assert!(list(&[file.clone(), vec![0; 512], file.clone()].concat()).is_err());
        assert_eq!(names(&file[..513]), ["a"]);
        assert!(list(&file[..512]).is_err());
        assert!(list(&[7; 512]).is_err());
    }

    #[test]
    fn numbers_can_be_octal_or_binary() {
        assert_eq!(number(b"0000644\0"), Some(0o644));
        assert_eq!(number(b"  644 \0\0"), Some(0o644));
        assert_eq!(number(&[0x80, 0, 0, 0, 0, 0, 1, 2]), Some(258));
        assert_eq!(number(&[0xff; 12]), None);
        assert_eq!(number(b"9\0"), None);
    }

    proptest! {
        #[test]
        fn agrees_with_the_tar_crate(
            files in prop::collection::vec(("[a-z]{1,9}(/[a-z]{1,60}){0,5}", 0..2000usize), 0..8)
        ) {
            let mut builder = tar::Builder::new(Vec::new());
            for (name, size) in &files {
                let mut header = tar::Header::new_gnu();
                header.set_size(*size as u64);
                builder.append_data(&mut header, name, io::repeat(1).take(*size as u64)).unwrap();
            }
            let expected: Vec<_> = files.iter().map(|(n, s)| (n.clone(), Kind::File, *s as u64)).collect();
            prop_assert_eq!(list(&builder.into_inner().unwrap()).unwrap(), expected);
        }

        #[test]
        fn any_bytes_are_safe(mut data in prop::collection::vec(any::<u8>(), 0..3000), flag: u8) {
            let _ = list(&data);
            // With a valid checksum the rest of the header is reached.
            if data.len() >= BLOCK {
                let mut header = tar::Header::new_old();
                header.as_mut_bytes().copy_from_slice(&data[..BLOCK]);
                header.as_mut_bytes()[124..136].copy_from_slice(b"00000001000\0");
                header.as_mut_bytes()[156] = flag;
                header.set_cksum();
                data[..BLOCK].copy_from_slice(header.as_bytes());
                let _ = list(&data);
            }
        }
    }
}
