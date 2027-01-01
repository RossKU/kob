//! Ordinary static files, with independent digests for parts of large files.
//! The parts come from any mirror. What was verified stays in the output.

use super::transfer::Part;
use super::*;
use std::io::{Seek, SeekFrom, Write};

pub(super) const SIZE: u64 = 16 << 20;

fn part(name: &str, i: usize) -> String {
    format!("{name}.part-{i:08}")
}

pub(super) fn publish(path: &Path) -> Result<Entry> {
    let name = path.file_name().context("missing file name")?.to_str().context("invalid file name")?.to_owned();
    let mut entry = entry(path, name.clone())?;
    if entry.bytes <= SIZE {
        return Ok(entry);
    }
    let mut src = File::open(path)?;
    let mut data = vec![0; SIZE as usize];
    let mut remaining = entry.bytes;
    while remaining > 0 {
        let buf = &mut data[..remaining.min(SIZE) as usize];
        src.read_exact(buf)?;
        fs::write(path.with_file_name(part(&name, entry.chunks.len())), &*buf)?;
        entry.chunks.push(Hash32(*blake3::hash(buf).as_bytes()));
        remaining -= buf.len() as u64;
    }
    drop(src);
    // Only replace the private staged copy. The original database and record log stay intact.
    fs::remove_file(path)?;
    Ok(entry)
}

/// The parts of `f` that are not at `root` yet.
pub(super) fn missing(root: &Path, f: &Entry) -> io::Result<Vec<Part>> {
    let path = root.join(f.key());
    let mut file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path)?;
    if file.metadata()?.len() > f.bytes {
        file.set_len(f.bytes)?;
    }
    let digests = if f.chunks.is_empty() { std::slice::from_ref(&f.blake3) } else { &f.chunks[..] };
    let mut buf = Vec::new();
    let mut parts = Vec::new();
    for (i, digest) in digests.iter().enumerate() {
        let at = i as u64 * SIZE;
        let size = (f.bytes - at).min(SIZE);
        buf.clear();
        file.seek(SeekFrom::Start(at))?;
        Read::by_ref(&mut file).take(size).read_to_end(&mut buf)?;
        if buf.len() as u64 != size || blake3::hash(&buf).as_bytes() != &digest.0 {
            let key = if f.chunks.is_empty() { f.key() } else { part(&f.key(), i) };
            parts.push(Part { key, path: path.clone(), at, size, digest: *digest });
        }
    }
    Ok(parts)
}

pub(super) fn store(part: &Part, data: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).open(&part.path)?;
    file.seek(SeekFrom::Start(part.at))?;
    file.write_all(data)
}
