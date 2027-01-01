//! The files of a release, from static peers that only supply bytes. What arrives counts when its digest matches.

use super::*;
use crate::rpc::tls;
use anyhow::anyhow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How far a peer may fall behind its share of [`MIN_RATE`], and the most it may keep one read waiting.
const PATIENCE: Duration = Duration::from_secs(30);
/// Bytes per second that all peers together must reach. They send at the same time and share the line.
const MIN_RATE: u64 = 256 << 10;
/// Seconds until a peer that did not answer is asked again, by the number of its failures in a row. The last one repeats
/// while another peer has something to send.
const PAUSES: [u64; 5] = if cfg!(test) { [0, 0, 0, 0, 1] } else { [5, 15, 30, 60, 120] };
/// A part that did not arrive for this long is asked from one more peer.
const HEDGE: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(10) };
/// A peer without a valid copy of this many parts in a row has another release, or none.
const REFUSALS: usize = 3;
/// How long the peers without the newest release wait before they send an older one.
const HEAD_START: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 300 });

/// What an error is about, when it says nothing against the release. It is put on the error.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Why {
    /// The peer did not answer to the end, or is busy. It may come back, unlike one without the file or with another one.
    Busy,
    /// The node could not be asked about the release.
    Node,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Why::Busy => "no complete answer",
            Why::Node => "the node cannot check a release now",
        })
    }
}

pub(super) fn why(e: &anyhow::Error) -> Option<&Why> {
    e.downcast_ref()
}

/// Opens the file `name` of `peer`, which has at most `cap` bytes, and returns its length too. `sharing` is the number of
/// peers that send at the same time.
///
/// Static peers serve ordinary files with Content-Length. No directory discovery, redirects, credentials, content decoding
/// or peer-provided URLs.
fn source(peer: &str, name: &str, cap: u64, sharing: usize) -> Result<(u64, Box<dyn Read>)> {
    if !peer.contains("://") {
        let path = Path::new(peer).join(name);
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() <= cap, "invalid local archive file");
        return Ok((meta.len(), Box::new(File::open(path)?)));
    }
    ensure!(!peer.contains(['@', '#', '?', '\\']) && peer.bytes().all(|c| c.is_ascii_graphic()), "invalid peer URL");
    let url = format!("{}/{name}", peer.trim_end_matches('/'));
    let t = tls::target(&url).map_err(anyhow::Error::msg)?;
    ensure!(url.starts_with("https://") || (url.starts_with("http://") && t.host == "127.0.0.1"), "use HTTPS or loopback HTTP");
    // With room for the headers.
    let mut s =
        tls::connect_paced(&t, cap + 16384, MIN_RATE / sharing as u64, PATIENCE).map_err(anyhow::Error::msg).context(Why::Busy)?;
    let host = if t.host.contains(':') { format!("[{}]", t.host) } else { t.host };
    write!(s, "GET {} HTTP/1.1\r\nHost: {host}:{}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n", t.path, t.port)
        .context(Why::Busy)?;
    let mut reader = BufReader::new(s);
    let mut headers = reader.by_ref().take(16384);
    let mut line = String::new();
    if headers.read_line(&mut line).context(Why::Busy)? == 0 {
        return Err(anyhow!("peer closed the connection").context(Why::Busy));
    }
    match line.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()) {
        Some(200) => (),
        Some(n @ (408 | 425 | 429 | 500..=599)) => return Err(anyhow!("HTTP status {n}").context(Why::Busy)),
        n => anyhow::bail!("peer did not return HTTP 200 (status {})", n.unwrap_or(0)),
    }
    let mut size = None;
    loop {
        line.clear();
        ensure!(headers.read_line(&mut line).context(Why::Busy)? > 0, "missing or oversized peer headers");
        if line == "\r\n" {
            break;
        }
        let (field, value) = line.split_once(':').context("invalid response header")?;
        ensure!(!field.eq_ignore_ascii_case("transfer-encoding"), "expected static file");
        if field.eq_ignore_ascii_case("content-length") {
            ensure!(size.is_none(), "ambiguous peer length");
            size = Some(value.trim().parse::<u64>()?);
        }
    }
    let bytes = size.context("peer must send Content-Length")?;
    ensure!(bytes <= cap, "peer file too large");
    Ok((bytes, Box::new(reader.take(bytes))))
}

/// The whole file `name` of `peer`, unless `stop` is set on the way.
fn read(peer: &str, name: &str, cap: u64, sharing: usize, stop: &AtomicBool) -> Result<Vec<u8>> {
    let (size, input) = source(peer, name, cap, sharing)?;
    let mut input = input.take(size);
    let mut data = Vec::with_capacity(size as usize);
    while input.by_ref().take(1 << 16).read_to_end(&mut data).context(Why::Busy)? > 0 {
        ensure!(!stop.load(Ordering::Relaxed), "not needed any more");
    }
    match size - data.len() as u64 {
        0 => Ok(data),
        n => Err(anyhow!("{n} bytes are missing").context(Why::Busy)),
    }
}

/// The file `name` of each of `peers`. One that does not answer is asked twice.
pub(super) fn from_each(peers: &[(String, &str)], cap: u64) -> Vec<Result<Vec<u8>>> {
    let never = AtomicBool::new(false);
    let ask = |peer: &str, name: &str| {
        // These are small. Their share of the line does not matter.
        let first = read(peer, name, cap, 1, &never);
        if first.as_ref().is_err_and(|e| why(e) == Some(&Why::Busy)) {
            std::thread::sleep(Duration::from_secs(PAUSES[0]));
            return read(peer, name, cap, 1, &never);
        }
        first
    };
    let ask = &ask;
    std::thread::scope(|s| {
        let asked: Vec<_> = peers.iter().map(|(peer, name)| s.spawn(move || ask(peer, name))).collect();
        asked.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow!("the request failed")))).collect()
    })
}

/// A file as the peers serve it, and where it belongs.
pub(super) struct Part {
    pub(super) key: String,
    pub(super) path: PathBuf,
    pub(super) at: u64,
    pub(super) size: u64,
    pub(super) digest: Hash32,
}

/// A release that is not complete here.
pub(super) struct Release {
    pub(super) root: PathBuf,
    /// Unix time. What is not here by then is of no use.
    pub(super) expires: u64,
    /// What is still missing at `root`.
    pub(super) parts: Vec<Part>,
}

/// A part that is not here yet.
struct Open {
    /// The peers that are sending it.
    senders: u32,
    /// When the first of them was asked.
    since: Instant,
}

struct Peer {
    at: String,
    sending: bool,
    /// Times in a row it did not answer, and when it is asked again.
    failures: usize,
    again: Instant,
    /// Parts it has no valid copy of, and how many of them in a row for each release.
    lacks: HashSet<usize>,
    refused: Vec<usize>,
}

impl Peer {
    fn refuses(&self, release: usize, part: usize) -> bool {
        self.refused[release] >= REFUSALS || self.lacks.contains(&part)
    }

    /// Whether it failed so often that nothing waits for it. It is still asked while another peer sends.
    fn silent(&self) -> bool {
        self.failures > PAUSES.len()
    }
}

/// Ends the threads that still wait for a peer when the transfer is over.
struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn is_full(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
}

/// Another program, a virus scanner say, can hold a file for a moment.
fn patiently(mut write: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    for _ in 0..3 {
        match write() {
            Err(e) if !is_full(&e) => std::thread::sleep(Duration::from_secs(1)),
            done => return done,
        }
    }
    write()
}

/// Completes one of `releases`, which are in the order of preference, and returns its index.
///
/// Every peer sends one part at a time. One that is slow or stalls holds up its own part only, and not for long: when no
/// part is left to begin with, a peer that is free is asked for one that another is sending. So no peer is rated.
///
/// A peer sends parts of the first release that it has. So one that alone has the newest release cannot hold up an older one
/// that the others have. The first release that is complete is as good as any.
///
/// On a full disk the directories in `spare` are removed, then those of releases that cannot be completed, then that of the
/// release with the most to come.
pub(super) fn fetch(
    releases: &[Release],
    peers: &[String],
    mut spare: Vec<PathBuf>,
    mut store: impl FnMut(&Part, &[u8]) -> io::Result<()>,
) -> Result<usize> {
    let begin = Instant::now();
    let sharing = peers.len();
    let parts: Vec<(usize, &Part)> = releases.iter().enumerate().flat_map(|(r, x)| x.parts.iter().map(move |p| (r, p))).collect();
    let parts = &parts;
    let mut peers: Vec<Peer> = peers
        .iter()
        .map(|at| Peer {
            at: at.clone(),
            sending: false,
            failures: 0,
            again: begin,
            lacks: HashSet::new(),
            refused: vec![0; releases.len()],
        })
        .collect();
    let mut alive: BTreeSet<usize> = (0..releases.len()).collect();
    let mut open: BTreeMap<usize, Open> = (0..parts.len()).map(|i| (i, Open { senders: 0, since: begin })).collect();
    let mut last = String::from("no peer");
    let mut failed = None;
    let mut minutes = 0;
    let (send, arrived) = mpsc::channel();
    let stop = Stop(Arc::new(AtomicBool::new(false)));
    loop {
        let missing = |r: usize| open.keys().filter(move |i| parts[**i].0 == r);
        if let Some(r) = alive.iter().find(|r| missing(**r).next().is_none()) {
            return Ok(*r);
        }
        let (clock, time) = (now()?, Instant::now());
        let hopeless = alive.iter().find_map(|r| {
            let lost = missing(*r).find(|i| peers.iter().all(|p| p.refuses(*r, **i)));
            let e = match lost {
                _ if clock >= releases[*r].expires => anyhow!("the release expired during the transfer"),
                Some(i) => anyhow!("no valid copy of {}: {last}", parts[*i].1.key),
                None => return None,
            };
            Some((*r, e))
        });
        if let Some((r, e)) = hopeless {
            tracing::warn!("{}: {e:#}", releases[r].root.display());
            alive.remove(&r);
            open.retain(|i, _| parts[*i].0 != r);
            spare.insert(0, releases[r].root.clone());
            // The first one is about the newest release.
            failed.get_or_insert(e);
            continue;
        }
        let Some(newest) = alive.first().copied() else { return Err(failed.context("no release")?) };
        if begin.elapsed().as_secs() / 60 > minutes {
            minutes = begin.elapsed().as_secs() / 60;
            for r in &alive {
                let left: u64 = missing(*r).map(|i| parts[*i].1.size).sum();
                tracing::info!("{}: {} MiB to come", releases[*r].root.display(), left >> 20);
            }
        }
        for (n, peer) in peers.iter_mut().enumerate().filter(|(_, p)| !p.sending && p.again <= time) {
            let next = open
                .iter_mut()
                .filter(|(i, o)| {
                    let release = parts[**i].0;
                    (release == newest || time.duration_since(begin) >= HEAD_START)
                        && (o.senders == 0 || time.duration_since(o.since) >= HEDGE * o.senders)
                        && !peer.refuses(release, **i)
                })
                .min_by_key(|(i, o)| (parts[**i].0, o.senders, **i));
            let Some((&i, part)) = next else { continue };
            if part.senders == 0 {
                part.since = time;
            }
            part.senders += 1;
            peer.sending = true;
            let (send, stop) = (send.clone(), stop.0.clone());
            let (at, key, size) = (peer.at.clone(), parts[i].1.key.clone(), parts[i].1.size);
            // Nobody waits for it once its part is here.
            std::thread::spawn(move || send.send((n, i, read(&at, &key, size, sharing, &stop))));
        }
        if peers.iter().all(|p| !p.sending && (p.silent() || open.keys().all(|i| p.refuses(parts[*i].0, *i)))) {
            let none = if peers.iter().all(Peer::silent) { "no peer answers" } else { "no peer with a valid copy answers" };
            return Err(anyhow!("{none}: {last}"));
        }
        let Ok((n, i, result)) = arrived.recv_timeout(Duration::from_secs(1)) else { continue };
        let (peer, (release, part)) = (&mut peers[n], parts[i]);
        peer.sending = false;
        if let Some(o) = open.get_mut(&i) {
            o.senders -= 1;
        }
        let result = result.and_then(|data| {
            let same = data.len() as u64 == part.size && blake3::hash(&data).as_bytes() == &part.digest.0;
            ensure!(same, "length or digest mismatch");
            Ok(data)
        });
        match result {
            Ok(data) => {
                (peer.failures, peer.refused[release]) = (0, 0);
                if !open.contains_key(&i) {
                    continue;
                }
                let Err(e) = patiently(|| store(part, &data)) else {
                    open.remove(&i);
                    continue;
                };
                // On a full disk the part is asked for again as long as there is something to remove.
                let full = is_full(&e);
                if full && spare.is_empty() && alive.len() > 1 {
                    let to_come = |r: &usize| open.keys().filter(|i| parts[**i].0 == *r).map(|i| parts[*i].1.size).sum::<u64>();
                    if let Some(r) = alive.iter().copied().max_by_key(to_come) {
                        alive.remove(&r);
                        open.retain(|i, _| parts[*i].0 != r);
                        spare.push(releases[r].root.clone());
                    }
                }
                match if full { spare.pop() } else { None } {
                    Some(dir) => {
                        tracing::warn!("{} is removed, the disk is full", dir.display());
                        let _ = fs::remove_dir_all(dir);
                    }
                    None => return Err(anyhow::Error::new(e).context(format!("cannot store {}", part.path.display()))),
                }
            }
            Err(e) => {
                last = format!("{e:#}");
                tracing::warn!("{} from {}: {last}", part.key, peer.at);
                if why(&e) == Some(&Why::Busy) {
                    peer.again = Instant::now() + Duration::from_secs(PAUSES[peer.failures.min(PAUSES.len() - 1)]);
                    peer.failures += 1;
                } else {
                    peer.failures = 0;
                    peer.lacks.insert(i);
                    peer.refused[release] += 1;
                }
            }
        }
    }
}
