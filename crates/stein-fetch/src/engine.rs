//! The engine: URLs in, bodies out.
//!
//! One state machine per fetch, all driven from one thread by `stein_io`. A
//! fetch in flight costs a job slot, a socket and an operation, not a thread,
//! so forty feeds refresh concurrently on a machine doing something else.
//!
//! ```text
//! Resolving --> Connecting --> Securing --> Talking --> Done
//!      ^                                        |
//!      +---------------- redirect --------------+
//! ```
//!
//! `Securing` is skipped for `http`, and `Resolving` for a URL that already
//! names an address.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::RawFd;
use std::time::Duration;

use stein_http::{Client, ConnId, Event, Millis, Request, RequestId};
use stein_io::op::Kind;
use stein_io::{Buf, Completion, Io, IoError};
use stein_tls::Tls;

use crate::error::FetchError;
use crate::resolv::{self, Answer};

/// Where one fetch has got to.
///
/// A plain tag: everything a phase needs sits in the job beside it, so a
/// transition is an assignment and not a reallocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Resolving,
    Connecting,
    Securing,
    Talking,
    Done,
    Failed,
}

/// Identifies a fetch.
pub type JobId = usize;

/// What a server gave for telling whether a resource has changed.
///
/// Opaque. An `ETag` in particular is the server's own bookkeeping and must go
/// back exactly as it arrived, weak prefix, quotes and all; reformatting one
/// is how a conditional request silently stops matching.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl Validators {
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

/// What a finished fetch produced.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    /// Where the body actually came from, which is not what was asked for if
    /// anything redirected.
    pub url: String,
    /// What to send next time to ask whether this has changed. Empty when the
    /// server offered nothing, which means every poll will fetch the body.
    pub validators: Validators,
    /// The server said nothing has changed since the validators were issued.
    ///
    /// A success, not a failure, and the body is empty because there is no new
    /// one. The caller keeps whatever it already had. This is the whole point
    /// of a conditional request and the case a poller hits almost every time.
    pub not_modified: bool,
}

/// A finished fetch, successful or not.
#[derive(Debug)]
pub struct Done {
    pub job: JobId,
    pub result: Result<Response, FetchError>,
}

/// A finished name lookup.
#[derive(Debug)]
pub struct Lookup {
    pub job: JobId,
    pub result: Result<IpAddr, FetchError>,
}

/// Policy, not capacity. Capacity is the storage handed to the driver and the
/// client.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub max_redirects: u8,
    pub max_body: usize,
    /// Follow a redirect that lands on another host.
    ///
    /// Off. A `Location` comes from whoever answered, and `//evil.example/x`
    /// is a legal reference that changes host. Following one is sometimes
    /// wanted and never the safe default.
    pub cross_host_redirects: bool,
    /// Ask for gzip and decode it.
    pub accept_gzip: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            max_redirects: 5,
            max_body: 8 << 20,
            cross_host_redirects: false,
            accept_gzip: true,
        }
    }
}

struct Job {
    phase: Phase,
    url: String,
    host: String,
    port: u16,
    path: String,
    https: bool,
    redirects: u8,
    fd: RawFd,
    conn: Option<ConnId>,
    req: Option<RequestId>,
    tls: Option<Box<Tls>>,
    status: u16,
    body: Vec<u8>,
    gzipped: bool,
    /// What to send, from a previous fetch of this URL.
    send: Validators,
    /// What came back, to keep for next time.
    got: Validators,
    location: Option<String>,
    error: Option<FetchError>,
    /// Only the name is wanted, so the answer ends the job.
    lookup: bool,
    /// Already reported. Both a failure and a completion can reach `retire`
    /// for the same job, and delivering two answers for one fetch would be
    /// worse than delivering none.
    retired: bool,
}

impl Job {
    fn fail(&mut self, e: FetchError) {
        if self.error.is_none() {
            self.error = Some(e);
        }
        self.phase = Phase::Failed;
    }

    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Done | Phase::Failed)
    }
}

/// Bytes moved between socket, TLS and HTTP in one go.
const CHUNK: usize = 16 << 10;

/// The largest DNS reply kept, EDNS included.
const DNS_REPLY_MAX: usize = 4096;
/// Job and result tables are reserved for this many, so a caller that
/// keeps a few fetches going never grows them.
const RESERVED_JOBS: usize = 64;

/// The engine.
pub struct Fetch<'a> {
    io: Io,
    http: Client<'a>,
    tls: Option<std::sync::Arc<rustls::ClientConfig>>,
    cfg: Config,
    jobs: Vec<Job>,
    /// Jobs by the operation they are waiting on, for work whose descriptor is
    /// not known until it completes.
    by_op: HashMap<u64, JobId>,
    /// Jobs by the descriptor they own.
    by_fd: HashMap<RawFd, JobId>,
    /// Jobs by the DNS query they asked.
    by_query: HashMap<u16, JobId>,
    /// The query as sent, kept so a reply can be checked against it.
    asked: HashMap<u16, String>,
    servers: Vec<SocketAddr>,
    dns_fd: Option<RawFd>,
    finished: Vec<Done>,
    lookups: Vec<Lookup>,
    clock: u64,
    seed: u16,
}

impl<'a> Fetch<'a> {
    /// Build an engine on a driver and a client the caller made.
    ///
    /// Both are handed in rather than built here because both borrow storage
    /// the caller sized, which is where the ceiling on concurrency honestly
    /// lives.
    pub fn new(io: Io, http: Client<'a>, cfg: Config) -> Fetch<'a> {
        Fetch {
            io,
            http,
            tls: None,
            cfg,
            jobs: Vec::with_capacity(RESERVED_JOBS),
            by_op: HashMap::with_capacity(RESERVED_JOBS),
            by_fd: HashMap::new(),
            by_query: HashMap::new(),
            asked: HashMap::new(),
            servers: resolv::nameservers(),
            dns_fd: None,
            finished: Vec::with_capacity(RESERVED_JOBS),
            lookups: Vec::with_capacity(RESERVED_JOBS),
            clock: 0,
            seed: 0x9e37,
        }
    }

    /// Ask these resolvers rather than the system's.
    pub fn with_servers(mut self, servers: Vec<SocketAddr>) -> Fetch<'a> {
        self.servers = servers;
        self
    }

    /// Enable https. Without it an https URL fails rather than quietly being
    /// fetched in the clear.
    pub fn with_tls(mut self) -> Result<Fetch<'a>, FetchError> {
        self.tls = Some(stein_tls::config()?);
        Ok(self)
    }

    /// The one descriptor everything in flight is behind.
    ///
    /// Readable when there is work to do, so a caller with its own event loop,
    /// a window for instance, can wait on this alongside its own descriptors
    /// and never know how many sockets are behind it.
    ///
    /// Call [`Fetch::flush`] before waiting on it: submissions are batched, and
    /// work that has not reached the kernel cannot make it readable.
    pub fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.io.as_fd()
    }

    /// Hand queued work to the kernel without waiting for any of it.
    pub fn flush(&mut self) -> Result<(), FetchError> {
        self.io.flush().map_err(FetchError::Io)
    }

    pub fn in_flight(&self) -> usize {
        self.jobs.iter().filter(|j| j.live()).count()
    }

    /// The driver, for a caller that runs its own sockets on it as well.
    /// Their completions come back from [`Fetch::poll_into`].
    pub fn io(&mut self) -> &mut Io {
        &mut self.io
    }

    /// Resolve a name and nothing more, for a protocol this crate does not
    /// speak. A literal address answers at once.
    pub fn lookup(&mut self, host: &str) -> JobId {
        let job = self.free_job();
        self.jobs[job] = Job {
            phase: Phase::Resolving,
            url: String::new(),
            host: host.to_string(),
            port: 0,
            path: String::new(),
            https: false,
            redirects: 0,
            fd: -1,
            conn: None,
            req: None,
            tls: None,
            status: 0,
            body: Vec::new(),
            gzipped: false,
            send: Validators::default(),
            got: Validators::default(),
            location: None,
            error: None,
            lookup: true,
            retired: false,
        };
        self.begin(job);
        job
    }

    /// A job slot to reuse: one whose fetch was reported, else a new one.
    /// So a caller that fetches for ever sees ids come round again rather
    /// than the table growing without bound.
    fn free_job(&mut self) -> JobId {
        if let Some(i) = self.jobs.iter().position(|j| j.retired) {
            return i;
        }
        self.jobs.push(Job {
            phase: Phase::Failed,
            url: String::new(),
            host: String::new(),
            port: 0,
            path: String::new(),
            https: false,
            redirects: 0,
            fd: -1,
            conn: None,
            req: None,
            tls: None,
            status: 0,
            body: Vec::new(),
            gzipped: false,
            send: Validators::default(),
            got: Validators::default(),
            location: None,
            error: None,
            lookup: false,
            retired: true,
        });
        self.jobs.len() - 1
    }

    /// Take a finished lookup.
    pub fn next_lookup(&mut self) -> Option<Lookup> {
        self.lookups.pop()
    }

    /// Start a GET.
    pub fn get(&mut self, url: &str) -> Result<JobId, FetchError> {
        self.get_since(url, Validators::default())
    }

    /// Start a GET that asks only for what changed.
    ///
    /// With validators from a previous fetch the server may answer `304` and
    /// no body at all, which for a feed polled every few minutes is almost
    /// every request. It is the difference between a reader that costs its
    /// sources bandwidth and one that does not.
    pub fn get_since(&mut self, url: &str, validators: Validators) -> Result<JobId, FetchError> {
        let parts = split(url)?;
        let job = self.free_job();
        self.jobs[job] = Job {
            phase: Phase::Resolving,
            url: url.to_string(),
            host: parts.host,
            port: parts.port,
            path: parts.path,
            https: parts.https,
            redirects: 0,
            fd: -1,
            conn: None,
            req: None,
            tls: None,
            status: 0,
            body: Vec::new(),
            gzipped: false,
            send: validators,
            got: Validators::default(),
            location: None,
            error: None,
            lookup: false,
            retired: false,
        };
        self.begin(job);
        Ok(job)
    }

    /// Take a finished fetch.
    pub fn next_done(&mut self) -> Option<Done> {
        self.finished.pop()
    }

    /// Wait for progress, then make it.
    pub fn poll(&mut self, timeout: Option<Duration>) -> Result<(), FetchError> {
        self.io.flush()?;
        self.io.tick(timeout)?;
        self.clock = self.clock.wrapping_add(1);
        while let Some(c) = self.io.next_completion() {
            if let Some(c) = self.on_io(c) {
                self.drop_buf(c.buf);
            }
        }
        self.drain_http();
        Ok(())
    }

    /// [`Fetch::poll`] for a driver shared with the caller: completions for
    /// descriptors and operations this engine did not start are pushed to
    /// `others`, buffers and all, rather than dropped.
    pub fn poll_into(
        &mut self,
        timeout: Option<Duration>,
        others: &mut Vec<Completion>,
    ) -> Result<(), FetchError> {
        self.io.flush()?;
        self.io.tick(timeout)?;
        self.clock = self.clock.wrapping_add(1);
        while let Some(c) = self.io.next_completion() {
            if let Some(c) = self.on_io(c) {
                others.push(c);
            }
        }
        self.drain_http();
        Ok(())
    }

    // ---- starting -------------------------------------------------------

    fn begin(&mut self, job: JobId) {
        let host = self.jobs[job].host.clone();
        // An address needs no resolving, and asking a resolver about one is a
        // good way to get a surprising answer.
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.resolved(job, ip);
            return;
        }
        if let Err(e) = self.resolve(job) {
            self.jobs[job].fail(e);
            self.retire(job);
        }
    }

    fn resolve(&mut self, job: JobId) -> Result<(), FetchError> {
        let fd = self.dns_socket()?;
        let id = self.fresh_id();
        let host = self.jobs[job].host.clone();
        let mut wire = [0u8; 512];
        let n = resolv::question(&host, resolv::kind_for(false), id, &mut wire)?;
        let b = self.io.alloc()?;
        self.io.buf_mut(&b)[..n].copy_from_slice(&wire[..n]);
        self.io.send(fd, b, n as u32)?;
        self.by_query.insert(id, job);
        self.asked.insert(id, host);
        self.jobs[job].phase = Phase::Resolving;
        Ok(())
    }

    /// The shared socket to the first resolver, opened on first use.
    fn dns_socket(&mut self) -> Result<RawFd, FetchError> {
        if let Some(fd) = self.dns_fd {
            return Ok(fd);
        }
        let server = *self.servers.first().ok_or(FetchError::NoAddress)?;
        let fd = self.io.connect_udp(server)?;
        // Armed once and left armed: every reply for every job arrives here.
        self.io.recv(fd, true)?;
        self.dns_fd = Some(fd);
        Ok(fd)
    }

    /// A query id that is hard to guess.
    ///
    /// Not a counter. On a connected socket the id and the question are the
    /// only things an off-path forger must get right, and a counter hands over
    /// one of the two.
    fn fresh_id(&mut self) -> u16 {
        let mut x = self.seed ^ (self.clock as u16).rotate_left(7);
        x ^= x << 7;
        x ^= x >> 9;
        x ^= x << 8;
        self.seed = x.wrapping_add(0x9e37);
        x
    }

    /// The host has an address: connect, or for a lookup, report it.
    fn resolved(&mut self, job: JobId, ip: IpAddr) {
        if !self.jobs[job].lookup {
            self.connect(job, ip);
            return;
        }
        self.jobs[job].phase = Phase::Done;
        self.jobs[job].retired = true;
        self.lookups.push(Lookup {
            job,
            result: Ok(ip),
        });
    }

    fn connect(&mut self, job: JobId, ip: IpAddr) {
        let addr = SocketAddr::new(ip, self.jobs[job].port);
        match self.io.connect(addr) {
            Ok(op) => {
                // The descriptor is only known once it completes, so the job
                // is found by operation until then.
                self.by_op.insert(op.to_user_data(), job);
                self.jobs[job].phase = Phase::Connecting;
            }
            Err(e) => {
                self.jobs[job].fail(FetchError::Io(e));
                self.retire(job);
            }
        }
    }

    // ---- io -------------------------------------------------------------

    /// Apply a completion, or hand it back if it is not this engine's.
    fn on_io(&mut self, c: Completion) -> Option<Completion> {
        if Some(c.fd) == self.dns_fd {
            self.on_dns(c);
            return None;
        }
        if c.kind == Kind::Connect {
            return self.on_connect(c);
        }
        let Some(&job) = self.by_fd.get(&c.fd) else {
            return Some(c);
        };
        match c.kind {
            Kind::Recv => self.on_recv(job, c),
            Kind::Send => self.on_send(job, c),
            _ => self.drop_buf(c.buf),
        }
        None
    }

    fn drop_buf(&mut self, buf: Option<Buf>) {
        if let Some(b) = buf {
            self.io.release(b);
        }
    }

    fn on_connect(&mut self, c: Completion) -> Option<Completion> {
        let Some(job) = self.by_op.remove(&c.op.to_user_data()) else {
            return Some(c);
        };
        if let Err(e) = c.result {
            self.jobs[job].fail(FetchError::Io(IoError::Kernel(e)));
            self.retire(job);
            return None;
        }
        self.jobs[job].fd = c.fd;
        self.by_fd.insert(c.fd, job);
        if let Err(e) = self.io.recv(c.fd, true) {
            self.jobs[job].fail(FetchError::Io(e));
            self.retire(job);
            return None;
        }
        if self.jobs[job].https {
            self.start_tls(job);
            return None;
        }
        self.jobs[job].phase = Phase::Talking;
        self.send_request(job);
        None
    }

    fn on_send(&mut self, job: JobId, c: Completion) {
        self.drop_buf(c.buf);
        if let Err(e) = c.result {
            self.jobs[job].fail(FetchError::Io(IoError::Kernel(e)));
            self.retire(job);
        }
    }

    fn on_recv(&mut self, job: JobId, c: Completion) {
        let n = match c.result {
            Ok(n) => n,
            Err(e) => {
                self.drop_buf(c.buf);
                self.jobs[job].fail(FetchError::Io(IoError::Kernel(e)));
                self.retire(job);
                return;
            }
        };
        if n == 0 {
            self.drop_buf(c.buf);
            self.on_eof(job, c.fd);
            return;
        }
        let bytes = match &c.buf {
            Some(b) => self.io.filled(b).to_vec(),
            None => Vec::new(),
        };
        self.drop_buf(c.buf);
        self.feed(job, &bytes);
    }

    /// A peer that closed. Whether that ends the fetch depends on the phase.
    fn on_eof(&mut self, job: JobId, fd: RawFd) {
        if self.jobs[job].phase != Phase::Talking {
            self.jobs[job].fail(FetchError::Truncated);
            self.retire(job);
            return;
        }
        // In `Talking` the HTTP layer decides: only it knows whether a
        // response framed by `Content-Length` is complete.
        self.drain_http();
        // Draining may have finished this fetch, or sent it somewhere else. A
        // job that has moved to another socket is not truncated: `Connection:
        // close` on a redirect means exactly this, a close immediately after a
        // complete response, and treating it as a cut body would make every
        // redirect fail.
        if self.jobs[job].live() && self.jobs[job].fd == fd {
            self.jobs[job].fail(FetchError::Truncated);
            self.retire(job);
        }
    }

    /// Bytes off the socket, through TLS if there is any, into the client.
    fn feed(&mut self, job: JobId, bytes: &[u8]) {
        if self.jobs[job].tls.is_none() {
            self.deliver(job, bytes);
            return;
        }
        let r = self.feed_tls(job, bytes);
        self.attempt(job, r);
    }

    fn feed_tls(&mut self, job: JobId, bytes: &[u8]) -> Result<(), FetchError> {
        let mut at = 0usize;
        // A zero take means the session wants draining before it will accept
        // more, so it ends the loop rather than spinning on the same bytes.
        let mut took = 1usize;
        while at < bytes.len() && took > 0 {
            took = self.take_cipher(job, &bytes[at..])?;
            at += took;
            self.read_plain(job)?;
        }
        self.pump_tls(job)
    }

    /// Hand ciphertext to the session. Zero means it wants draining first.
    fn take_cipher(&mut self, job: JobId, bytes: &[u8]) -> Result<usize, FetchError> {
        let Some(tls) = self.jobs[job].tls.as_mut() else {
            return Ok(0);
        };
        Ok(tls.received(bytes)?)
    }

    /// Drain decrypted application data into the client.
    fn read_plain(&mut self, job: JobId) -> Result<(), FetchError> {
        while self.plain_step(job)? {}
        Ok(())
    }

    /// One run of plaintext into the client. False when there is no more.
    fn plain_step(&mut self, job: JobId) -> Result<bool, FetchError> {
        let mut plain = [0u8; CHUNK];
        let Some(tls) = self.jobs[job].tls.as_mut() else {
            return Ok(false);
        };
        let n = tls.read_plain(&mut plain)?;
        if n == 0 {
            return Ok(false);
        }
        self.deliver(job, &plain[..n]);
        Ok(true)
    }

    fn deliver(&mut self, job: JobId, bytes: &[u8]) {
        let Some(conn) = self.jobs[job].conn else {
            return;
        };
        let now = Millis(self.clock);
        if self.http.handle_input(conn, now, bytes).is_err() {
            self.jobs[job].fail(FetchError::Truncated);
            self.retire(job);
            return;
        }
        // Body bytes stay in the client's block until they are polled past,
        // so each run is taken as it comes and the block never fills behind
        // bodies nobody read.
        while let Some(e) = self.http.poll_event() {
            self.on_http(e);
        }
    }

    // ---- tls ------------------------------------------------------------

    fn start_tls(&mut self, job: JobId) {
        let Some(cfg) = self.tls.clone() else {
            self.jobs[job].fail(FetchError::BadScheme);
            self.retire(job);
            return;
        };
        let host = self.jobs[job].host.clone();
        let session = match Tls::connect(&cfg, &host) {
            Ok(t) => t,
            Err(e) => return self.give_up(job, FetchError::Tls(e)),
        };
        self.jobs[job].tls = Some(Box::new(session));
        self.jobs[job].phase = Phase::Securing;
        let r = self.pump_tls(job);
        self.attempt(job, r);
    }

    /// Move ciphertext out, and notice when the handshake finishes.
    fn pump_tls(&mut self, job: JobId) -> Result<(), FetchError> {
        while self.cipher_step(job)? {}
        let settled = self.jobs[job]
            .tls
            .as_ref()
            .is_some_and(|t| !t.is_handshaking());
        if settled && self.jobs[job].phase == Phase::Securing {
            self.jobs[job].phase = Phase::Talking;
            self.send_request(job);
        }
        Ok(())
    }

    /// One run of ciphertext onto the wire. False when there is no more.
    fn cipher_step(&mut self, job: JobId) -> Result<bool, FetchError> {
        let mut out = [0u8; CHUNK];
        let Some(tls) = self.jobs[job].tls.as_mut() else {
            return Ok(false);
        };
        let n = tls.transmit(&mut out)?;
        if n == 0 {
            return Ok(false);
        }
        self.write_raw(job, &out[..n])?;
        Ok(true)
    }

    // ---- http -----------------------------------------------------------

    fn send_request(&mut self, job: JobId) {
        let r = self.open_and_submit(job);
        self.attempt(job, r);
    }

    fn open_and_submit(&mut self, job: JobId) -> Result<(), FetchError> {
        let conn = self.http.open().map_err(|_| FetchError::Busy)?;
        self.jobs[job].conn = Some(conn);
        let req = Request {
            method: "GET".to_string(),
            path: self.jobs[job].path.clone(),
            host: self.jobs[job].host.clone(),
        };
        // Held here so the borrowed headers below outlive the call.
        let etag = self.jobs[job].send.etag.clone();
        let since = self.jobs[job].send.last_modified.clone();
        let mut extra = headers(self.cfg.accept_gzip);
        if let Some(v) = &etag {
            extra.push(stein_http::header::Header::new("If-None-Match", v));
        }
        if let Some(v) = &since {
            extra.push(stein_http::header::Header::new("If-Modified-Since", v));
        }
        let id = self
            .http
            .submit_with(conn, Millis(self.clock), req, &extra)
            .map_err(|_| FetchError::Busy)?;
        self.jobs[job].req = Some(id);
        self.push_out(job)
    }

    /// Take whatever the client owes this connection and put it on the wire.
    fn push_out(&mut self, job: JobId) -> Result<(), FetchError> {
        let Some(conn) = self.jobs[job].conn else {
            return Ok(());
        };
        while self.out_step(job, conn)? {}
        Ok(())
    }

    /// One run of request bytes onto the wire. False when there is no more.
    fn out_step(&mut self, job: JobId, conn: ConnId) -> Result<bool, FetchError> {
        let mut out = [0u8; CHUNK];
        let Some(n) = self.http.poll_transmit_on(conn, &mut out) else {
            return Ok(false);
        };
        self.write(job, &out[..n])?;
        Ok(true)
    }

    /// Plaintext out, encrypted first if the job is secured.
    fn write(&mut self, job: JobId, bytes: &[u8]) -> Result<(), FetchError> {
        if self.jobs[job].tls.is_none() {
            return self.write_raw(job, bytes);
        }
        let Some(tls) = self.jobs[job].tls.as_mut() else {
            return Ok(());
        };
        tls.write_plain(bytes)?;
        self.pump_tls(job)
    }

    /// Straight to the socket.
    fn write_raw(&mut self, job: JobId, bytes: &[u8]) -> Result<(), FetchError> {
        let fd = self.jobs[job].fd;
        if fd < 0 {
            return Ok(());
        }
        for part in bytes.chunks(self.io.bufs().size() as usize) {
            let b = self.io.alloc()?;
            self.io.buf_mut(&b)[..part.len()].copy_from_slice(part);
            self.io.send(fd, b, part.len() as u32)?;
        }
        Ok(())
    }

    /// Turn client events into job progress.
    fn drain_http(&mut self) {
        while let Some(e) = self.http.poll_event() {
            self.on_http(e);
        }
        let waiting: Vec<JobId> = (0..self.jobs.len())
            .filter(|j| self.jobs[*j].live() && self.jobs[*j].conn.is_some())
            .collect();
        for job in waiting {
            let r = self.push_out(job);
            self.attempt(job, r);
        }
    }

    fn on_http(&mut self, e: Event) {
        match e {
            Event::Head {
                req,
                status,
                header_count,
                ..
            } => self.on_head(req, status, header_count),
            Event::Body { req, .. } => self.on_body(req),
            Event::Complete { req } => self.on_complete(req),
            Event::Failed { req, error } => self.on_http_error(req, FetchError::Http(error)),
            Event::TimedOut { req } => self.on_http_error(req, FetchError::TimedOut),
        }
    }

    fn job_of(&self, req: RequestId) -> Option<JobId> {
        self.jobs
            .iter()
            .position(|j| j.req == Some(req) && j.live())
    }

    fn on_head(&mut self, req: RequestId, status: u16, _headers: usize) {
        let Some(job) = self.job_of(req) else {
            return;
        };
        self.jobs[job].status = status;
        self.jobs[job].gzipped = self
            .http
            .header(req, "content-encoding")
            .is_some_and(is_gzip);
        self.jobs[job].location = self
            .http
            .header_str(req, "location")
            .map(|s| s.trim().to_string());
        self.jobs[job].got = Validators {
            etag: self.http.header_str(req, "etag").and_then(keepable),
            last_modified: self
                .http
                .header_str(req, "last-modified")
                .and_then(keepable),
        };
    }

    fn on_body(&mut self, req: RequestId) {
        let Some(job) = self.job_of(req) else {
            return;
        };
        let bytes = self.http.body(req);
        if self.jobs[job].body.len() + bytes.len() > self.cfg.max_body {
            self.jobs[job].fail(FetchError::TooLarge);
            self.retire(job);
            return;
        }
        self.jobs[job].body.extend_from_slice(bytes);
    }

    fn on_http_error(&mut self, req: RequestId, e: FetchError) {
        let Some(job) = self.job_of(req) else {
            return;
        };
        self.jobs[job].fail(e);
        self.retire(job);
    }

    fn on_complete(&mut self, req: RequestId) {
        let Some(job) = self.job_of(req) else {
            return;
        };
        if is_redirect(self.jobs[job].status) {
            self.follow(job);
            return;
        }
        // 304 carries no body by definition, so nothing is owed and nothing is
        // decoded. Falling through would try to gunzip an empty body that the
        // headers still describe as compressed.
        self.jobs[job].phase = Phase::Done;
        self.retire(job);
    }

    // ---- redirects ------------------------------------------------------

    fn follow(&mut self, job: JobId) {
        match self.next_hop(job) {
            Ok(url) => self.restart(job, url),
            Err(e) => {
                self.jobs[job].fail(e);
                self.retire(job);
            }
        }
    }

    fn next_hop(&mut self, job: JobId) -> Result<String, FetchError> {
        if self.jobs[job].redirects >= self.cfg.max_redirects {
            return Err(FetchError::TooManyRedirects);
        }
        let to = self.jobs[job]
            .location
            .clone()
            .ok_or(FetchError::BadRedirect)?;
        let mut out = vec![0u8; 8192];
        let n = stein_url::resolve(self.jobs[job].url.as_bytes(), to.as_bytes(), &mut out)
            .map_err(|_| FetchError::BadRedirect)?;
        let url = String::from_utf8_lossy(&out[..n]).to_string();
        let next = split(&url)?;
        if !self.cfg.cross_host_redirects && !next.host.eq_ignore_ascii_case(&self.jobs[job].host) {
            return Err(FetchError::BadRedirect);
        }
        Ok(url)
    }

    /// Start the same job again at a new URL, keeping its identity so the
    /// caller still sees one fetch.
    fn restart(&mut self, job: JobId, url: String) {
        self.release_socket(job);
        let Ok(parts) = split(&url) else {
            self.jobs[job].fail(FetchError::BadRedirect);
            self.retire(job);
            return;
        };
        // Validators belong to the resource that issued them, and across a
        // host boundary the new server has never seen them. Within one host
        // they must survive: a feed at `/feed` that redirects to `/feed/` is
        // entirely ordinary, and dropping them at the hop would make every
        // such feed unconditional for ever, which is most of them.
        let same_host = parts.host.eq_ignore_ascii_case(&self.jobs[job].host);
        if !same_host {
            self.jobs[job].send = Validators::default();
        }
        let j = &mut self.jobs[job];
        j.redirects += 1;
        j.url = url;
        j.host = parts.host;
        j.port = parts.port;
        j.path = parts.path;
        j.https = parts.https;
        j.status = 0;
        j.body.clear();
        j.gzipped = false;
        j.location = None;
        j.got = Validators::default();
        j.tls = None;
        j.error = None;
        j.retired = false;
        j.phase = Phase::Resolving;
        self.begin(job);
    }

    // ---- finishing ------------------------------------------------------

    /// Drop every index entry naming this job, so a late completion finds
    /// nothing rather than a job that has already answered.
    fn forget(&mut self, job: JobId) {
        self.by_op.retain(|_, j| *j != job);
        self.by_query.retain(|_, j| *j != job);
    }

    fn release_socket(&mut self, job: JobId) {
        let fd = self.jobs[job].fd;
        if fd >= 0 {
            self.by_fd.remove(&fd);
            self.io.close(fd);
            self.jobs[job].fd = -1;
        }
        if let Some(conn) = self.jobs[job].conn.take() {
            self.http.close(conn);
        }
        self.jobs[job].req = None;
    }

    fn retire(&mut self, job: JobId) {
        if self.jobs[job].retired {
            return;
        }
        self.jobs[job].retired = true;
        self.forget(job);
        self.release_socket(job);
        let result = self.outcome(job);
        self.finished.push(Done { job, result });
    }

    fn outcome(&mut self, job: JobId) -> Result<Response, FetchError> {
        if let Some(e) = self.jobs[job].error.take() {
            return Err(e);
        }
        let status = self.jobs[job].status;
        let raw = std::mem::take(&mut self.jobs[job].body);
        let fresh = status != NOT_MODIFIED;
        let body = match fresh && self.jobs[job].gzipped {
            true => gunzip(&raw, self.cfg.max_body)?,
            false => raw,
        };
        // A 304 issues no new validators, so the ones that were sent are still
        // the current ones. Handing back nothing would make the next poll
        // unconditional and undo the saving.
        let validators = match fresh {
            true => self.jobs[job].got.clone(),
            false => self.jobs[job].send.clone(),
        };
        Ok(Response {
            status,
            body: if fresh { body } else { Vec::new() },
            url: self.jobs[job].url.clone(),
            validators,
            not_modified: !fresh,
        })
    }

    // ---- dns ------------------------------------------------------------

    fn on_dns(&mut self, c: Completion) {
        if c.kind != Kind::Recv {
            self.drop_buf(c.buf);
            return;
        }
        let (fd, ended) = (c.fd, c.is_final());
        self.on_datagram(c);
        // An error, an ICMP refusal say, ended the receive every lookup shares. If it
        // cannot be armed again the next lookup opens a fresh socket.
        if ended && self.io.recv(fd, true).is_err() {
            self.io.close(fd);
            self.dns_fd = None;
        }
    }

    fn on_datagram(&mut self, c: Completion) {
        // A reply fits a datagram; copied to the stack rather than the heap
        // so a resolver's answer costs no allocation.
        let mut bytes = [0u8; DNS_REPLY_MAX];
        let n = match (c.result, &c.buf) {
            (Ok(n), Some(b)) if n > 0 => {
                let src = self.io.filled(b);
                let n = src.len().min(bytes.len());
                bytes[..n].copy_from_slice(&src[..n]);
                n
            }
            _ => {
                self.drop_buf(c.buf);
                return;
            }
        };
        self.drop_buf(c.buf);
        self.on_reply(&bytes[..n]);
    }

    fn on_reply(&mut self, bytes: &[u8]) {
        let Ok(head) = stein_dns::decode_header(bytes) else {
            return;
        };
        // Which job asked this. An id nobody asked about is a stray or a
        // forgery, and either way there is nothing to do with it.
        let Some(job) = self.by_query.remove(&head.id) else {
            return;
        };
        let Some(host) = self.asked.remove(&head.id) else {
            return;
        };
        let asked = stein_dns::Query::new(&host, resolv::kind_for(false), head.id);
        match resolv::answer(bytes, &asked) {
            Ok(Answer::Address(ip)) => self.resolved(job, ip),
            Ok(Answer::NoSuchName) => self.give_up(job, FetchError::NoSuchHost),
            Ok(Answer::NoAddress) => self.give_up(job, FetchError::NoAddress),
            Err(e) => self.give_up(job, e),
        }
    }

    /// Fail a job if a step went wrong. The pattern is everywhere, and
    /// spelling it out each time is what pushes callers a level deeper.
    fn attempt(&mut self, job: JobId, r: Result<(), FetchError>) {
        if let Err(e) = r {
            self.give_up(job, e);
        }
    }

    fn give_up(&mut self, job: JobId, e: FetchError) {
        if self.jobs[job].lookup && !self.jobs[job].retired {
            self.jobs[job].fail(e);
            self.jobs[job].retired = true;
            self.lookups.push(Lookup {
                job,
                result: Err(self.jobs[job].error.take().unwrap_or(FetchError::NoAddress)),
            });
            return;
        }
        self.jobs[job].fail(e);
        self.retire(job);
    }
}

fn headers(gzip: bool) -> Vec<stein_http::header::Header<'static>> {
    let mut v = vec![stein_http::header::Header {
        name: "User-Agent",
        value: "stein-fetch/0.1",
    }];
    if gzip {
        v.push(stein_http::header::Header {
            name: "Accept-Encoding",
            value: "gzip",
        });
    }
    v
}

/// `304 Not Modified`.
const NOT_MODIFIED: u16 = 304;

/// Whether a validator is safe to keep and send back.
///
/// It is the server's own bytes going back into a request header, so a
/// control byte in one would be request splitting. Dropped rather than
/// rejected: a feed with a strange `ETag` should still be fetchable, just
/// unconditionally.
fn keepable(v: &str) -> Option<String> {
    let t = v.trim();
    if t.is_empty() || t.len() > 256 {
        return None;
    }
    if t.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(t.to_string())
}

fn is_gzip(v: &[u8]) -> bool {
    let v = core::str::from_utf8(v).unwrap_or("");
    v.trim().eq_ignore_ascii_case("gzip")
}

/// The statuses that name somewhere else to look.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Decompress, refusing a body that would exceed the ceiling.
///
/// The ceiling matters more here than anywhere: a small compressed body can
/// expand to an enormous one, and that is a bomb rather than a response.
fn gunzip(src: &[u8], max: usize) -> Result<Vec<u8>, FetchError> {
    let mut out = vec![0u8; max.min(1 << 20)];
    loop {
        match stein_flate::gunzip(src, &mut out) {
            Ok(n) => {
                out.truncate(n);
                return Ok(out);
            }
            Err(_) if out.len() < max => {
                let next = (out.len() * 4).min(max);
                out = vec![0u8; next];
            }
            Err(e) => return Err(FetchError::Encoding(e)),
        }
    }
}

/// The pieces of a URL the engine needs.
struct Parts {
    host: String,
    port: u16,
    path: String,
    https: bool,
}

fn split(url: &str) -> Result<Parts, FetchError> {
    let u = stein_url::parse(url.as_bytes()).map_err(FetchError::Url)?;
    let host = String::from_utf8_lossy(u.host()).to_string();
    let mut path = String::from_utf8_lossy(u.path()).to_string();
    if path.is_empty() {
        path.push('/');
    }
    if u.has_query() {
        path.push('?');
        path.push_str(&String::from_utf8_lossy(u.query()));
    }
    Ok(Parts {
        host,
        port: u.port(),
        path,
        https: u.scheme() == stein_url::Scheme::Https,
    })
}

#[cfg(test)]
mod tests;
