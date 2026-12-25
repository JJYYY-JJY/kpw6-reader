//! TAR books (CBT, or any TAR whatever its name).
//!
//! A TAR is a run of 512-byte headers, each followed by its file's bytes (padded to 512), so a
//! page is one pread at the offset its header gives: nothing is decompressed or copied. Opening
//! a book walks the headers (one pread each, skipping over the data). Read: plain files (`0` and
//! the old `\0`), long names from GNU (`L`) and POSIX pax (`x`, its `path`) headers, ustar's
//! name prefix; names that are not UTF-8 are read as GBK, as in a ZIP. Everything else (links,
//! folders, devices, pax global headers) is passed over.
//!
//! Limits, as for a ZIP (#111): at most `MAX_ENTRIES` headers, long names up to 64 KiB, and a
//! header whose checksum does not add up ends the listing as broken (a TAR has nothing else to
//! tell a damaged or cut-short file by).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Most headers one archive may hold.
const MAX_ENTRIES: usize = 100_000;
/// Largest GNU long name or pax header read.
const MAX_LONG: u64 = 64 << 10;

/// One file in a TAR: where its bytes start and how many there are.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub offset: u64,
    pub size: u64,
}

/// Is `head` (a file's first 512 bytes or more) a ustar/GNU TAR header?
pub fn is_tar(head: &[u8]) -> bool {
    head.len() >= 263 && &head[257..262] == b"ustar" && checksum_ok(&head[..512.min(head.len())])
}

const REPACK: &str = "在电脑上解压后打包成 ZIP，扩展名改成 .cbz";

/// A TAR that could not be made sense of, and what to do.
pub fn broken_note() -> String {
    format!("TAR 文件不完整或者坏了（可能没拷完）：在电脑上重新拷一次，或者{REPACK}")
}

/// An octal (or GNU base-256) number field.
fn number(f: &[u8]) -> Option<u64> {
    if f.first().is_some_and(|b| b & 0x80 != 0) {
        // Base-256: big-endian, the top bit of the first byte the flag.
        let mut n: u64 = (f[0] & 0x7f) as u64;
        for &b in &f[1..] {
            n = n.checked_mul(256)?.checked_add(b as u64)?;
        }
        return Some(n);
    }
    let s = f.iter().take_while(|&&b| b != 0).copied().collect::<Vec<u8>>();
    let s = std::str::from_utf8(&s).ok()?.trim();
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, 8).ok()
}

/// The header's checksum (bytes 148..156) is the sum of its bytes with that field as spaces.
fn checksum_ok(h: &[u8]) -> bool {
    if h.len() < 512 {
        return false;
    }
    let Some(want) = number(&h[148..156]) else { return false };
    let sum: u64 = h[..512].iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u64 }).sum();
    sum == want
}

/// A name field: up to its first NUL.
fn field(f: &[u8]) -> &[u8] {
    &f[..f.iter().position(|&b| b == 0).unwrap_or(f.len())]
}

fn name_of(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => crate::book::gbk_decode(raw),
    }
}

/// The `path` record of a pax header ("LEN path=VALUE\n" records).
fn pax_path(b: &[u8]) -> Option<Vec<u8>> {
    let mut rest = b;
    while !rest.is_empty() {
        let sp = rest.iter().position(|&c| c == b' ')?;
        let len: usize = std::str::from_utf8(&rest[..sp]).ok()?.parse().ok()?;
        if len <= sp || len > rest.len() {
            return None;
        }
        let rec = &rest[sp + 1..len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(v) = rec.strip_prefix(b"path=") {
            return Some(v.to_vec());
        }
        rest = &rest[len..];
    }
    None
}

/// Every plain file in the TAR at `path`, in the order it holds them, or why it cannot be read
/// here (a note in plain words).
pub fn list(path: &Path) -> Result<Vec<Entry>, String> {
    list_max(path, MAX_ENTRIES)
}

fn list_max(path: &Path, max_entries: usize) -> Result<Vec<Entry>, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut out = Vec::new();
    let mut at = 0u64;
    let mut long: Option<Vec<u8>> = None;
    let mut headers = 0usize;
    let mut h = [0u8; 512];
    loop {
        if at + 512 > len {
            // Cut short where a header should be (a whole TAR ends with zero blocks, but some
            // writers stop at the last file): what came before stands only if it came whole.
            return if at == len && !out.is_empty() { Ok(out) } else { Err(broken_note()) };
        }
        f.read_exact_at(&mut h, at).map_err(|e| e.to_string())?;
        if h.iter().all(|&b| b == 0) {
            return Ok(out);
        }
        if !checksum_ok(&h) {
            return Err(broken_note());
        }
        headers += 1;
        if headers > max_entries {
            return Err(format!("TAR 里的文件太多（超过 {max_entries} 个）：{REPACK}"));
        }
        let size = number(&h[124..136]).ok_or_else(broken_note)?;
        let data = at + 512;
        let next = size.div_ceil(512).checked_mul(512).and_then(|s| data.checked_add(s)).ok_or_else(broken_note)?;
        if data.checked_add(size).is_none_or(|end| end > len) {
            return Err(broken_note());
        }
        match h[156] {
            b'L' | b'x' => {
                if size > MAX_LONG {
                    return Err(broken_note());
                }
                let mut b = vec![0u8; size as usize];
                f.read_exact_at(&mut b, data).map_err(|e| e.to_string())?;
                long = if h[156] == b'L' { Some(field(&b).to_vec()) } else { pax_path(&b).or(long) };
            }
            b'0' | 0 | b'7' => {
                let raw = match long.take() {
                    Some(n) => n,
                    None => {
                        let name = field(&h[0..100]);
                        let prefix = if &h[257..262] == b"ustar" { field(&h[345..500]) } else { &[] };
                        if prefix.is_empty() {
                            name.to_vec()
                        } else {
                            [prefix, b"/", name].concat()
                        }
                    }
                };
                out.push(Entry { name: name_of(&raw).trim_start_matches("./").to_string(), offset: data, size });
            }
            _ => long = None,
        }
        at = next;
    }
}

/// The entry's bytes, as a page (at most `MAX_PAGE_BYTES`).
pub fn read(path: &Path, e: &Entry) -> Result<Vec<u8>, String> {
    if e.size > crate::book::MAX_PAGE_BYTES {
        return Err(format!("{} bytes is too large", e.size));
    }
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut b = vec![0u8; e.size as usize];
    match f.read_exact_at(&mut b, e.offset) {
        Ok(()) => Ok(b),
        // The book was replaced while open (a new version copied over USB): its pages are
        // somewhere else now, so look the page up by name in the archive as it is.
        Err(err) => match list(path).ok().and_then(|all| all.into_iter().find(|n| n.name == e.name)) {
            Some(now) if (now.offset, now.size) != (e.offset, e.size) => read(path, &now),
            _ => Err(err.to_string()),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A ustar header for `name` (a regular file of `size` bytes, or `kind`).
    fn header(name: &[u8], size: usize, kind: u8) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
        h[100..108].copy_from_slice(b"0000644\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = kind;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|&b| b as u32).sum::<u32>() + 8 * 32;
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// A TAR of `files` (name, bytes, header type), with its two zero blocks.
    pub(crate) fn tar(files: &[(&[u8], &[u8], u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data, kind) in files {
            out.extend_from_slice(&header(name, data.len(), *kind));
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
        out.extend_from_slice(&[0u8; 1024]);
        out
    }

    /// One pax record, "LEN key=value\n", LEN counting itself.
    fn pax_record(kv: &str) -> Vec<u8> {
        let body = kv.len() + 2;
        let mut n = body + 1;
        while n != body + n.to_string().len() {
            n = body + n.to_string().len();
        }
        format!("{n} {kv}\n").into_bytes()
    }

    fn tmp(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("kpw6-tar-{tag}-{}.cbt", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn files_and_their_names_long_or_not_utf8() {
        let long = [b"vol1/".as_slice(), &[b'x'; 150], b".jpg"].concat();
        let pax = pax_record("path=第2页.jpg");
        let gbk = b"\xb5\xda3\xd2\xb3.jpg"; // 第3页.jpg in GBK
        let p = tmp(
            "names",
            &tar(&[
                (b"./p1.jpg", b"one", b'0'),
                (b"dir/", b"", b'5'),
                (b"././@LongLink", &[long.as_slice(), b"\0"].concat(), b'L'),
                (b"ignored", b"two", b'0'),
                (b"PaxHeaders/x", &pax, b'x'),
                (b"ignored2", b"three", b'0'),
                (gbk, b"four", 0),
                (b"link.jpg", b"", b'2'),
            ]),
        );
        let all = list(&p).unwrap();
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["p1.jpg", std::str::from_utf8(&long).unwrap(), "第2页.jpg", "第3页.jpg"]);
        let datas: Vec<Vec<u8>> = all.iter().map(|e| read(&p, e).unwrap()).collect();
        assert_eq!(datas, [b"one".to_vec(), b"two".to_vec(), b"three".to_vec(), b"four".to_vec()]);
        let _ = std::fs::remove_file(&p);
    }

    /// TARs that GNU tar made (tools/gen_tar_fixtures.sh): its own long names, and pax.
    #[test]
    fn gnu_and_pax_tars_read_whole() {
        let jpeg =
            |n: &str| std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/jpeg").join(n)).unwrap();
        let long = format!("第一卷/{}_002.jpg", "0".repeat(120));
        for f in ["gnu.cbt", "pax.cbt"] {
            let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/tar").join(f);
            let all = list(&p).unwrap();
            let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["001.jpg", long.as_str(), "第一卷/第3页.jpg"], "{f}");
            let got: Vec<Vec<u8>> = all.iter().map(|e| read(&p, e).unwrap()).collect();
            assert_eq!(got, [jpeg("gray.jpg"), jpeg("rgb.jpg"), jpeg("huff.jpg")], "{f}");
            assert!(is_tar(&std::fs::read(&p).unwrap()), "{f}");
        }
    }

    #[test]
    fn broken_or_cut_short_tars_say_so() {
        let whole = tar(&[(b"p1.jpg", &[7u8; 700], b'0'), (b"p2.jpg", b"x", b'0')]);
        // A header damaged.
        let mut bad = whole.clone();
        bad[20] ^= 1;
        assert_eq!(list(&tmp("bad", &bad)).err().unwrap(), broken_note());
        // Cut inside a file's bytes.
        assert_eq!(list(&tmp("cut", &whole[..900])).err().unwrap(), broken_note());
        // Without its zero blocks (some writers stop there): whole all the same.
        let ends = &whole[..whole.len() - 1024];
        assert_eq!(list(&tmp("noend", ends)).unwrap().len(), 2);
        // A size that runs past the end of the file.
        let mut big = whole.clone();
        let h = header(b"p1.jpg", 1 << 30, b'0');
        big[..512].copy_from_slice(&h);
        assert_eq!(list(&tmp("big", &big)).err().unwrap(), broken_note());
        for t in ["bad", "cut", "noend", "big"] {
            let _ = std::fs::remove_file(std::env::temp_dir().join(format!("kpw6-tar-{t}-{}.cbt", std::process::id())));
        }
    }

    #[test]
    fn too_many_files_are_refused() {
        let p = tmp("many", &tar(&[(b"1", b"", b'0'), (b"2", b"", b'0'), (b"3", b"", b'0'), (b"4", b"", b'0')]));
        assert_eq!(list_max(&p, 4).unwrap().len(), 4);
        let e = list_max(&p, 3).err().unwrap();
        assert!(e.contains("超过 3 个") && e.contains(".cbz"), "{e}");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn numbers_in_octal_and_base_256() {
        assert_eq!(number(b"00000001750\0"), Some(1000));
        assert_eq!(number(b"   1750 \0\0\0\0"), Some(1000));
        assert_eq!(number(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0]), Some(0x1000));
        assert_eq!(number(b"12x\0"), None);
    }
}
