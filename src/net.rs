// lode/net: the network seam a driver dials through — plain, proxied, or SSH.
//
// Every TCP driver asks the NetContext for the address to connect to. With no
// tunnel it returns the server's own host:port. With an SSH tunnel it stands up
// a LOCAL forwarder (a 127.0.0.1 listener) whose every accepted connection is
// bridged over an SSH `direct-tcpip` channel to the real DB endpoint — so the
// driver dials a local port and its whole DB conversation rides an ENCRYPTED SSH
// channel, with ZERO per-driver code. This is the encrypted path for engines
// with no native TLS (and a defence-in-depth option for those that have it).
//
// A required tunnel is NEVER silently bypassed: if the SSH session can't be
// established, connect fails rather than falling back to a direct link.

#[cfg(feature = "tunnel")]
use std::sync::Arc;

use crate::spec::{ProxySpec, TlsSpec, TunnelSpec};

/// How long reaching something may take before it is given up on: a TCP dial,
/// a proxy's handshake, an SSH session's handshake and authentication, and (in
/// the server) a driver's whole connect.
///
/// Without one an unreachable host is the operating system's two-minute SYN
/// retry, shown as a spinner — and an SSH rebuild runs under the session lock,
/// so one hung bastion stalled every connection riding on it. Thirty seconds by
/// default, which a slow link still fits in; `LODE_CONNECT_TIMEOUT` (seconds)
/// changes it, and `0` turns it off.
pub fn connect_timeout() -> Option<std::time::Duration> {
    match std::env::var("LODE_CONNECT_TIMEOUT").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(n) => Some(std::time::Duration::from_secs(n)),
        None => Some(std::time::Duration::from_secs(30)),
    }
}

/// `fut`, under [`connect_timeout`], with `what` naming it when time runs out.
pub async fn within<T>(
    what: impl std::fmt::Display,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match connect_timeout() {
        None => fut.await,
        Some(limit) => tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "{what} timed out after {}s (LODE_CONNECT_TIMEOUT)",
                limit.as_secs()
            ))
        }),
    }
}

/// An SSH host key this engine recorded on first sight (trust on first use).
///
/// Learning one is silent at the SSH layer — the handshake has no one to ask —
/// so it is queued here and the server says so on `daemon.log`, with the
/// fingerprint, and in the audit log. A person who never looks gets the same
/// connection as before; one who does can compare the fingerprint with the
/// server's before trusting what it serves.
#[derive(Debug, Clone)]
pub struct LearnedKey {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub algorithm: String,
    pub file: String,
}

static LEARNED: std::sync::Mutex<Vec<LearnedKey>> = std::sync::Mutex::new(Vec::new());

/// Every host key learned since the last call. Process-wide rather than per
/// connection, because a tunnel also rebuilds its session in the background and
/// a key learned there must still be told.
pub fn take_learned_keys() -> Vec<LearnedKey> {
    LEARNED.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

#[cfg(feature = "tunnel")]
fn note_learned(k: LearnedKey) {
    if let Ok(mut q) = LEARNED.lock() {
        q.push(k);
    }
}

/// What a dial really went through, as a sentence for the audit log and the
/// test stages. Assembled here because this is the only place that knows.
fn path_words(proxy: Option<&ProxySpec>, tunnelled: bool) -> String {
    match (proxy, tunnelled) {
        (None, false) => "plain TCP".into(),
        (None, true) => "an SSH tunnel".into(),
        (Some(p), false) => format!("a {} proxy at {}:{}", p.kind.label(), p.host, p.port),
        (Some(p), true) => format!(
            "a {} proxy at {}:{} and then an SSH tunnel",
            p.kind.label(),
            p.host,
            p.port
        ),
    }
}

/// Resolves the address a driver should dial, applying an SSH tunnel when one is
/// configured. Cheap to clone/pass by value; the established tunnel (if any) is
/// held behind a shared cell and moved out by the server to live for the whole
/// connection.
#[derive(Clone, Default)]
pub struct NetContext {
    tunnel: Option<TunnelSpec>,
    /// A proxy UNDER everything: the database's dial and the SSH server's dial
    /// both go through it. A connection may have both, and the order is the
    /// only one the two things can mean — a proxy is how this machine reaches
    /// anything at all, and a tunnel is what rides on a reachable SSH server.
    proxy: Option<ProxySpec>,
    #[cfg(feature = "tunnel")]
    established: Arc<tokio::sync::Mutex<Option<tunnel::TunnelGuard>>>,
    /// The local forwarder for a PROXIED, untunnelled connection.
    ///
    /// A proxy cannot be expressed as a host:port for a driver to dial, so the
    /// same answer the tunnel already uses applies: bind a loopback port and
    /// bridge each accepted connection through the proxy. Zero per-driver code,
    /// which is the whole point of this file.
    forwarded: Arc<tokio::sync::Mutex<Option<ProxyGuard>>>,
}

impl NetContext {
    pub fn new(tunnel: Option<TunnelSpec>) -> Self {
        Self::with_proxy(tunnel, None)
    }

    pub fn with_proxy(tunnel: Option<TunnelSpec>, proxy: Option<ProxySpec>) -> Self {
        Self {
            tunnel,
            proxy,
            #[cfg(feature = "tunnel")]
            established: Arc::new(tokio::sync::Mutex::new(None)),
            forwarded: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Open one TCP stream to `host:port`, through the proxy when there is one.
    ///
    /// Everything in this file that reaches the network goes through here, so
    /// "is there a proxy" is answered once rather than at each call site.
    pub async fn dial(&self, host: &str, port: u16) -> anyhow::Result<tokio::net::TcpStream> {
        match &self.proxy {
            Some(p) => crate::proxy::dial(p, host, port).await,
            None => {
                within(format!("reaching {host}:{port}"), async {
                    tokio::net::TcpStream::connect(format!("{host}:{port}"))
                        .await
                        .map_err(|e| anyhow::anyhow!("cannot reach {host}:{port}: {e}"))
                })
                .await
            }
        }
    }

    /// The `host:port` a TCP driver should connect to for the server endpoint
    /// `(host, port)` — the endpoint itself, or a local forwarded port when an
    /// SSH tunnel is configured (established lazily on first use, then reused).
    pub async fn resolve(&self, host: &str, port: u16) -> anyhow::Result<String> {
        match &self.tunnel {
            // No tunnel, but a proxy: the driver still gets a plain address, it
            // is just a loopback one with the proxy behind it.
            None if self.proxy.is_some() => {
                let mut guard = self.forwarded.lock().await;
                if guard.is_none() {
                    *guard = Some(ProxyGuard::open(self.proxy.clone().unwrap(), host, port).await?);
                }
                Ok(guard.as_ref().unwrap().local_addr().to_string())
            }
            None => Ok(format!("{host}:{port}")),
            #[cfg(feature = "tunnel")]
            Some(spec) => {
                let mut guard = self.established.lock().await;
                // A cached forward whose SSH session has died is worse than none: its listener
                // is still bound, so the driver is handed a port that accepts every connection
                // and closes it mid-handshake. Ask before reusing it.
                if let Some(g) = guard.as_ref() {
                    if !g.is_alive().await {
                        *guard = None;
                    }
                }
                if guard.is_none() {
                    *guard = Some(tunnel::TunnelGuard::open(spec, self.proxy.as_ref(), host, port).await?);
                }
                Ok(guard.as_ref().unwrap().local_addr().to_string())
            }
            #[cfg(not(feature = "tunnel"))]
            Some(_) => Err(anyhow::anyhow!(
                "this daemon build has no SSH-tunnel support (build with the 'tunnel' feature)"
            )),
        }
    }

    /// Prove the DB endpoint ANSWERS — not merely that there is somewhere to
    /// dial. This is what `conn.test`'s endpoint stage asks, and the difference
    /// is the whole value of the stage.
    ///
    /// Without a tunnel the two are the same thing: dialling the server's own
    /// host:port either connects or does not.
    ///
    /// WITH a tunnel they are emphatically not. `resolve` returns the address of
    /// the LOCAL listener this process just bound, and `TcpStream::connect` to it
    /// succeeds the instant that listener exists — the far side has not been
    /// asked anything yet, because the `direct-tcpip` channel is opened per
    /// accepted connection, inside the forwarding task, where its failure is
    /// invisible to the caller. A green light meant "the SSH session came up",
    /// and a MongoDB connection pointed at 127.0.0.1:9042 with nothing listening
    /// reported `reachable through the SSH tunnel` in 251 ms.
    ///
    /// So the tunnelled probe does not go near the local listener. It opens a
    /// `direct-tcpip` channel on the session itself and reports what the SSH
    /// SERVER said: the server performs the connection to `host:port` and
    /// answers with a channel, or refuses with a reason. That answer is about the
    /// endpoint, which is what was asked.
    pub async fn probe(&self, host: &str, port: u16, timeout: std::time::Duration) -> anyhow::Result<String> {
        match &self.tunnel {
            None => {
                let addr = format!("{host}:{port}");
                // Through a proxy this is a REAL end-to-end proof and not a
                // local one: the proxy answers the CONNECT only when it has
                // reached the far side, so a refusal here is the far side's.
                tokio::time::timeout(timeout, self.dial(host, port))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("timed out dialling {addr} after {}s", timeout.as_secs())
                    })??;
                Ok(format!(
                    "{addr} reachable through {}",
                    path_words(self.proxy.as_ref(), false)
                ))
            }
            #[cfg(feature = "tunnel")]
            Some(spec) => {
                let mut guard = self.established.lock().await;
                if let Some(g) = guard.as_ref() {
                    if !g.is_alive().await {
                        *guard = None; // same rule as `resolve`: a dead session is not a tunnel
                    }
                }
                if guard.is_none() {
                    *guard = Some(tunnel::TunnelGuard::open(spec, self.proxy.as_ref(), host, port).await?);
                }
                let g = guard.as_ref().unwrap();
                tokio::time::timeout(timeout, g.probe())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "the SSH server did not answer a forward request to {host}:{port} within {}s",
                            timeout.as_secs()
                        )
                    })??;
                Ok(format!(
                    "{host}:{port} reachable THROUGH the SSH tunnel — the SSH server opened a \
                     direct-tcpip channel to it (the remote end answered, not just the tunnel)"
                ))
            }
            #[cfg(not(feature = "tunnel"))]
            Some(_) => Err(anyhow::anyhow!(
                "this engine build has no SSH-tunnel support (build with the 'tunnel' feature)"
            )),
        }
    }

    /// Whether this context carries an SSH tunnel (its link is encrypted end to
    /// end regardless of the driver's native TLS).
    pub fn tunneled(&self) -> bool {
        self.tunnel.is_some()
    }

    /// Why the last connection through this context's tunnel failed, if one did.
    ///
    /// The seam that lets a failed statement name the real fault. A driver dials a
    /// loopback port and can only report what the socket did; the forward knows it
    /// could not reach the far side at all, and that is the sentence worth reading.
    /// `None` when there is no tunnel, or when the last connection through it worked.
    pub async fn tunnel_fault(&self) -> Option<String> {
        #[cfg(feature = "tunnel")]
        {
            let guard = self.established.lock().await;
            match guard.as_ref() {
                Some(g) => g.fault().await,
                None => None,
            }
        }
        #[cfg(not(feature = "tunnel"))]
        {
            None
        }
    }

    /// Whether the address `resolve` hands back STANDS IN for the server: a
    /// loopback port this engine listens on, because the link travels through
    /// an SSH tunnel or a proxy.
    pub fn forwarded(&self) -> bool {
        self.tunnel.is_some() || self.proxy.is_some()
    }

    /// Refuse a posture that cannot be kept, instead of failing in the
    /// handshake.
    ///
    /// `verify_full` checks the name ON the certificate against the address
    /// dialled — and through a tunnel or a proxy that address is a loopback
    /// port of this machine's own, which no server certificate names. The
    /// handshake then dies with "NotValidForName", a message that says nothing
    /// about the tunnel that caused it, and the honest answer is `verify_ca`:
    /// the chain is still verified (see `crate::tls`), and the channel to that
    /// port is the SSH channel, authenticated by the server's host key.
    ///
    /// A driver whose library can be told the name SEPARATELY from the address
    /// does not call this — postgres has `hostaddr`, and the Redis driver does
    /// its own handshake. Both verify the real name through a tunnel.
    pub fn refuse_unverifiable_name(&self, tls: &TlsSpec) -> anyhow::Result<()> {
        if tls.verifies_hostname() && self.forwarded() {
            anyhow::bail!(
                "verify_full cannot be kept through {}: the certificate names the server, and what this \
                 driver dials is a local port of this machine — use verify_ca, which still verifies the \
                 certificate chain against the CA",
                if self.tunnel.is_some() { "an SSH tunnel" } else { "a proxy" }
            );
        }
        Ok(())
    }

    /// How a dial on this context actually travels, in words.
    pub fn path(&self) -> String {
        path_words(self.proxy.as_ref(), self.tunnel.is_some())
    }
}

/// A loopback listener that bridges every accepted connection through a proxy
/// to one endpoint.
///
/// The same shape as the SSH forwarder above, and for the same reason: a driver
/// knows how to dial a `host:port` and nothing else, so anything that is not a
/// `host:port` is turned into one here rather than in fourteen drivers.
pub struct ProxyGuard {
    local_addr: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ProxyGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ProxyGuard {
    pub fn local_addr(&self) -> &str {
        &self.local_addr
    }

    pub async fn open(spec: ProxySpec, host: &str, port: u16) -> anyhow::Result<ProxyGuard> {
        // Prove the proxy works BEFORE handing a driver a port that looks fine.
        // The first dial is the proof and is then thrown away: a listener that
        // accepts and fails on every connection is exactly the shape of bug the
        // tunnel's endpoint stage was written to stop telling.
        crate::proxy::dial(&spec, host, port).await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| anyhow::anyhow!("cannot bind a local port for the proxy: {e}"))?;
        let local_addr = listener.local_addr()?.to_string();
        let host = host.to_string();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else { break };
                let spec = spec.clone();
                let host = host.clone();
                tokio::spawn(async move {
                    let Ok(mut out) = crate::proxy::dial(&spec, &host, port).await else {
                        // Dropping `inbound` closes the driver's socket, so it
                        // reports a connection failure rather than hanging. The
                        // proxy's reason is lost HERE, which is why `probe`
                        // dials the proxy itself rather than inferring anything
                        // from this path.
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
                });
            }
        });
        Ok(ProxyGuard { local_addr, task })
    }
}

#[cfg(feature = "tunnel")]
mod tunnel {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use russh::client::{self, Handler};
    use russh::keys::PublicKey;
    use tokio::net::TcpListener;

    use crate::spec::{ProxySpec, TunnelAuth, TunnelSpec};

    /// The live SSH session, in a cell the bridge can REPLACE.
    ///
    /// A forward outlives any one session: a bastion drops an idle connection, a
    /// laptop suspends, a NAT forgets the flow — and the listener stays bound
    /// through all of it. Held directly, the session's death turned the local
    /// port into something worse than a closed one: it accepted every connection
    /// and dropped it mid-handshake, which a MongoDB client reports as
    /// `tls handshake eof` and nothing in it names the tunnel. Held here, the
    /// bridge rebuilds the session underneath the port that was handed out.
    type Session = Arc<tokio::sync::Mutex<Arc<client::Handle<ClientHandler>>>>;

    /// Why the last bridge attempt failed, when one did. The forwarding task is
    /// detached, so without this the reason dies with it and the driver is left
    /// to describe a socket that closed.
    type Fault = Arc<tokio::sync::Mutex<Option<String>>>;

    /// A running SSH local-forward. Holds the SSH session + the accept task; on
    /// drop the task is aborted and the session closes.
    pub struct TunnelGuard {
        local_addr: String,
        /// The endpoint this forward was stood up for, kept so the guard can be
        /// asked about the FAR side rather than only about its own listener.
        host: String,
        port: u16,
        task: tokio::task::JoinHandle<()>,
        session: Session,
        fault: Fault,
    }

    impl Drop for TunnelGuard {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl TunnelGuard {
        pub fn local_addr(&self) -> &str {
            &self.local_addr
        }

        /// Ask the SSH SERVER to connect to the forwarded endpoint, and close the
        /// channel again. Succeeds only when the server actually reached it: an
        /// SSH server that cannot connect answers CHANNEL_OPEN_FAILURE with a
        /// reason, which arrives here as an error carrying that reason.
        ///
        /// This deliberately does NOT go through the local listener. Connecting
        /// to that proves only that this process bound a socket.
        pub async fn probe(&self) -> anyhow::Result<()> {
            let session = self.session.lock().await.clone();
            let channel = session
                .channel_open_direct_tcpip(self.host.clone(), self.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "the SSH server could not reach {}:{} — {e}",
                        self.host,
                        self.port
                    )
                })?;
            let _ = channel.close().await;
            Ok(())
        }

        /// Is the session this forward rides on still up?
        ///
        /// The question nothing used to ask. A guard whose session has gone is
        /// worse than no guard at all — it hands out a port that accepts and
        /// then drops every connection — so a cached one is asked before it is
        /// reused, and rebuilt when the answer is no.
        pub async fn is_alive(&self) -> bool {
            !self.session.lock().await.is_closed()
        }

        /// Why the last connection through this forward failed, if one did.
        /// Cleared by the next one that works.
        pub async fn fault(&self) -> Option<String> {
            self.fault.lock().await.clone()
        }
    }

    /// The SSH client settings, with a KEEPALIVE: an idle tunnel must not die quietly.
    /// With none, a bastion's idle timeout or a NAT that forgets the flow drops the
    /// connection and the client never sends the byte that would have noticed. Three
    /// missed keepalives end the session, which is what makes its death detectable.
    pub(super) fn client_config() -> client::Config {
        client::Config {
            keepalive_interval: Some(std::time::Duration::from_secs(20)),
            keepalive_max: 3,
            ..client::Config::default()
        }
    }

    /// Connect to the SSH server and authenticate — everything a session IS.
    ///
    /// A function rather than a stretch of `open`, because a session is not a
    /// one-time event in the life of a forward: the bridge calls this again
    /// whenever the far side has gone away.
    async fn connect_session(
        spec: &TunnelSpec,
        proxy: Option<&ProxySpec>,
    ) -> anyhow::Result<client::Handle<ClientHandler>> {
        // The whole of it, dial to authenticated, under one limit: a server that
        // accepts the TCP connection and then says nothing is as stuck as one
        // that never answers, and a rebuild runs under the session lock.
        super::within(
            format!("the SSH connection to {}:{}", spec.host, spec.port),
            connect_session_unbounded(spec, proxy),
        )
        .await
    }

    async fn connect_session_unbounded(
        spec: &TunnelSpec,
        proxy: Option<&ProxySpec>,
    ) -> anyhow::Result<client::Handle<ClientHandler>> {
        let config = Arc::new(client_config());
        let handler = ClientHandler {
            host: spec.host.clone(),
            port: spec.port,
        };
        // The SSH SERVER is dialled through the proxy too, when there is
        // one. A proxy that fronted the database but not the bastion would
        // be a proxy that is sometimes bypassed, and "sometimes bypassed"
        // is the one thing a network rule must never be.
        let mut session = match proxy {
            Some(p) => {
                let stream = crate::proxy::dial(p, &spec.host, spec.port).await.map_err(|e| {
                    anyhow::anyhow!(
                        "reaching the SSH server {}:{} through the {} proxy failed: {e}",
                        spec.host,
                        spec.port,
                        p.kind.label()
                    )
                })?;
                client::connect_stream(config, stream, handler)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("ssh handshake with {}:{} failed: {e}", spec.host, spec.port)
                    })?
            }
            None => client::connect(config, (spec.host.as_str(), spec.port), handler)
                .await
                .map_err(|e| anyhow::anyhow!("ssh connect to {}:{} failed: {e}", spec.host, spec.port))?,
        };

        // Authenticate with the chosen method.
        let authed = match &spec.auth {
            TunnelAuth::Password { password } => {
                let pw = password.resolve().await?;
                // The resolved value is alive only here, so this is where a
                // failure that quotes it can be cleaned. It dies at the end
                // of this arm, as it always did.
                crate::audit::scrubbing(
                    &pw,
                    session
                        .authenticate_password(&spec.user, pw.clone())
                        .await
                        .map_err(|e| anyhow::anyhow!("ssh password auth failed: {e}")),
                )?
                .success()
            }
            TunnelAuth::Key { path, passphrase } => {
                let pass = passphrase.resolve().await?;
                let pass_opt = if pass.is_empty() { None } else { Some(pass.as_str()) };
                // Both the passphrase and the path come out of this message.
                // The path because the engine cannot tell a path from a
                // passphrase typed where a path goes — which is the mistake
                // that put a credential in somebody's audit log.
                let key = crate::audit::scrubbing(
                    &pass,
                    russh::keys::load_secret_key(path, pass_opt)
                        .map_err(|e| anyhow::anyhow!("cannot load ssh key '{path}': {e}")),
                )?;
                let with_hash = russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), None);
                session
                    .authenticate_publickey(&spec.user, with_hash)
                    .await
                    .map_err(|e| anyhow::anyhow!("ssh key auth failed: {e}"))?
                    .success()
            }
            TunnelAuth::Agent => {
                let mut agent = russh::keys::agent::client::AgentClient::connect_env()
                    .await
                    .map_err(|e| anyhow::anyhow!("ssh agent unavailable: {e}"))?;
                let identities = agent
                    .request_identities()
                    .await
                    .map_err(|e| anyhow::anyhow!("ssh agent has no identities: {e}"))?;
                let mut ok = false;
                for id in identities {
                    let res = session
                        .authenticate_publickey_with(&spec.user, id, None, &mut agent)
                        .await;
                    if let Ok(r) = res {
                        if r.success() {
                            ok = true;
                            break;
                        }
                    }
                }
                ok
            }
        };
        if !authed {
            return Err(anyhow::anyhow!("ssh authentication was rejected"));
        }
        Ok(session)
    }

    /// A `direct-tcpip` channel to the forwarded endpoint, re-establishing the SSH
    /// session first when it has gone away.
    ///
    /// ONE re-dial, under the session lock, so a driver pool opening four
    /// connections at once rebuilds the tunnel once and not four times — and the
    /// connection that loses the race uses what the winner built.
    ///
    /// A refusal from a session that is still UP is not this case: that is the far
    /// side answering that the endpoint is down, and it is the answer, so it is
    /// reported as it stands rather than treated as a reason to re-authenticate.
    async fn channel_for(
        cell: &Session,
        spec: &TunnelSpec,
        proxy: Option<&ProxySpec>,
        host: &str,
        port: u16,
    ) -> anyhow::Result<russh::Channel<client::Msg>> {
        for attempt in 0..2 {
            let session = cell.lock().await.clone();
            if !session.is_closed() {
                match session
                    .channel_open_direct_tcpip(host.to_string(), port as u32, "127.0.0.1", 0)
                    .await
                {
                    Ok(c) => return Ok(c),
                    // CHANNEL_OPEN_FAILURE is the one error the SSH SERVER itself sends: the
                    // session works and the endpoint does not, so there is nothing to rebuild.
                    Err(russh::Error::ChannelOpenFailure(why)) => {
                        return Err(anyhow::anyhow!("the SSH server could not reach {host}:{port} — {why:?}"))
                    }
                    // Anything else is the transport: rebuild the session and try once more.
                    Err(_) => {}
                }
            }
            if attempt > 0 {
                break;
            }
            let mut slot = cell.lock().await;
            // Only the first one in rebuilds; the others take what it put there.
            if Arc::ptr_eq(&slot, &session) {
                let fresh = connect_session(spec, proxy).await.map_err(|e| {
                    anyhow::anyhow!("the SSH tunnel to {} went away and could not be rebuilt: {e}", spec.host)
                })?;
                *slot = Arc::new(fresh);
            }
        }
        Err(anyhow::anyhow!("the SSH tunnel to {} is down", spec.host))
    }

    impl TunnelGuard {
        /// Establish the SSH session, authenticate, and start forwarding a fresh
        /// local port to `(db_host, db_port)` over the tunnel.
        pub async fn open(
            spec: &TunnelSpec,
            proxy: Option<&ProxySpec>,
            db_host: &str,
            db_port: u16,
        ) -> anyhow::Result<Self> {
            let session: Session =
                Arc::new(tokio::sync::Mutex::new(Arc::new(connect_session(spec, proxy).await?)));
            let fault: Fault = Arc::new(tokio::sync::Mutex::new(None));
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| anyhow::anyhow!("cannot bind local forward port: {e}"))?;
            let local_addr = listener.local_addr()?.to_string();

            let host = db_host.to_string();
            let sess = session.clone();
            let flt = fault.clone();
            let spec = spec.clone();
            let proxy = proxy.cloned();
            let task = tokio::spawn(async move {
                loop {
                    let (mut inbound, _peer) = match listener.accept().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let sess = sess.clone();
                    let flt = flt.clone();
                    let host = host.clone();
                    let spec = spec.clone();
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        // Each local connection gets its own direct-tcpip channel — on a session
                        // that is rebuilt first if the last one is gone.
                        let channel = match channel_for(&sess, &spec, proxy.as_ref(), &host, db_port).await {
                            Ok(c) => c,
                            Err(e) => {
                                // Returning drops `inbound`, which closes the driver's socket; all the
                                // driver can then say is that the connection went away, which is how a
                                // dead tunnel came to be reported as `tls handshake eof`. So the reason
                                // is KEPT here, where the failing statement can quote it.
                                *flt.lock().await = Some(e.to_string());
                                return;
                            }
                        };
                        *flt.lock().await = None;
                        let mut stream = channel.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut stream).await;
                    });
                }
            });

            Ok(TunnelGuard {
                local_addr,
                host: db_host.to_string(),
                port: db_port,
                task,
                session,
                fault,
            })
        }
    }

    /// What the known_hosts files say about a key a server has just offered.
    #[derive(Debug, PartialEq)]
    pub(super) enum HostKey {
        Known,
        /// Nothing is recorded for this host.
        New,
        /// A key of the same algorithm is recorded, and it is a different key.
        Changed(PathBuf),
        /// Only keys of other algorithms are recorded. Treating this as new would
        /// let an attacker skip the check by offering a different algorithm.
        OtherType(PathBuf),
    }

    /// Judge `key` against `files`. A file that does not exist says nothing; one that
    /// cannot be parsed is an error, because it may hold the entry that matters.
    ///
    /// A match ANYWHERE is `Known`, which is what OpenSSH does: it reads every
    /// known_hosts file into one set and accepts the key if any entry is that key.
    /// A host may legitimately have several keys of one algorithm recorded — a
    /// rotated key next to the new one, a load balancer's members — and the first
    /// version answered `Changed` at the first entry that differed, refusing a key
    /// recorded two lines further down. `Changed` names the first file that holds
    /// a same-algorithm key, because that is the entry somebody has to look at.
    pub(super) fn judge_host_key(
        host: &str,
        port: u16,
        key: &PublicKey,
        files: &[PathBuf],
    ) -> anyhow::Result<HostKey> {
        let (mut other, mut changed) = (None, None);
        for file in files {
            let recorded = russh::keys::known_hosts::known_host_keys_path(host, port, file)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
            for (_, r) in recorded {
                if r == *key {
                    return Ok(HostKey::Known);
                }
                if r.algorithm() != key.algorithm() {
                    other.get_or_insert_with(|| file.clone());
                } else {
                    changed.get_or_insert_with(|| file.clone());
                }
            }
        }
        Ok(match (changed, other) {
            (Some(file), _) => HostKey::Changed(file),
            (None, Some(file)) => HostKey::OtherType(file),
            (None, None) => HostKey::New,
        })
    }

    /// Record a first-seen host in lode's own file, readable by this user only.
    /// `~/.ssh/known_hosts` is the person's and is never written.
    pub(super) fn learn_host_key(host: &str, port: u16, key: &PublicKey, file: &Path) -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        russh::keys::known_hosts::learn_known_hosts_path(host, port, key, file)
            .map_err(|e| anyhow::anyhow!("cannot record the host key in {}: {e}", file.display()))?;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| anyhow::anyhow!("cannot restrict {}: {e}", file.display()))
    }

    /// A failed SSH connect: the library's error, or a host key this engine refused.
    /// The second carries its own sentence, so the person reads which host, which
    /// file and what to do rather than a generic "unknown key".
    #[derive(Debug)]
    pub enum SshError {
        Russh(russh::Error),
        HostKey(String),
    }

    impl From<russh::Error> for SshError {
        fn from(e: russh::Error) -> Self {
            SshError::Russh(e)
        }
    }

    impl std::fmt::Display for SshError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                SshError::Russh(e) => e.fmt(f),
                SshError::HostKey(why) => f.write_str(why),
            }
        }
    }

    /// The SSH client handler: verifies the server's key against the known_hosts files.
    pub struct ClientHandler {
        host: String,
        port: u16,
    }

    impl ClientHandler {
        fn verify(&self, key: &PublicKey) -> anyhow::Result<()> {
            let (host, port) = (self.host.as_str(), self.port);
            let own = crate::store::data_dir()?.join("known_hosts");
            let mut files = Vec::new();
            if let Some(home) = std::env::var_os("HOME") {
                files.push(PathBuf::from(home).join(".ssh/known_hosts"));
            }
            files.push(own.clone());
            let fp = key.fingerprint(Default::default());
            match judge_host_key(host, port, key, &files)? {
                HostKey::Known => Ok(()),
                HostKey::New => {
                    learn_host_key(host, port, key, &own)?;
                    super::note_learned(super::LearnedKey {
                        host: host.to_string(),
                        port,
                        fingerprint: fp.to_string(),
                        algorithm: key.algorithm().to_string(),
                        file: own.display().to_string(),
                    });
                    Ok(())
                }
                HostKey::Changed(file) => Err(anyhow::anyhow!(
                    "REFUSED: the SSH host key of {host}:{port} has CHANGED and is now {fp}. This can mean \
                     someone is intercepting the connection. If the change is legitimate, remove the old \
                     entry for this host from {}",
                    file.display()
                )),
                HostKey::OtherType(file) => Err(anyhow::anyhow!(
                    "REFUSED: {host}:{port} offered a {} host key ({fp}), and {} records only other key types \
                     for it. Verify this key and add it to that file",
                    key.algorithm(),
                    file.display()
                )),
            }
        }
    }

    impl Handler for ClientHandler {
        type Error = SshError;

        async fn check_server_key(&mut self, server_public_key: &PublicKey) -> Result<bool, Self::Error> {
            self.verify(server_public_key)
                .map(|()| true)
                .map_err(|e| SshError::HostKey(e.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::TlsMode;
    use std::time::Duration;

    const QUICK: Duration = Duration::from_secs(3);

    fn a_tunnel() -> TunnelSpec {
        serde_json::from_value(serde_json::json!({
            "host": "bastion.example",
            "user": "me",
            "auth": { "kind": "agent" }
        }))
        .expect("a tunnel")
    }

    fn a_proxy() -> ProxySpec {
        serde_json::from_value(serde_json::json!({
            "kind": "socks5",
            "host": "127.0.0.1",
            "port": 1080
        }))
        .expect("a proxy")
    }

    fn posture(mode: TlsMode) -> TlsSpec {
        TlsSpec {
            mode,
            ..Default::default()
        }
    }

    /// The message somebody reads instead of "NotValidForName".
    #[test]
    fn verify_full_is_refused_where_the_name_cannot_be_checked() {
        for (what, net) in [
            ("tunnel", NetContext::new(Some(a_tunnel()))),
            ("proxy", NetContext::with_proxy(None, Some(a_proxy()))),
        ] {
            let said = net.refuse_unverifiable_name(&posture(TlsMode::VerifyFull));
            let e = said.expect_err("verify_full cannot be kept through a local port").to_string();
            assert!(e.contains("verify_ca"), "{what}: the message has to say what to do: {e}");
        }
    }

    /// And every other posture goes through, including the strict one that
    /// does not depend on the name.
    #[test]
    fn every_other_posture_travels_through_a_tunnel() {
        let net = NetContext::new(Some(a_tunnel()));
        for mode in [
            TlsMode::Disable,
            TlsMode::Prefer,
            TlsMode::Require,
            TlsMode::VerifyCa,
        ] {
            assert!(
                net.refuse_unverifiable_name(&posture(mode)).is_ok(),
                "{} is not about the name",
                mode.label()
            );
        }
    }

    /// Without a keepalive a silently dropped session is never noticed, and the
    /// forward goes on accepting connections it can only drop.
    #[cfg(feature = "tunnel")]
    #[test]
    fn an_idle_tunnel_is_kept_alive_and_its_death_is_noticed() {
        let c = tunnel::client_config();
        assert_eq!(c.keepalive_interval, Some(Duration::from_secs(20)));
        assert_eq!(c.keepalive_max, 3);
    }

    #[cfg(feature = "tunnel")]
    mod host_key {
        use super::super::tunnel::{judge_host_key, learn_host_key, HostKey};
        use russh::keys::PublicKey;
        use std::path::PathBuf;

        const ED_A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKUFjeVXK4Y2lDE1irx1ht0/yHf5XnRaEJTuSJL1abeS";
        const ED_B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBo8S47GNU4GU3MLLNM92rY0fIxgrFcQgu4sDhS0D+B2";
        const ED_C: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG2SZ1s2NKOoJPK+aCbvAZGSS4hbqOESTShm7FOK06BT";
        const ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBC+1VVBIR/he1PRt2y6ODtJilpgyoUUZ1YYsDon0OQQpROfzaFMV/+14bUeAnkFP7b1iYgm0n+gGAlV5D492J7g=";

        fn key(s: &str) -> PublicKey {
            PublicKey::from_openssh(s).unwrap()
        }

        fn dir(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("lode-hostkey-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn a_first_seen_host_is_new_and_then_known() {
            let f = dir("new").join("known_hosts");
            let files = [f.clone()];
            let k = key(ED_A);
            assert_eq!(judge_host_key("bastion", 2222, &k, &files).unwrap(), HostKey::New);
            learn_host_key("bastion", 2222, &k, &f).unwrap();
            assert_eq!(judge_host_key("bastion", 2222, &k, &files).unwrap(), HostKey::Known);
            // A different port is a different host.
            assert_eq!(judge_host_key("bastion", 22, &k, &files).unwrap(), HostKey::New);
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        }

        #[test]
        fn a_changed_key_is_not_accepted() {
            let f = dir("changed").join("known_hosts");
            learn_host_key("bastion", 22, &key(ED_A), &f).unwrap();
            assert_eq!(
                judge_host_key("bastion", 22, &key(ED_B), std::slice::from_ref(&f)).unwrap(),
                HostKey::Changed(f)
            );
        }

        #[test]
        fn another_algorithm_cannot_skip_the_check() {
            let f = dir("other").join("known_hosts");
            learn_host_key("bastion", 22, &key(ED_A), &f).unwrap();
            assert_eq!(
                judge_host_key("bastion", 22, &key(ECDSA), std::slice::from_ref(&f)).unwrap(),
                HostKey::OtherType(f)
            );
        }

        #[test]
        fn a_match_in_any_file_outranks_another_type_in_an_earlier_one() {
            let d = dir("order");
            let (mine, own) = (d.join("mine"), d.join("own"));
            learn_host_key("bastion", 22, &key(ECDSA), &mine).unwrap();
            learn_host_key("bastion", 22, &key(ED_A), &own).unwrap();
            assert_eq!(judge_host_key("bastion", 22, &key(ED_A), &[mine, own]).unwrap(), HostKey::Known);
        }

        /// A match in ANY file is a match, the way OpenSSH reads its files: a
        /// stale entry in `~/.ssh/known_hosts` does not refuse a key lode's own
        /// file records. (This test used to assert the opposite.)
        #[test]
        fn a_match_in_a_later_file_outranks_a_conflict_in_an_earlier_one() {
            let d = dir("conflict");
            let (mine, own) = (d.join("mine"), d.join("own"));
            learn_host_key("bastion", 22, &key(ED_A), &mine).unwrap();
            learn_host_key("bastion", 22, &key(ED_B), &own).unwrap();
            assert_eq!(
                judge_host_key("bastion", 22, &key(ED_B), &[mine.clone(), own.clone()]).unwrap(),
                HostKey::Known
            );
            // A key in neither is Changed, and the earlier file is the one named.
            assert_eq!(
                judge_host_key("bastion", 22, &key(ED_C), &[mine.clone(), own]).unwrap(),
                HostKey::Changed(mine)
            );
        }

        /// Two keys of one algorithm for one host, in one file: either is Known.
        #[test]
        fn any_of_several_recorded_keys_is_known() {
            let f = dir("several").join("known_hosts");
            learn_host_key("bastion", 22, &key(ED_A), &f).unwrap();
            learn_host_key("bastion", 22, &key(ED_B), &f).unwrap();
            let files = [f.clone()];
            assert_eq!(judge_host_key("bastion", 22, &key(ED_A), &files).unwrap(), HostKey::Known);
            assert_eq!(judge_host_key("bastion", 22, &key(ED_B), &files).unwrap(), HostKey::Known);
            assert_eq!(judge_host_key("bastion", 22, &key(ED_C), &files).unwrap(), HostKey::Changed(f));
        }

        #[test]
        fn an_unreadable_entry_refuses_rather_than_passing() {
            let f = dir("bad").join("known_hosts");
            std::fs::write(&f, "bastion ssh-ed25519 not-base64!\n").unwrap();
            assert!(judge_host_key("bastion", 22, &key(ED_A), &[f]).is_err());
        }
    }

    #[tokio::test]
    async fn no_tunnel_means_no_tunnel_fault_to_quote() {
        assert_eq!(NetContext::new(None).tunnel_fault().await, None);
    }

    #[test]
    fn a_direct_link_verifies_the_name_as_it_always_did() {
        let net = NetContext::new(None);
        assert!(!net.forwarded());
        assert!(net.refuse_unverifiable_name(&posture(TlsMode::VerifyFull)).is_ok());
    }

    /// Without a tunnel the probe is a real dial, and it has to say no when
    /// there is nothing there. Real sockets on loopback; no network.
    #[tokio::test]
    async fn an_untunnelled_probe_tells_the_truth() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let net = NetContext::new(None);

        let ok = net.probe("127.0.0.1", addr.port(), QUICK).await;
        assert!(ok.is_ok(), "a bound port must be reachable: {ok:?}");
        assert!(ok.unwrap().contains("plain TCP"));

        drop(listener);

        // A port with nothing on it. The port just freed is the obvious
        // candidate and it is NOT reliable: these tests run in parallel and any
        // of them may be handed that number by the kernel in the gap. So the
        // claim is retried on a fresh port, and only a run where every attempt
        // found something listening would fail — which is not a flaky test, it
        // is a machine where this cannot be asked.
        let mut last = String::new();
        let mut proved = false;
        for _ in 0..8 {
            let probe_port = {
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let p = l.local_addr().unwrap().port();
                drop(l);
                p
            };
            match net.probe("127.0.0.1", probe_port, QUICK).await {
                Ok(_) => continue, // someone took it; ask about another one
                Err(e) => {
                    last = e.to_string();
                    assert!(
                        last.contains(&probe_port.to_string()),
                        "the error must name the port: {last}"
                    );
                    proved = true;
                    break;
                }
            }
        }
        assert!(proved, "no free port stayed free long enough to probe; last: {last}");
    }

    /// The probe of a tunnelled spec must never be answered by the LOCAL
    /// forwarder. This is the shape of the bug: `resolve` hands back a listener
    /// this process bound, so anything that dials it succeeds regardless of the
    /// far side. Here the SSH host does not exist, so the probe must fail while
    /// trying to reach the SSH server — never by reporting the endpoint fine.
    #[cfg(feature = "tunnel")]
    #[tokio::test]
    async fn a_tunnelled_probe_is_not_answered_by_the_local_forwarder() {
        use crate::spec::{TunnelAuth, TunnelSpec};
        let net = NetContext::new(Some(TunnelSpec {
            host: "ssh.invalid".into(),
            port: 22,
            user: "nobody".into(),
            auth: TunnelAuth::Agent,
        }));
        let res = net.probe("127.0.0.1", 9042, QUICK).await;
        assert!(res.is_err(), "an unreachable SSH host cannot yield a reachable endpoint");
        let msg = res.unwrap_err().to_string();
        assert!(
            !msg.contains("reachable"),
            "the failure must not be worded as a success: {msg}"
        );
    }
}
