//! Direct, encrypted mod transfer between clients.
//!
//! Peers speak the Noise IK handshake over TCP, using the X25519 keys each
//! client registers with the server. The downloader must know the serving
//! peer's key up front (so it cannot be handed to an impostor), and a peer only
//! serves downloaders whose key the server lists (so only group members get
//! files).
//!
//! Any client holding a zip can serve it, not just the mod's host: the
//! downloader checks what it receives against the hash the server lists.
//!
//! Wire format: every Noise message is prefixed with its length as a
//! big-endian u16. After the handshake the downloader sends one JSON
//! [`Request`]; the peer replies with a JSON [`Reply`] followed, on success,
//! by the zip in as many messages as it takes.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const NOISE_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"sts2-modman/1";
/// Noise caps a message at 65535 bytes, 16 of which are the authentication tag.
const MAX_MESSAGE: usize = 65535;
const MAX_PLAINTEXT: usize = MAX_MESSAGE - 16;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_PEER_REFRESH: Duration = Duration::from_secs(10);

/// A zipped mod this client can serve: one it hosts, or a copy it downloaded.
pub struct Served {
    pub sha256: String,
    /// The zip file on disk.
    pub path: PathBuf,
}

/// State shared between the sync loop (writer) and the listener (reader).
#[derive(Default)]
pub struct Shared {
    /// Mods this client can serve, by name.
    pub served: Mutex<HashMap<String, Served>>,
    /// Hex public keys of every client registered with the server.
    pub peers: Mutex<HashSet<String>>,
    /// For looking up a peer that registered after the last sync: the server,
    /// and when it was last asked on a peer's behalf.
    pub lookup: Mutex<Option<(crate::api::Server, Option<Instant>)>>,
}

impl Shared {
    fn knows(&self, peer: &str) -> bool {
        self.peers.lock().unwrap().contains(peer)
    }

    /// Re-read the client list from the server, so a client that has just
    /// joined is not turned away until our next sync. Rate-limited, because
    /// anyone who can reach the port can trigger it.
    fn refresh_peers(&self) {
        let mut lookup = self.lookup.lock().unwrap();
        let Some((server, last)) = lookup.as_mut() else { return };
        if last.is_some_and(|at| at.elapsed() < MIN_PEER_REFRESH) {
            return;
        }
        *last = Some(Instant::now());
        if let Ok(clients) = server.clients() {
            *self.peers.lock().unwrap() = clients.into_iter().map(|c| c.public_key).collect();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    name: String,
    /// The version the downloader expects, so a peer with another version says so
    /// instead of sending something that will fail verification.
    sha256: String,
}

/// `Ok` carries the number of bytes that follow.
type Reply = Result<u64, String>;

pub fn generate_keypair() -> Result<snow::Keypair> {
    Ok(builder()?.generate_keypair()?)
}

fn builder<'a>() -> Result<snow::Builder<'a>> {
    Ok(snow::Builder::new(NOISE_PARAMS.parse()?))
}

fn write_frame(stream: &mut TcpStream, data: &[u8]) -> Result<()> {
    stream.write_all(&(data.len() as u16).to_be_bytes())?;
    stream.write_all(data)?;
    Ok(())
}

fn read_frame(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 2];
    stream.read_exact(&mut len)?;
    let mut data = vec![0u8; u16::from_be_bytes(len) as usize];
    stream.read_exact(&mut data)?;
    Ok(data)
}

/// An established encrypted connection.
struct Channel {
    stream: TcpStream,
    noise: snow::TransportState,
    buf: Vec<u8>,
}

impl Channel {
    fn new(stream: TcpStream, noise: snow::TransportState) -> Self {
        Channel { stream, noise, buf: vec![0u8; MAX_MESSAGE] }
    }

    fn send(&mut self, plaintext: &[u8]) -> Result<()> {
        let n = self.noise.write_message(plaintext, &mut self.buf)?;
        write_frame(&mut self.stream, &self.buf[..n])
    }

    fn recv(&mut self) -> Result<&[u8]> {
        let frame = read_frame(&mut self.stream)?;
        let n = self.noise.read_message(&frame, &mut self.buf)?;
        Ok(&self.buf[..n])
    }
}

fn prepare(stream: &TcpStream) -> Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)?;
    Ok(())
}

fn connect(addr: SocketAddr, private_key: &[u8], peer_key: &[u8]) -> Result<Channel> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    prepare(&stream)?;
    let mut handshake = builder()?
        .local_private_key(private_key)?
        .remote_public_key(peer_key)?
        .prologue(PROLOGUE)?
        .build_initiator()?;
    let mut buf = [0u8; 256];
    let n = handshake.write_message(&[], &mut buf)?;
    write_frame(&mut stream, &buf[..n])?;
    // Only the holder of the expected private key can read our message and
    // produce a valid reply; anyone else, or a peer that does not accept our
    // key, just hangs up.
    read_frame(&mut stream)
        .and_then(|reply| Ok(handshake.read_message(&reply, &mut buf)?))
        .context("handshake refused (not the expected peer, or it does not know this client yet)")?;
    Ok(Channel::new(stream, handshake.into_transport_mode()?))
}

fn accept(mut stream: TcpStream, private_key: &[u8], shared: &Shared) -> Result<Channel> {
    prepare(&stream)?;
    let mut handshake = builder()?
        .local_private_key(private_key)?
        .prologue(PROLOGUE)?
        .build_responder()?;
    let mut buf = [0u8; 256];
    handshake.read_message(&read_frame(&mut stream)?, &mut buf)?;
    let peer = hex::encode(handshake.get_remote_static().context("no peer key")?);
    if !shared.knows(&peer) {
        shared.refresh_peers();
    }
    ensure!(shared.knows(&peer), "unknown peer key {peer}");
    let n = handshake.write_message(&[], &mut buf)?;
    write_frame(&mut stream, &buf[..n])?;
    Ok(Channel::new(stream, handshake.into_transport_mode()?))
}

/// Download a mod's zip from one peer, trying each of its addresses in turn.
pub fn fetch(
    addrs: &[SocketAddr],
    private_key: &[u8],
    peer_key: &[u8],
    name: &str,
    sha256: &str,
    max_size: u64,
) -> Result<Vec<u8>> {
    let mut last_error = anyhow::anyhow!("peer has no address");
    for &addr in addrs {
        match fetch_from(addr, private_key, peer_key, name, sha256, max_size) {
            Ok(data) => return Ok(data),
            Err(e) => last_error = e.context(format!("fetching from {addr}")),
        }
    }
    Err(last_error)
}

fn fetch_from(
    addr: SocketAddr,
    private_key: &[u8],
    peer_key: &[u8],
    name: &str,
    sha256: &str,
    max_size: u64,
) -> Result<Vec<u8>> {
    let mut channel = connect(addr, private_key, peer_key)?;
    let request = Request { name: name.to_string(), sha256: sha256.to_string() };
    channel.send(&serde_json::to_vec(&request)?)?;
    let reply: Reply = serde_json::from_slice(channel.recv()?)?;
    let size = reply.map_err(|e| anyhow::anyhow!("peer refused: {e}"))?;
    ensure!(size <= max_size, "mod is too large ({size} bytes)");

    let mut data = Vec::with_capacity(size as usize);
    while (data.len() as u64) < size {
        let chunk = channel.recv()?;
        ensure!(!chunk.is_empty(), "peer sent an empty chunk");
        data.extend_from_slice(chunk);
    }
    ensure!(data.len() as u64 == size, "peer sent too much data");
    ensure!(hex::encode(Sha256::digest(&data)) == sha256, "checksum mismatch");
    Ok(data)
}

fn serve_one(stream: TcpStream, private_key: &[u8], shared: &Shared) -> Result<()> {
    let mut channel = accept(stream, private_key, shared)?;
    let request: Request = serde_json::from_slice(channel.recv()?)?;
    let path = match shared.served.lock().unwrap().get(&request.name) {
        None => Err("no copy of that mod here".to_string()),
        Some(s) if s.sha256 != request.sha256 => Err("no copy of that version here".to_string()),
        Some(s) => Ok(s.path.clone()),
    };
    let zip = path.and_then(|path| std::fs::read(path).map_err(|_| "copy is unavailable".to_string()));
    let reply: Reply = zip.as_ref().map(|zip| zip.len() as u64).map_err(String::clone);
    channel.send(&serde_json::to_vec(&reply)?)?;
    for chunk in zip.iter().flat_map(|zip| zip.chunks(MAX_PLAINTEXT)) {
        channel.send(chunk)?;
    }
    Ok(())
}

/// Bind the peer port, falling back to any free port if the preferred one is taken
/// (e.g. by a second instance on the same computer).
pub fn listen(preferred_port: u16) -> Result<(TcpListener, u16)> {
    // After a self-update the previous instance may still be letting go of the
    // port, so give it a moment before settling for another one.
    let preferred = (0..15).find_map(|attempt| {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(200));
        }
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, preferred_port)).ok()
    });
    let listener = preferred
        .map_or_else(|| TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)), Ok)
        .context("cannot open a port for peers")?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// Serve mods to peers forever, one thread per connection. `private_key` is
/// asked for each connection, since the key changes with the account; while
/// there is none, peers are turned away.
pub fn serve(listener: TcpListener, private_key: impl Fn() -> Option<Vec<u8>>, shared: Arc<Shared>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let Some(private_key) = private_key() else { continue };
        let shared = shared.clone();
        thread::spawn(move || {
            let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            if let Err(e) = serve_one(stream, &private_key, &shared) {
                eprintln!("peer {peer}: {e:#}");
            }
        });
    }
}

/// The LAN address this computer uses to reach the internet, if any.
pub fn local_ip() -> Option<std::net::IpAddr> {
    // Connecting a UDP socket sends nothing; it only makes the OS pick a route.
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

/// Addresses to try for reaching `peer`, most likely to work first.
pub fn candidate_addrs(peer: &crate::api::RemoteClient, my_public_ip: std::net::IpAddr) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    // Same public address means we are probably behind the same router (or on
    // the same computer), where the LAN address is the one that works.
    if peer.public_ip == my_public_ip {
        addrs.extend(peer.local_ip.map(|ip| SocketAddr::new(ip, peer.port)));
    }
    addrs.push(SocketAddr::new(peer.public_ip, peer.port));
    addrs.dedup();
    addrs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer on a loopback port serving one mod to `allowed` downloaders.
    fn host(allowed: &[&snow::Keypair]) -> (SocketAddr, snow::Keypair, String) {
        let key = generate_keypair().unwrap();
        let zip: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let sha256 = hex::encode(Sha256::digest(&zip));
        let path = std::env::temp_dir().join(format!("modman-test-{}.zip", hex::encode(&key.public)));
        std::fs::write(&path, zip).unwrap();
        let shared = Arc::new(Shared::default());
        let served = Served { sha256: sha256.clone(), path };
        shared.served.lock().unwrap().insert("Mod".into(), served);
        *shared.peers.lock().unwrap() = allowed.iter().map(|k| hex::encode(&k.public)).collect();
        let (listener, port) = listen(0).unwrap();
        let private = key.private.clone();
        thread::spawn(move || serve(listener, move || Some(private.clone()), shared));
        (SocketAddr::from((Ipv4Addr::LOCALHOST, port)), key, sha256)
    }

    #[test]
    fn registered_peer_downloads_the_mod() {
        let me = generate_keypair().unwrap();
        let (addr, host_key, sha256) = host(&[&me]);
        let data = fetch(&[addr], &me.private, &host_key.public, "Mod", &sha256, 1 << 20).unwrap();
        assert_eq!(data.len(), 200_000);
    }

    #[test]
    fn unregistered_peer_is_refused() {
        let (me, friend) = (generate_keypair().unwrap(), generate_keypair().unwrap());
        let (addr, host_key, sha256) = host(&[&friend]);
        assert!(fetch(&[addr], &me.private, &host_key.public, "Mod", &sha256, 1 << 20).is_err());
    }

    #[test]
    fn impostor_host_is_rejected() {
        let me = generate_keypair().unwrap();
        let (addr, _, sha256) = host(&[&me]);
        let expected_host = generate_keypair().unwrap();
        let err = fetch(&[addr], &me.private, &expected_host.public, "Mod", &sha256, 1 << 20).unwrap_err();
        assert!(format!("{err:#}").contains("handshake refused"), "{err:#}");
    }

    #[test]
    fn stale_version_and_unknown_mod_are_refused() {
        let me = generate_keypair().unwrap();
        let (addr, host_key, sha256) = host(&[&me]);
        let stale = "0".repeat(64);
        let err = fetch(&[addr], &me.private, &host_key.public, "Mod", &stale, 1 << 20).unwrap_err();
        assert!(format!("{err:#}").contains("no copy of that version"), "{err:#}");
        let err = fetch(&[addr], &me.private, &host_key.public, "Other", &sha256, 1 << 20).unwrap_err();
        assert!(format!("{err:#}").contains("no copy of that mod"), "{err:#}");
    }

    #[test]
    fn oversized_mod_is_refused() {
        let me = generate_keypair().unwrap();
        let (addr, host_key, sha256) = host(&[&me]);
        assert!(fetch(&[addr], &me.private, &host_key.public, "Mod", &sha256, 1000).is_err());
    }
}
