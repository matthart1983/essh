use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::agent::client::AgentClient;
use russh::keys::ssh_key;
use russh::keys::PrivateKeyWithHashAlg;
use russh::{Channel, Disconnect};
use tokio::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("Connection error: {0}")]
    #[allow(dead_code)]
    Connection(String),
    #[error("Authentication error: {0}")]
    Auth(String),
    #[error("Host key error: {0}")]
    HostKey(String),
    #[error("Channel error: {0}")]
    #[allow(dead_code)]
    Channel(String),
    #[error(transparent)]
    Russh(#[from] russh::Error),
    #[error("Key error: {0}")]
    Key(russh::keys::Error),
}

impl From<russh::keys::Error> for SshError {
    fn from(e: russh::keys::Error) -> Self {
        SshError::Key(e)
    }
}

#[derive(Clone, Debug)]
pub struct ConnectConfig {
    pub hostname: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    /// How long to wait for the TCP connect and SSH handshake.
    ///
    /// `russh`'s `Config::default()` has no connect timeout, so without this
    /// an address that silently drops packets waits on the OS — ~75s on
    /// macOS, unbounded on some networks. That is indistinguishable from a
    /// hang to anyone watching.
    pub timeout: Duration,
}

impl ConnectConfig {
    #[allow(dead_code)]
    pub fn new(hostname: String, username: String, auth: AuthMethod) -> Self {
        Self {
            hostname,
            port: 22,
            username,
            timeout: Duration::from_secs(12),
            auth,
        }
    }
}

#[derive(Clone)]
pub enum AuthMethod {
    Password(String),
    KeyFile {
        path: PathBuf,
        passphrase: Option<String>,
    },
    Agent,
}

impl fmt::Debug for AuthMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthMethod::Password(_) => f.write_str("Password([redacted])"),
            AuthMethod::KeyFile { path, passphrase } => f
                .debug_struct("KeyFile")
                .field("path", path)
                .field("encrypted", &passphrase.is_some())
                .finish(),
            AuthMethod::Agent => f.write_str("Agent"),
        }
    }
}

/// Decides whether the server that answered is the one we meant to reach.
///
/// Every connect function takes one, so no caller can log in to a server
/// whose key nobody looked at.
pub trait HostKeyVerifier: Send + Sync {
    fn verify(&self, hostname: &str, port: u16, fingerprint: &str) -> Result<(), SshError>;
}

/// Accepts exactly one key: a second connection to a server already verified.
struct PinnedHostKey<'a>(&'a str);

impl HostKeyVerifier for PinnedHostKey<'_> {
    fn verify(&self, hostname: &str, port: u16, fingerprint: &str) -> Result<(), SshError> {
        if fingerprint == self.0 {
            return Ok(());
        }
        Err(SshError::HostKey(format!(
            "REFUSED: {hostname}:{port} offered {fingerprint}, but this session is with {}",
            self.0
        )))
    }
}

/// Live tests run against throwaway hosts.
#[cfg(test)]
pub struct AcceptAnyHostKey;

#[cfg(test)]
impl HostKeyVerifier for AcceptAnyHostKey {
    fn verify(&self, _: &str, _: u16, _: &str) -> Result<(), SshError> {
        Ok(())
    }
}

pub struct ClientHandler {
    host_key_fingerprint: Arc<Mutex<Option<String>>>,
    server_banner: Arc<Mutex<Option<String>>>,
    /// Where `forwarded-tcpip` channels on this connection should go.
    ///
    /// Empty on every connection except the dedicated one a session opens for
    /// remote forwards, which is why the handler can refuse an unrouted
    /// channel outright: nothing else has any business sending one.
    forwards: Arc<crate::portfwd::remote::Router>,
}

impl client::Handler for ClientHandler {
    type Error = SshError;

    /// Records the key; the decision is `SshClient::verify_and_login`'s, before
    /// anything is sent to authenticate. Not made here because it may prompt,
    /// and this runs inside the connect timeout.
    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        let fingerprint = server_public_key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        let fp_store = self.host_key_fingerprint.clone();
        async move {
            *fp_store.lock().await = Some(fingerprint);
            Ok(true)
        }
    }

    fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let banner = banner.to_string();
        let banner_store = self.server_banner.clone();
        async move {
            *banner_store.lock().await = Some(banner);
            Ok(())
        }
    }

    /// A connection the remote side accepted on our behalf. SPEC §6.4.
    ///
    /// This used to accept the channel and return, which left whoever
    /// connected on the remote side holding a socket that would never answer.
    /// A hang is a worse failure than a refusal: the far end cannot tell it
    /// from a slow service.
    ///
    /// Now it is routed, or closed with a reason nobody has to guess at.
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        match self
            .forwards
            .lookup(connected_address, connected_port)
            .await
        {
            Some(route) => {
                reply.accept().await;
                // Detached: this callback runs on the connection's event
                // loop, and proxying inline would stall every other channel
                // on the connection for the life of one TCP conversation.
                tokio::spawn(async move {
                    if let Err(e) = crate::portfwd::remote::proxy(channel, route).await {
                        tracing::debug!(%e, "remote forward could not reach its target");
                    }
                });
            }
            None => {
                tracing::debug!(
                    address = connected_address,
                    port = connected_port,
                    "forwarded channel with no route; refusing"
                );
                reply
                    .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
            }
        }
        Ok(())
    }
}

pub struct SshSession {
    /// Shared so background work — the metrics sampler — can hold the same
    /// connection the session uses. `russh::client::Handle` is not `Clone`,
    /// and opening a second SSH connection just to sample metrics would
    /// double the auth cost and the server-side session count.
    pub handle: Arc<Handle<ClientHandler>>,
    #[allow(dead_code)]
    session_id: String,
    /// The key this session verified. The forwarding connection must match.
    host_key: String,
    pub jump_host: Option<String>,
    /// A second connection, used only for remote (`-R`) forwards.
    ///
    /// `russh::Handle::tcpip_forward` takes `&mut self` while every other
    /// call on the handle takes `&self`, so the shared `Arc` above cannot
    /// make the request. See `portfwd::remote` for why this is a second
    /// connection rather than a mutex around the first.
    ///
    /// Opened on the first remote forward and not before: a session that
    /// never asks for one never pays for it.
    forwarding: Arc<Mutex<Option<ForwardingLink>>>,
}

/// The dedicated connection, and the routing table its handler reads.
struct ForwardingLink {
    handle: Handle<ClientHandler>,
    routes: Arc<crate::portfwd::remote::Router>,
}

impl SshSession {
    /// Ask the server to listen on `bind_port` and send us what it accepts.
    ///
    /// Returns the port the server actually bound, which differs from the one
    /// requested when the request was for port 0.
    pub async fn request_remote_forward(
        &self,
        config: &ConnectConfig,
        bind_address: &str,
        bind_port: u16,
        target_host: &str,
        target_port: u16,
        connections: Arc<std::sync::atomic::AtomicU64>,
    ) -> Result<u16, SshError> {
        let mut link = self.forwarding.lock().await;
        if link.is_none() {
            let routes = Arc::new(crate::portfwd::remote::Router::default());
            let handle =
                SshClient::connect_for_forwarding(config, routes.clone(), &self.host_key).await?;
            *link = Some(ForwardingLink { handle, routes });
        }
        let link = link.as_mut().expect("just opened");

        let bound = link
            .handle
            .tcpip_forward(bind_address, bind_port as u32)
            .await
            .map_err(|e| SshError::Connection(format!("the server refused the forward: {e}")))?;
        // Port 0 asks the server to choose; anything else echoes back what we
        // asked for, and some servers answer 0 regardless. Trust our own
        // number unless we asked it to pick.
        let bound = if bind_port == 0 {
            bound as u16
        } else {
            bind_port
        };

        link.routes
            .add(
                bind_address,
                bound as u32,
                crate::portfwd::remote::Route {
                    target_host: target_host.to_string(),
                    target_port,
                    connections,
                },
            )
            .await;
        Ok(bound)
    }

    /// Stop a remote forward. The route goes first, so a connection racing
    /// the cancel is refused rather than proxied to a rule that is gone.
    pub async fn cancel_remote_forward(
        &self,
        bind_address: &str,
        bind_port: u16,
    ) -> Result<(), SshError> {
        let link = self.forwarding.lock().await;
        let Some(link) = link.as_ref() else {
            return Ok(());
        };
        link.routes.remove(bind_address, bind_port as u32).await;
        link.handle
            .cancel_tcpip_forward(bind_address, bind_port as u32)
            .await
            .map_err(|e| SshError::Connection(format!("could not cancel the forward: {e}")))
    }
}

pub struct SshClient;

impl SshClient {
    /// A second connection to the same host, whose handler routes
    /// `forwarded-tcpip` channels. `portfwd::remote` says why this exists.
    ///
    /// It authenticates the same way as the first, so it appears in the
    /// host's auth log as a second login. That is the visible cost of the
    /// feature, and it is paid only by sessions that use it.
    async fn connect_for_forwarding(
        config: &ConnectConfig,
        routes: Arc<crate::portfwd::remote::Router>,
        host_key: &str,
    ) -> Result<Handle<ClientHandler>, SshError> {
        let host_key_fingerprint = Arc::new(Mutex::new(None));
        let handler = ClientHandler {
            host_key_fingerprint: host_key_fingerprint.clone(),
            server_banner: Arc::new(Mutex::new(None)),
            forwards: routes,
        };
        let mut handle = tokio::time::timeout(
            config.timeout,
            client::connect(
                Arc::new(client::Config::default()),
                (config.hostname.as_str(), config.port),
                handler,
            ),
        )
        .await
        .map_err(|_| {
            SshError::Connection(format!(
                "no response from {}:{} after {}s",
                config.hostname,
                config.port,
                config.timeout.as_secs()
            ))
        })??;

        Self::verify_and_login(
            &mut handle,
            config,
            &host_key_fingerprint,
            &PinnedHostKey(host_key),
        )
        .await?;
        Ok(handle)
    }

    /// The signature hash to use with an RSA key, `None` for every other kind.
    ///
    /// `None` on an RSA key means SHA-1, which OpenSSH has refused by default
    /// since 8.8. It is still what we send to a server that does not say what
    /// it accepts, because the ones that stay silent predate SHA-2.
    async fn rsa_hash(
        handle: &Handle<ClientHandler>,
        algorithm: russh::keys::Algorithm,
    ) -> Result<Option<russh::keys::HashAlg>, SshError> {
        if !algorithm.is_rsa() {
            return Ok(None);
        }
        Ok(handle.best_supported_rsa_hash().await?.flatten())
    }

    /// Check the server's key, then log in. In that order: a password sent to
    /// the wrong server is lost whether or not we hang up afterwards.
    ///
    /// The only place that authenticates.
    async fn verify_and_login(
        handle: &mut Handle<ClientHandler>,
        config: &ConnectConfig,
        offered: &Mutex<Option<String>>,
        verifier: &dyn HostKeyVerifier,
    ) -> Result<String, SshError> {
        let fingerprint = offered
            .lock()
            .await
            .take()
            .ok_or_else(|| SshError::HostKey("No host key fingerprint captured".into()))?;
        verifier.verify(&config.hostname, config.port, &fingerprint)?;

        let authenticated = match &config.auth {
            AuthMethod::Password(pw) => handle
                .authenticate_password(&config.username, pw)
                .await
                .map_err(SshError::Russh)?
                .success(),
            AuthMethod::KeyFile { path, passphrase } => {
                let key = russh::keys::load_secret_key(path, passphrase.as_deref())?;
                let hash = Self::rsa_hash(handle, key.algorithm()).await?;
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                handle
                    .authenticate_publickey(&config.username, key)
                    .await
                    .map_err(SshError::Russh)?
                    .success()
            }
            AuthMethod::Agent => Self::authenticate_with_agent(handle, &config.username).await?,
        };
        if !authenticated {
            return Err(SshError::Auth(format!(
                "Authentication failed on {}",
                config.hostname
            )));
        }
        Ok(fingerprint)
    }

    pub async fn connect(
        config: &ConnectConfig,
        verifier: &dyn HostKeyVerifier,
    ) -> Result<(SshSession, String, Option<String>), SshError> {
        let ssh_config = Arc::new(client::Config::default());

        let host_key_fingerprint = Arc::new(Mutex::new(None));
        let server_banner = Arc::new(Mutex::new(None));

        let handler = ClientHandler {
            host_key_fingerprint: host_key_fingerprint.clone(),
            server_banner: server_banner.clone(),
            forwards: Arc::new(crate::portfwd::remote::Router::default()),
        };

        let mut handle = match tokio::time::timeout(
            config.timeout,
            client::connect(ssh_config, (config.hostname.as_str(), config.port), handler),
        )
        .await
        {
            Ok(r) => r?,
            Err(_) => {
                return Err(SshError::Connection(format!(
                    "no response from {}:{} after {}s",
                    config.hostname,
                    config.port,
                    config.timeout.as_secs()
                )))
            }
        };

        let fingerprint =
            Self::verify_and_login(&mut handle, config, &host_key_fingerprint, verifier).await?;

        let banner = server_banner.lock().await.take();

        let session_id = uuid::Uuid::new_v4().to_string();

        Ok((
            SshSession {
                handle: Arc::new(handle),
                session_id,
                host_key: fingerprint.clone(),
                jump_host: None,
                forwarding: Arc::new(Mutex::new(None)),
            },
            fingerprint,
            banner,
        ))
    }
}

impl SshClient {
    /// Try each key from the local ssh-agent until one succeeds.
    async fn authenticate_with_agent(
        handle: &mut Handle<ClientHandler>,
        username: &str,
    ) -> Result<bool, SshError> {
        let mut agent = AgentClient::connect_env()
            .await
            .map_err(|e| SshError::Auth(format!("Could not connect to ssh-agent: {}", e)))?;

        let identities = agent
            .request_identities()
            .await
            .map_err(|e| SshError::Auth(format!("Failed to list agent keys: {}", e)))?;

        if identities.is_empty() {
            return Err(SshError::Auth("No keys found in ssh-agent".into()));
        }

        for identity in &identities {
            // Certificates were never offered here; plain keys only.
            let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = identity else {
                continue;
            };
            let hash = Self::rsa_hash(handle, key.algorithm()).await?;
            let result = handle
                .authenticate_publickey_with(username, key.clone(), hash, &mut agent)
                .await;
            match result {
                Ok(r) if r.success() => return Ok(true),
                _ => continue,
            }
        }

        Ok(false)
    }
}

impl SshClient {
    /// Connect to a target host through a jump host (ProxyJump).
    /// Opens a direct-tcpip channel on the jump host to forward to the target.
    pub async fn connect_via_jump(
        jump_config: &ConnectConfig,
        target_config: &ConnectConfig,
        verifier: &dyn HostKeyVerifier,
    ) -> Result<(SshSession, String, Option<String>), SshError> {
        // Connect to the jump host first
        let (jump_session, _jump_fp, _jump_banner) = Self::connect(jump_config, verifier).await?;

        // Open a direct-tcpip channel through the jump host to the target
        let forwarded_channel = jump_session
            .handle
            .channel_open_direct_tcpip(
                &target_config.hostname,
                target_config.port as u32,
                "127.0.0.1",
                0,
            )
            .await
            .map_err(SshError::Russh)?;

        // Build a tokio stream from the forwarded channel for the target SSH handshake
        let (reader_tx, reader_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(256);
        let (writer_tx, mut writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(256);

        // Spawn a task to bridge the forwarded channel ↔ mpsc channels
        let mut fwd_channel = forwarded_channel;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(msg) = fwd_channel.wait() => {
                        match msg {
                            russh::ChannelMsg::Data { data } => {
                                if reader_tx.send(data.to_vec()).await.is_err() {
                                    break;
                                }
                            }
                            russh::ChannelMsg::Eof | russh::ChannelMsg::Close => break,
                            _ => {}
                        }
                    }
                    Some(data) = writer_rx.recv() => {
                        if fwd_channel.data(&data[..]).await.is_err() {
                            break;
                        }
                    }
                    else => break,
                }
            }
        });

        // Use the channel as a transport for a new SSH connection to the target
        let stream = ChannelStream::new(reader_rx, writer_tx);

        let host_key_fingerprint = Arc::new(Mutex::new(None));
        let server_banner = Arc::new(Mutex::new(None));

        let handler = ClientHandler {
            host_key_fingerprint: host_key_fingerprint.clone(),
            server_banner: server_banner.clone(),
            forwards: Arc::new(crate::portfwd::remote::Router::default()),
        };

        let ssh_config = Arc::new(client::Config::default());
        let mut handle = client::connect_stream(ssh_config, stream, handler).await?;

        let fingerprint =
            Self::verify_and_login(&mut handle, target_config, &host_key_fingerprint, verifier)
                .await?;

        let banner = server_banner.lock().await.take();
        let session_id = uuid::Uuid::new_v4().to_string();

        Ok((
            SshSession {
                handle: Arc::new(handle),
                session_id,
                host_key: fingerprint.clone(),
                jump_host: Some(jump_config.hostname.clone()),
                forwarding: Arc::new(Mutex::new(None)),
            },
            fingerprint,
            banner,
        ))
    }
}

/// A tokio AsyncRead + AsyncWrite wrapper around mpsc channels,
/// used to bridge a forwarded SSH channel as a stream for russh's connect_stream.
struct ChannelStream {
    reader: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<Vec<u8>>>,
    writer: tokio::sync::Mutex<tokio::sync::mpsc::Sender<Vec<u8>>>,
    read_buf: std::sync::Mutex<Vec<u8>>,
}

impl ChannelStream {
    fn new(
        reader: tokio::sync::mpsc::Receiver<Vec<u8>>,
        writer: tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Self {
        Self {
            reader: tokio::sync::Mutex::new(reader),
            writer: tokio::sync::Mutex::new(writer),
            read_buf: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl tokio::io::AsyncRead for ChannelStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;

        let this = self.get_mut();

        // Try to drain from internal buffer first
        if let Ok(mut read_buf) = this.read_buf.lock() {
            if !read_buf.is_empty() {
                let n = read_buf.len().min(buf.remaining());
                buf.put_slice(&read_buf[..n]);
                read_buf.drain(..n);
                return Poll::Ready(Ok(()));
            }
        }

        // Try to receive from channel
        let mut reader = match this.reader.try_lock() {
            Ok(r) => r,
            Err(_) => return Poll::Pending,
        };

        match reader.poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                let n = data.len().min(buf.remaining());
                buf.put_slice(&data[..n]);
                if n < data.len() {
                    if let Ok(mut read_buf) = this.read_buf.lock() {
                        read_buf.extend_from_slice(&data[n..]);
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl tokio::io::AsyncWrite for ChannelStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let writer = match this.writer.try_lock() {
            Ok(w) => w,
            Err(_) => return std::task::Poll::Pending,
        };
        let data = buf.to_vec();
        let len = data.len();
        match writer.try_send(data) {
            Ok(()) => std::task::Poll::Ready(Ok(len)),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => std::task::Poll::Pending,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => std::task::Poll::Ready(Err(
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "channel closed"),
            )),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl SshSession {
    pub async fn open_shell(
        &mut self,
        term: &str,
        cols: u32,
        rows: u32,
    ) -> Result<Channel<Msg>, SshError> {
        let channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(SshError::Russh)?;

        channel
            .request_pty(false, term, cols, rows, 0, 0, &[])
            .await
            .map_err(SshError::Russh)?;

        channel
            .request_shell(false)
            .await
            .map_err(SshError::Russh)?;

        Ok(channel)
    }

    pub async fn close(&self) -> Result<(), SshError> {
        self.handle
            .disconnect(Disconnect::ByApplication, "goodbye", "en")
            .await
            .map_err(SshError::Russh)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_connect_config_new() {
        let config = ConnectConfig::new(
            "example.com".to_string(),
            "user".to_string(),
            AuthMethod::Agent,
        );
        assert_eq!(config.hostname, "example.com");
        assert_eq!(config.port, 22);
        assert_eq!(config.username, "user");
    }

    #[test]
    fn test_connect_config_clone() {
        let config = ConnectConfig {
            hostname: "host.example.com".to_string(),
            port: 2222,
            username: "deploy".to_string(),
            auth: AuthMethod::Agent,
            timeout: std::time::Duration::from_secs(5),
        };
        let cloned = config.clone();
        assert_eq!(cloned.hostname, config.hostname);
        assert_eq!(cloned.port, config.port);
        assert_eq!(cloned.username, config.username);
    }

    #[test]
    fn test_auth_method_variants() {
        let pw = AuthMethod::Password("secret".to_string());
        assert!(matches!(pw, AuthMethod::Password(_)));

        let key = AuthMethod::KeyFile {
            path: "/home/user/.ssh/id_ed25519".into(),
            passphrase: None,
        };
        assert!(matches!(key, AuthMethod::KeyFile { .. }));

        let agent = AuthMethod::Agent;
        assert!(matches!(agent, AuthMethod::Agent));
    }

    #[test]
    fn test_channel_stream_creation() {
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let (writer_tx, _writer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
        let stream = ChannelStream::new(rx, writer_tx);
        // Verify the stream was created successfully
        assert!(stream.read_buf.lock().unwrap().is_empty());
        drop(tx);
    }

    #[test]
    fn test_ssh_error_display() {
        let err = SshError::Connection("timeout".to_string());
        assert_eq!(err.to_string(), "Connection error: timeout");

        let err = SshError::Auth("bad key".to_string());
        assert_eq!(err.to_string(), "Authentication error: bad key");

        let err = SshError::HostKey("changed".to_string());
        assert_eq!(err.to_string(), "Host key error: changed");

        let err = SshError::Channel("closed".to_string());
        assert_eq!(err.to_string(), "Channel error: closed");
    }
}

#[cfg(test)]
mod connect_timeout_tests {
    use super::*;

    /// Connecting to an address that silently drops packets must fail on our
    /// clock, not the OS's.
    ///
    /// This is the bug that made ESSH look frozen: typing a `192.168.x.x`
    /// address that nothing answers left `russh::client::connect` waiting on
    /// the OS TCP timeout — ~75s on macOS — while the key handler awaited it
    /// inline on the event loop. No redraw, no keys, no way out.
    ///
    /// 192.0.2.0/24 is TEST-NET-1 (RFC 5737): reserved for documentation and
    /// guaranteed not to be routed, so nothing answers and nothing is
    /// disturbed by the test.
    #[tokio::test]
    async fn an_unroutable_address_fails_on_our_timeout_not_the_os() {
        let config = ConnectConfig {
            hostname: "192.0.2.1".to_string(),
            port: 22,
            username: "nobody".to_string(),
            auth: AuthMethod::Agent,
            timeout: Duration::from_millis(300),
        };

        let started = std::time::Instant::now();
        let result = SshClient::connect(&config, &AcceptAnyHostKey).await;
        let elapsed = started.elapsed();

        // `SshSession` is not Debug, so match rather than unwrap_err.
        let msg = match result {
            Ok(_) => panic!("an unroutable address must not connect"),
            Err(e) => e.to_string(),
        };
        assert!(
            elapsed < Duration::from_secs(5),
            "gave up after {elapsed:?} — the timeout is not being applied"
        );
        assert!(
            msg.contains("no response from 192.0.2.1:22"),
            "the error should name the host and the wait, got: {msg}"
        );
    }

    #[test]
    fn the_configured_timeout_is_clamped_above_zero() {
        // A zero would fail every connection instantly and read as a broken
        // network rather than a bad setting.
        let mut cfg = crate::config::AppConfig::default();
        cfg.general.connect_timeout = 0;
        assert!(cfg.connect_timeout() >= Duration::from_secs(1));
    }
}
