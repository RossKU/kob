//! Ordinary static files, with independent digests for parts of large files.
//! A retry switches mirrors at the current part. Earlier verified bytes stay in the output.

use super::*;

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

pub(super) fn fetch(path: &Path, name: &str, f: &Entry, peers: &[String]) -> Result<()> {
    let mut out = File::create(path)?;
    let mut buf = Vec::with_capacity(SIZE as usize);
    let mut total = blake3::Hasher::new();
    for (i, expected) in f.chunks.iter().enumerate() {
        let key = part(name, i);
        let size = (f.bytes - i as u64 * SIZE).min(SIZE);
        let mut valid = false;
        for peer in peers.iter().chain(peers.iter()) {
            buf.clear();
            let read = source(peer, &key, size).and_then(|r| Ok(r.take(size).read_to_end(&mut buf)?));
            if read.is_ok() && buf.len() as u64 == size && blake3::hash(&buf).as_bytes() == &expected.0 {
                valid = true;
                break;
            }
        }
        ensure!(valid, "no valid copy of {key}");
        total.update(&buf);
        out.write_all(&buf)?;
    }
    ensure!(total.finalize().as_bytes() == &f.blake3.0, "reassembled file digest mismatch");
    out.sync_all()?;
    Ok(())
}
