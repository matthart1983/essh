//! Who we agree to log in to.
//!
//! `ssh::SshClient` will not authenticate until a `HostKeyVerifier` has
//! accepted the server's key. The one here reads the trust store for the TUI,
//! reconnects and the fleet. `essh connect` has its own, in `main`, which can
//! also ask about a changed key.
//!
//! Every failure refuses, including a trust store that cannot be opened.

use std::path::PathBuf;

use crate::audit::{AuditEventType, AuditLogger};
use crate::cache::{CacheDb, CacheError, HostKeyStatus};
use crate::config::TofuPolicy;
use crate::ssh::{HostKeyVerifier, SshError};

/// Shows a hostname, port and fingerprint, and returns whether to trust them.
pub type AskToTrust = fn(&str, u16, &str) -> anyhow::Result<bool>;

/// What to do with a host the store has no key for.
#[derive(Clone, Copy, Debug)]
enum OnUnknown {
    /// Ask the person at the keyboard, and record the key if they agree.
    Ask(AskToTrust),
    /// Record the key and continue.
    Trust,
    /// Continue without recording it. A key recorded by a background sweep
    /// would silence the question a later `essh connect` should ask.
    Allow,
    Refuse,
}

/// Checks the trust store. A changed key is always refused.
pub struct StoredHostKeys<'a> {
    on_unknown: OnUnknown,
    audit: Option<(&'a AuditLogger, &'a str)>,
    /// `None` is the user's own store.
    db_path: Option<PathBuf>,
}

impl<'a> StoredHostKeys<'a> {
    /// A session the user opened from the TUI.
    pub fn for_session(
        policy: &TofuPolicy,
        audit: &'a AuditLogger,
        session_id: &'a str,
        ask: AskToTrust,
    ) -> StoredHostKeys<'a> {
        StoredHostKeys {
            on_unknown: match policy {
                TofuPolicy::Strict => OnUnknown::Refuse,
                TofuPolicy::Prompt => OnUnknown::Ask(ask),
                TofuPolicy::Auto => OnUnknown::Trust,
            },
            audit: Some((audit, session_id)),
            db_path: None,
        }
    }

    /// The fleet sweep, broadcasts, `essh diff` and group commands. None of
    /// them can ask, and none of them uses a password.
    pub fn for_background(policy: &TofuPolicy) -> StoredHostKeys<'static> {
        StoredHostKeys {
            on_unknown: match policy {
                TofuPolicy::Strict => OnUnknown::Refuse,
                TofuPolicy::Prompt | TofuPolicy::Auto => OnUnknown::Allow,
            },
            audit: None,
            db_path: None,
        }
    }

    /// An automatic reconnect. The first connection recorded the key, so a
    /// host the store no longer knows was removed on purpose, and the saved
    /// password must not go to whatever answers now.
    pub fn for_reconnect() -> StoredHostKeys<'static> {
        StoredHostKeys {
            on_unknown: OnUnknown::Refuse,
            audit: None,
            db_path: None,
        }
    }

    #[cfg(test)]
    pub fn with_store(mut self, path: PathBuf) -> Self {
        self.db_path = Some(path);
        self
    }

    fn trust(
        &self,
        db: &CacheDb,
        hostname: &str,
        port: u16,
        fingerprint: &str,
    ) -> Result<(), SshError> {
        db.trust_host(hostname, None, port, fingerprint, "ssh")
            .map_err(store_error)?;
        self.log(hostname, port, AuditEventType::HostKeyNewTrust, fingerprint);
        Ok(())
    }

    fn log(&self, hostname: &str, port: u16, event: AuditEventType, fingerprint: &str) {
        if let Some((audit, session_id)) = self.audit {
            audit.log_host_key_event(session_id, hostname, port, event, fingerprint);
        }
    }
}

pub fn store_error(e: CacheError) -> SshError {
    SshError::HostKey(format!("could not read the trust store: {e}"))
}

impl HostKeyVerifier for StoredHostKeys<'_> {
    fn verify(&self, hostname: &str, port: u16, fingerprint: &str) -> Result<(), SshError> {
        let db = match &self.db_path {
            Some(path) => CacheDb::open(path),
            None => CacheDb::open_default(),
        }
        .map_err(store_error)?;

        match db
            .check_host_key(hostname, port, fingerprint)
            .map_err(store_error)?
        {
            HostKeyStatus::Trusted => {
                self.log(hostname, port, AuditEventType::HostKeyVerified, fingerprint);
                Ok(())
            }
            HostKeyStatus::Unknown => match self.on_unknown {
                OnUnknown::Ask(ask) => {
                    let agreed = ask(hostname, port, fingerprint)
                        .map_err(|e| SshError::HostKey(format!("could not ask: {e}")))?;
                    if agreed {
                        return self.trust(&db, hostname, port, fingerprint);
                    }
                    self.log(hostname, port, AuditEventType::HostKeyRejected, fingerprint);
                    Err(SshError::HostKey(format!(
                        "not connected: the host key for {hostname}:{port} was not trusted"
                    )))
                }
                OnUnknown::Trust => self.trust(&db, hostname, port, fingerprint),
                OnUnknown::Allow => Ok(()),
                OnUnknown::Refuse => {
                    self.log(hostname, port, AuditEventType::HostKeyRejected, fingerprint);
                    Err(SshError::HostKey(format!(
                        "REFUSED: no trusted host key for {hostname}:{port} (offered {fingerprint})"
                    )))
                }
            },
            // A changed key is the signal host key verification exists to
            // raise. The old key has to be removed deliberately, by a person
            // who has confirmed why it changed.
            HostKeyStatus::Changed {
                old_fingerprint,
                old_last_seen,
            } => {
                self.log(hostname, port, AuditEventType::HostKeyChanged, fingerprint);
                tracing::error!(
                    host = %hostname,
                    "{}",
                    crate::diagnose::explain_host_key_change(
                        &old_fingerprint,
                        fingerprint,
                        hostname
                    )
                );
                Err(SshError::HostKey(format!(
                    "REFUSED: host key for {hostname} changed (last seen {}). \
                     Known {old_fingerprint}, offered {fingerprint}. Confirm out of band, then \
                     `essh hosts remove {hostname}` to accept the new key.",
                    crate::format::relative_time(&old_last_seen),
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use russh::server::{self, Auth, Msg, Server as _, Session};
    use russh::Channel;

    use crate::ssh::{AuthMethod, ConnectConfig, SshClient};

    type Seen = Arc<Mutex<Vec<String>>>;

    /// Accepts every login, and writes down each one it was offered.
    #[derive(Clone)]
    struct Recorder {
        seen: Seen,
    }

    impl server::Server for Recorder {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for Recorder {
        type Error = russh::Error;

        async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
            self.seen.lock().unwrap().push(password.to_string());
            Ok(Auth::Accept)
        }

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            _: server::PublicKeyOffer<'_>,
        ) -> Result<Auth, Self::Error> {
            self.seen.lock().unwrap().push("publickey".into());
            Ok(Auth::Accept)
        }

        async fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<Msg>,
            host: &str,
            port: u32,
            _: &str,
            _: u32,
            reply: server::ChannelOpenHandle,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            let mut target = tokio::net::TcpStream::connect((host, port as u16)).await?;
            reply.accept().await;
            tokio::spawn(async move {
                let mut channel = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut channel, &mut target).await;
            });
            Ok(())
        }

        async fn tcpip_forward(
            &mut self,
            _: &str,
            _: &mut u32,
            _: &mut Session,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    struct TestServer {
        port: u16,
        fingerprint: String,
        seen: Seen,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        async fn start() -> Self {
            Self::start_on(0).await
        }

        async fn start_on(port: u16) -> Self {
            let pem = ssh_key::PrivateKey::random(
                &mut ssh_key::rand_core::OsRng,
                ssh_key::Algorithm::Ed25519,
            )
            .unwrap()
            .to_openssh(ssh_key::LineEnding::LF)
            .unwrap();
            let key = russh::keys::decode_secret_key(&pem, None).unwrap();
            let fingerprint = key
                .public_key()
                .fingerprint(russh::keys::HashAlg::Sha256)
                .to_string();
            let mut config = server::Config::default();
            config.keys = vec![key];

            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Seen::default();
            let mut recorder = Recorder { seen: seen.clone() };
            let task = tokio::spawn(async move {
                let _ = recorder.run_on_socket(Arc::new(config), &listener).await;
            });
            Self {
                port,
                fingerprint,
                seen,
                task,
            }
        }

        fn config(&self) -> ConnectConfig {
            ConnectConfig {
                hostname: "127.0.0.1".into(),
                port: self.port,
                username: "tester".into(),
                auth: AuthMethod::Password("hunter2".into()),
                timeout: Duration::from_secs(10),
            }
        }

        fn logins(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    struct Store {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl Store {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cache.db");
            Self { _dir: dir, path }
        }

        fn trust(&self, port: u16, fingerprint: &str) {
            CacheDb::open(&self.path)
                .unwrap()
                .trust_host("127.0.0.1", None, port, fingerprint, "ssh")
                .unwrap();
        }

        fn known(&self, port: u16) -> Option<String> {
            CacheDb::open(&self.path)
                .unwrap()
                .list_hosts()
                .unwrap()
                .into_iter()
                .find(|h| h.port == port)
                .map(|h| h.fingerprint)
        }

        fn verifier(&self, on_unknown: OnUnknown) -> StoredHostKeys<'static> {
            StoredHostKeys {
                on_unknown,
                audit: None,
                db_path: Some(self.path.clone()),
            }
        }
    }

    fn refusal<T>(result: Result<T, SshError>) -> String {
        match result {
            Err(SshError::HostKey(why)) => why,
            Err(e) => panic!("expected a host key refusal, got {e}"),
            Ok(_) => panic!("expected a host key refusal, but it connected"),
        }
    }

    #[tokio::test]
    async fn a_changed_key_is_refused_before_the_password_is_sent() {
        let server = TestServer::start().await;
        let store = Store::new();
        store.trust(server.port, "SHA256:the-real-server");

        for on_unknown in [OnUnknown::Trust, OnUnknown::Allow, OnUnknown::Refuse] {
            let why =
                refusal(SshClient::connect(&server.config(), &store.verifier(on_unknown)).await);
            assert!(why.contains("changed"), "{why}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(server.logins(), Vec::<String>::new());
        assert_eq!(
            store.known(server.port).as_deref(),
            Some("SHA256:the-real-server"),
            "a refused key must not replace the trusted one"
        );
    }

    #[tokio::test]
    async fn a_trusted_key_logs_in() {
        let server = TestServer::start().await;
        let store = Store::new();
        store.trust(server.port, &server.fingerprint);
        let (_session, fingerprint, _) =
            SshClient::connect(&server.config(), &store.verifier(OnUnknown::Refuse))
                .await
                .expect("connect");
        assert_eq!(fingerprint, server.fingerprint);
        assert_eq!(server.logins(), ["hunter2"]);
    }

    #[tokio::test]
    async fn an_unknown_key_follows_the_policy() {
        let server = TestServer::start().await;
        let store = Store::new();

        refusal(SshClient::connect(&server.config(), &store.verifier(OnUnknown::Refuse)).await);
        assert_eq!(server.logins(), Vec::<String>::new());

        SshClient::connect(&server.config(), &store.verifier(OnUnknown::Allow))
            .await
            .expect("allowed");
        assert_eq!(store.known(server.port), None, "allowed, not recorded");

        SshClient::connect(&server.config(), &store.verifier(OnUnknown::Trust))
            .await
            .expect("trusted on first use");
        assert_eq!(store.known(server.port), Some(server.fingerprint.clone()));
    }

    #[tokio::test]
    async fn the_default_policy_asks_before_the_password_is_sent() {
        let server = TestServer::start().await;
        let store = Store::new();
        let audit = AuditLogger::new(PathBuf::new(), false);
        let asking = |ask| {
            StoredHostKeys::for_session(&TofuPolicy::default(), &audit, "s", ask)
                .with_store(store.path.clone())
        };

        refusal(SshClient::connect(&server.config(), &asking(|_, _, _| Ok(false))).await);
        refusal(
            SshClient::connect(
                &server.config(),
                &asking(|_, _, _| Err(anyhow::anyhow!("no terminal"))),
            )
            .await,
        );
        assert_eq!(server.logins(), Vec::<String>::new());
        assert_eq!(store.known(server.port), None);

        SshClient::connect(&server.config(), &asking(|_, _, _| Ok(true)))
            .await
            .expect("agreed");
        assert_eq!(store.known(server.port), Some(server.fingerprint.clone()));

        SshClient::connect(&server.config(), &asking(|_, _, _| panic!("asked twice")))
            .await
            .expect("already trusted");
    }

    #[tokio::test]
    async fn a_jump_host_with_a_changed_key_gets_nothing() {
        let (jump, target) = (TestServer::start().await, TestServer::start().await);
        let store = Store::new();
        store.trust(jump.port, "SHA256:the-real-bastion");
        store.trust(target.port, &target.fingerprint);

        refusal(
            SshClient::connect_via_jump(
                &jump.config(),
                &target.config(),
                &store.verifier(OnUnknown::Trust),
            )
            .await,
        );
        assert_eq!(jump.logins(), Vec::<String>::new());
        assert_eq!(target.logins(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_changed_target_behind_a_good_jump_host_gets_nothing() {
        let (jump, target) = (TestServer::start().await, TestServer::start().await);
        let store = Store::new();
        store.trust(jump.port, &jump.fingerprint);
        store.trust(target.port, "SHA256:the-real-target");
        let verifier = store.verifier(OnUnknown::Trust);

        refusal(SshClient::connect_via_jump(&jump.config(), &target.config(), &verifier).await);
        assert_eq!(jump.logins(), ["hunter2"]);
        assert_eq!(target.logins(), Vec::<String>::new());

        store.trust(target.port, &target.fingerprint);
        SshClient::connect_via_jump(&jump.config(), &target.config(), &verifier)
            .await
            .expect("both keys are right");
        assert_eq!(target.logins(), ["hunter2"]);
    }

    #[tokio::test]
    async fn the_fleet_pool_refuses_a_changed_key() {
        let server = TestServer::start().await;
        let store = Store::new();
        store.trust(server.port, "SHA256:the-real-server");
        let pool = crate::fleet::pool::FleetPool::new(Arc::new(
            StoredHostKeys::for_background(&TofuPolicy::Prompt).with_store(store.path.clone()),
        ));
        let why = pool
            .share()
            .exec(&server.config(), "uptime")
            .await
            .expect_err("must refuse");
        assert!(why.contains("changed"), "{why}");
        assert_eq!(server.logins(), Vec::<String>::new());
    }

    /// The forwarding link is a second login, made later. A server that has
    /// been swapped since must not receive it.
    #[tokio::test]
    async fn the_forwarding_connection_must_match_the_session() {
        let first = TestServer::start().await;
        let config = first.config();
        let (session, _, _) = SshClient::connect(&config, &crate::ssh::AcceptAnyHostKey)
            .await
            .expect("connect");
        first.task.abort();
        let _ = first.task.await;
        let impostor = TestServer::start_on(config.port).await;

        refusal(
            session
                .request_remote_forward(
                    &config,
                    "localhost",
                    4000,
                    "127.0.0.1",
                    9,
                    Arc::new(AtomicU64::new(0)),
                )
                .await,
        );
        assert_eq!(impostor.logins(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_unreadable_store_refuses() {
        let server = TestServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let verifier =
            StoredHostKeys::for_background(&TofuPolicy::Auto).with_store(dir.path().to_path_buf());
        refusal(SshClient::connect(&server.config(), &verifier).await);
        assert_eq!(server.logins(), Vec::<String>::new());
    }

    #[test]
    fn strict_refuses_unknown_hosts_everywhere() {
        let audit = AuditLogger::new(PathBuf::new(), false);
        let strict = TofuPolicy::Strict;
        for v in [
            StoredHostKeys::for_session(&strict, &audit, "s", |_, _, _| Ok(true)),
            StoredHostKeys::for_background(&strict),
            StoredHostKeys::for_reconnect(),
        ] {
            assert!(matches!(v.on_unknown, OnUnknown::Refuse));
        }
    }
}
