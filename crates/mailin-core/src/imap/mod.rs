//! IMAP client: connection setup, mailbox listing, header/body fetches and
//! flag updates. The protocol crate is contained in this module; the rest of
//! the core only sees Mailin types.

pub(crate) mod decode;
pub(crate) mod parse;

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_imap::Session;
use async_imap::types::{Flag, Mailbox, Name, NameAttribute};
use futures_util::TryStreamExt;
use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::account::{AuthMethod, Security, ServerSettings};
use crate::error::{Error, Result};
use crate::model::FolderRole;

use self::parse::ParsedHeader;

/// XOAUTH2 authenticator for async_imap.
///
/// Implements the `async_imap::Authenticator` trait to provide the
/// XOAUTH2 authentication string format expected by the server.
struct Xoauth2Authenticator {
    user: String,
    access_token: String,
}

impl async_imap::Authenticator for &Xoauth2Authenticator {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        // XOAUTH2 format: user=<user>\x01auth=Bearer <token>\x01\x01
        format!(
            "user={}\x01auth=Bearer {}\x01\x01",
            self.user, self.access_token
        )
    }
}

/// Abstraction over the two stream flavours used for IMAP so that
/// `async_imap::Session` can be a single type.
#[derive(Debug)]
pub(crate) enum ImapStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for ImapStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ImapStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

impl ImapStream {
    fn into_plain(self) -> Result<TcpStream> {
        match self {
            Self::Plain(stream) => Ok(stream),
            Self::Tls(_) => Err(Error::Protocol(
                "STARTTLS was requested on an already encrypted stream".into(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteFolder {
    pub name: String,
    pub delimiter: String,
    pub attributes: Vec<String>,
    pub role: FolderRole,
}

impl RemoteFolder {
    pub fn is_selectable(&self) -> bool {
        !self
            .attributes
            .iter()
            .any(|a| a.eq_ignore_ascii_case("\\Noselect"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteHeader {
    pub uid: u32,
    pub flags: Vec<String>,
    pub internal_date: Option<i64>,
    pub size: Option<u32>,
    pub header: Option<Vec<u8>>,
    pub parsed: ParsedHeader,
}

/// What the server told us outside of commands since the last drain.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnsolicitedSummary {
    /// EXISTS/RECENT: the mailbox content changed (usually new mail).
    pub new_data: bool,
    /// EXPUNGE/VANISHED: messages were permanently removed.
    pub expunged: bool,
    /// Unsolicited FETCH: flags changed on existing messages.
    pub flags_changed: bool,
}

/// Choose the XOAUTH2 bearer token for an OAuth2 account.
///
/// `password` is the caller's secret slot (the engine puts the current access
/// token there). It is never used for a plaintext LOGIN on an OAuth2 account:
/// if neither source has a token, authentication fails instead of downgrading.
fn oauth2_access_token<'a>(stored: &'a str, password: &'a str) -> Result<&'a str> {
    let token = if !stored.is_empty() { stored } else { password };
    if token.is_empty() {
        Err(Error::OAuth(
            "OAuth2 access token not configured for this account".into(),
        ))
    } else {
        Ok(token)
    }
}

pub(crate) struct ImapSession {
    inner: Session<ImapStream>,
    condstore: bool,
    idle: bool,
    /// RFC 6851 MOVE support.
    supports_move: bool,
    /// RFC 4315 UIDPLUS support.
    supports_uidplus: bool,
}

impl fmt::Debug for ImapSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapSession")
            .field("condstore", &self.condstore)
            .field("idle", &self.idle)
            .field("supports_move", &self.supports_move)
            .field("supports_uidplus", &self.supports_uidplus)
            .finish_non_exhaustive()
    }
}

impl ImapSession {
    pub async fn connect(
        settings: &ServerSettings,
        password: &str,
        tls: Arc<ClientConfig>,
    ) -> Result<Self> {
        let tcp = TcpStream::connect((settings.host.as_str(), settings.port))
            .await
            .map_err(|e| {
                Error::Imap(format!(
                    "could not connect to {}:{}: {e}",
                    settings.host, settings.port
                ))
            })?;
        let _ = tcp.set_nodelay(true);

        let stream = match settings.security {
            Security::None => ImapStream::Plain(tcp),
            Security::Tls => ImapStream::Tls(Box::new(
                crate::tls::connect(tls, &settings.host, tcp).await?,
            )),
            Security::StartTls => {
                let mut client = async_imap::Client::new(ImapStream::Plain(tcp));
                // Consume the server greeting before sending STARTTLS, and
                // require `* OK`: a `* BYE` means the server is refusing us,
                // and `* PREAUTH` claims we are already authenticated — both
                // must fail loudly instead of proceeding into the upgrade.
                let greeting = client
                    .read_response()
                    .await
                    .map_err(|e| Error::Imap(format!("could not read greeting: {e}")))?;
                match greeting.as_ref().map(|data| data.parsed()) {
                    Some(async_imap::imap_proto::Response::Data {
                        status: async_imap::imap_proto::Status::Ok,
                        ..
                    }) => {}
                    Some(_) => {
                        return Err(Error::Imap(
                            "the server greeting was not * OK; refusing to continue".into(),
                        ));
                    }
                    None => {
                        return Err(Error::Imap(
                            "the server closed the connection before the greeting".into(),
                        ));
                    }
                }
                client
                    .run_command_and_check_ok("STARTTLS", None)
                    .await
                    .map_err(|e| Error::Imap(format!("STARTTLS was refused: {e}")))?;
                let tcp = client.into_inner().into_plain()?;
                ImapStream::Tls(Box::new(
                    crate::tls::connect(tls, &settings.host, tcp).await?,
                ))
            }
        };

        let client = async_imap::Client::new(stream);

        // Authenticate based on the configured method
        let mut session = if settings.auth_method == AuthMethod::OAuth2 {
            // Prefer the stored token, then the caller's secret slot. An
            // empty token is a configuration error, never a plaintext LOGIN.
            let token = oauth2_access_token(&settings.oauth2.access_token, password)?;
            let authenticator = Xoauth2Authenticator {
                user: settings.username.clone(),
                access_token: token.to_owned(),
            };
            client
                .authenticate("XOAUTH2", &authenticator)
                .await
                .map_err(|(e, _)| Error::Imap(format!("XOAUTH2 authentication failed: {e}")))?
        } else {
            // Use traditional password authentication
            client
                .login(&settings.username, password)
                .await
                .map_err(|(e, _)| Error::Imap(format!("login failed: {e}")))?
        };

        // A transient failure must not silently switch off every optional
        // feature (CONDSTORE, IDLE, MOVE, UIDPLUS): read the capabilities
        // once more and only fall back to the conservative defaults after a
        // second failure, with a warning.
        let capabilities = match session.capabilities().await {
            Ok(capabilities) => Some(capabilities),
            Err(error) => {
                tracing::warn!(%error, "could not read the IMAP capabilities; retrying");
                match session.capabilities().await {
                    Ok(capabilities) => Some(capabilities),
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "could not read the IMAP capabilities; continuing without the optional features"
                        );
                        None
                    }
                }
            }
        };
        let condstore = capabilities
            .as_ref()
            .is_some_and(|caps| caps.has_str("CONDSTORE"));
        let idle = capabilities
            .as_ref()
            .is_some_and(|caps| caps.has_str("IDLE"));
        let supports_move = capabilities
            .as_ref()
            .is_some_and(|caps| caps.has_str("MOVE"));
        let supports_uidplus = capabilities
            .as_ref()
            .is_some_and(|caps| caps.has_str("UIDPLUS"));

        Ok(Self {
            inner: session,
            condstore,
            idle,
            supports_move,
            supports_uidplus,
        })
    }

    pub fn supports_condstore(&self) -> bool {
        self.condstore
    }

    /// Drain the server's unsolicited responses (EXISTS / EXPUNGE / FETCH /
    /// VANISHED) that arrived outside a command.
    ///
    /// The channel is bounded; if it is never read, notifications are dropped
    /// silently and deletions made by other clients go unnoticed until the
    /// next full sync. Returns whether an expunge/vanish was reported, so the
    /// caller can run a deletion-aware refresh of the selected mailbox.
    pub(crate) fn drain_unsolicited(&mut self) -> UnsolicitedSummary {
        let mut summary = UnsolicitedSummary::default();
        while let Ok(response) = self.inner.unsolicited_responses.try_recv() {
            match response {
                async_imap::types::UnsolicitedResponse::Exists(_)
                | async_imap::types::UnsolicitedResponse::Recent(_) => {
                    summary.new_data = true;
                }
                async_imap::types::UnsolicitedResponse::Expunge(_) => {
                    summary.expunged = true;
                }
                async_imap::types::UnsolicitedResponse::Other(data) => {
                    use async_imap::imap_proto::Response;
                    match data.parsed() {
                        Response::Expunge(_) => summary.expunged = true,
                        Response::Vanished { uids, .. } if !uids.is_empty() => {
                            summary.expunged = true;
                        }
                        Response::Fetch(_, _) => summary.flags_changed = true,
                        _ => {}
                    }
                }
                async_imap::types::UnsolicitedResponse::Status { .. } => {}
            }
        }
        summary
    }

    pub fn supports_idle(&self) -> bool {
        self.idle
    }

    pub(crate) fn supports_move(&self) -> bool {
        self.supports_move
    }

    pub(crate) fn supports_uidplus(&self) -> bool {
        self.supports_uidplus
    }

    pub(crate) fn into_session(self) -> Session<ImapStream> {
        self.inner
    }

    pub(crate) fn from_session(
        inner: Session<ImapStream>,
        condstore: bool,
        idle: bool,
        supports_move: bool,
        supports_uidplus: bool,
    ) -> Self {
        Self {
            inner,
            condstore,
            idle,
            supports_move,
            supports_uidplus,
        }
    }

    pub async fn logout(mut self) {
        let _ = self.inner.logout().await;
    }

    pub async fn list_folders(&mut self) -> Result<Vec<RemoteFolder>> {
        let mut stream = self
            .inner
            .list(Some(""), Some("*"))
            .await
            .map_err(|e| Error::Imap(format!("LIST failed: {e}")))?;
        let mut folders = Vec::new();
        loop {
            let name = stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("LIST failed: {e}")))?;
            let Some(name) = name else { break };
            folders.push(remote_folder(&name));
        }
        Ok(folders)
    }

    pub async fn select(&mut self, mailbox: &str) -> Result<Mailbox> {
        // Mailbox names are stored decoded (Unicode); the wire wants
        // Modified UTF-7 (RFC 3501 §5.1.3), exactly like CREATE/APPEND.
        let wire = decode::mutf7_encode(mailbox);
        let result = if self.condstore {
            self.inner.select_condstore(&wire).await
        } else {
            self.inner.select(&wire).await
        };
        result.map_err(|e| Error::Imap(format!("SELECT {mailbox} failed: {e}")))
    }

    /// Search by UID, e.g. `ALL` or `UID 42:*`.
    pub async fn search(&mut self, query: &str) -> Result<HashSet<u32>> {
        self.inner
            .uid_search(query)
            .await
            .map_err(|e| Error::Imap(format!("UID SEARCH {query} failed: {e}")))
    }

    pub async fn fetch_headers(&mut self, uids: &[u32]) -> Result<Vec<RemoteHeader>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let set = uid_set(uids);
        let mut stream = self
            .inner
            .uid_fetch(
                &set,
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER])",
            )
            .await
            .map_err(|e| Error::Imap(format!("UID FETCH (headers) failed: {e}")))?;
        let mut headers = Vec::with_capacity(uids.len());
        loop {
            let fetch = stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("UID FETCH (headers) failed: {e}")))?;
            let Some(fetch) = fetch else { break };
            let Some(uid) = fetch.uid else { continue };
            let raw = fetch.header().map(<[u8]>::to_vec);
            let parsed = raw.as_deref().map(parse::parse_header).unwrap_or_default();
            headers.push(RemoteHeader {
                uid,
                flags: fetch.flags().map(flag_to_string).collect(),
                internal_date: fetch.internal_date().map(|d| d.timestamp()),
                size: fetch.size,
                header: raw,
                parsed,
            });
        }
        Ok(headers)
    }

    /// Flags for every message in the selected folder, used by a full sync to
    /// notice changes made by other clients.
    pub async fn fetch_all_flags(&mut self) -> Result<Vec<(u32, Vec<String>)>> {
        let mut stream = self
            .inner
            .uid_fetch("1:*", "(UID FLAGS)")
            .await
            .map_err(|e| Error::Imap(format!("UID FETCH (flags) failed: {e}")))?;
        let mut flags = Vec::new();
        loop {
            let fetch = stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("UID FETCH (flags) failed: {e}")))?;
            let Some(fetch) = fetch else { break };
            if let Some(uid) = fetch.uid {
                flags.push((uid, fetch.flags().map(flag_to_string).collect()));
            }
        }
        Ok(flags)
    }

    /// Fetch flags for a specific set of UIDs, used by the MODSEQ flag-delta sync.
    pub async fn fetch_flags_for_uids(&mut self, uids: &[u32]) -> Result<Vec<(u32, Vec<String>)>> {
        self.fetch_flags_query(uids, "(UID FLAGS)").await
    }

    /// Fetch flags with a CONDSTORE `CHANGEDSINCE` modifier (RFC 7162 §3.1.3).
    ///
    /// The modifier makes the server return only messages whose modseq is
    /// still greater than `modseq` *at FETCH time*. Without it, a flag change
    /// racing between the MODSEQ SEARCH and this FETCH would be applied here
    /// and then recorded as "seen" at the new highest modseq — a lost update
    /// until the next full sync. Servers that reject the modifier fall back
    /// to the plain fetch.
    pub async fn fetch_flags_changed_since(
        &mut self,
        uids: &[u32],
        modseq: u64,
    ) -> Result<Vec<(u32, Vec<String>)>> {
        if !self.condstore {
            return self.fetch_flags_for_uids(uids).await;
        }
        let query = format!("(UID FLAGS) (CHANGEDSINCE {modseq})");
        match self.fetch_flags_query(uids, &query).await {
            Ok(flags) => Ok(flags),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "CHANGEDSINCE fetch refused; falling back to a plain flag fetch"
                );
                self.fetch_flags_for_uids(uids).await
            }
        }
    }

    async fn fetch_flags_query(
        &mut self,
        uids: &[u32],
        query: &str,
    ) -> Result<Vec<(u32, Vec<String>)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let set = uid_set(uids);
        let mut stream = self
            .inner
            .uid_fetch(&set, query)
            .await
            .map_err(|e| Error::Imap(format!("UID FETCH (flags) failed: {e}")))?;
        let mut flags = Vec::new();
        loop {
            let fetch = stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("UID FETCH (flags) failed: {e}")))?;
            let Some(fetch) = fetch else { break };
            if let Some(uid) = fetch.uid {
                flags.push((uid, fetch.flags().map(flag_to_string).collect()));
            }
        }
        Ok(flags)
    }

    pub async fn fetch_body(&mut self, uid: u32) -> Result<Option<Vec<u8>>> {
        let mut stream = self
            .inner
            .uid_fetch(uid.to_string(), "(UID BODY.PEEK[])")
            .await
            .map_err(|e| Error::Imap(format!("UID FETCH (body) failed: {e}")))?;
        while let Some(fetch) = stream
            .try_next()
            .await
            .map_err(|e| Error::Imap(format!("UID FETCH (body) failed: {e}")))?
        {
            if let Some(body) = fetch.body() {
                return Ok(Some(body.to_vec()));
            }
        }
        Ok(None)
    }

    /// Add and remove flags on the server. Both lists may be empty.
    pub async fn store_flags(&mut self, uid: u32, add: &[String], remove: &[String]) -> Result<()> {
        self.store_flags_many(&[uid], add, remove).await
    }

    /// Add and remove flags for many messages with at most two `UID STORE`
    /// commands instead of one round-trip per message.
    pub async fn store_flags_many(
        &mut self,
        uids: &[u32],
        add: &[String],
        remove: &[String],
    ) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        if !add.is_empty() {
            self.store_flags_command(uids, "+", add).await?;
        }
        if !remove.is_empty() {
            self.store_flags_command(uids, "-", remove).await?;
        }
        Ok(())
    }

    async fn store_flags_command(
        &mut self,
        uids: &[u32],
        mode: &str,
        flags: &[String],
    ) -> Result<()> {
        for flag in flags {
            validate_flag(flag)?;
        }
        let query = format!("{mode}FLAGS.SILENT ({})", flags.join(" "));
        let mut stream = self
            .inner
            .uid_store(uid_set(uids), &query)
            .await
            .map_err(|e| Error::Imap(format!("UID STORE failed: {e}")))?;
        while stream
            .try_next()
            .await
            .map_err(|e| Error::Imap(format!("UID STORE failed: {e}")))?
            .is_some()
        {}
        Ok(())
    }

    /// Move messages to another mailbox.
    ///
    /// Uses RFC 6851 `UID MOVE` when the server supports it and falls back to
    /// `UID COPY` + `\Deleted` + `EXPUNGE` otherwise.
    pub async fn move_messages(&mut self, uids: &[u32], target: &str) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        let set = uid_set(uids);
        // The target arrives decoded (Unicode); encode for the wire.
        let wire_target = decode::mutf7_encode(target);
        if self.supports_move {
            return self
                .inner
                .uid_mv(&set, &wire_target)
                .await
                .map_err(|e| Error::Imap(format!("UID MOVE to {target} failed: {e}")));
        }

        if !self.supports_uidplus {
            // The fallback ends in a plain EXPUNGE, which removes every
            // \Deleted message in the source mailbox. Check before the copy
            // so a refused expunge cannot leave the message in both folders.
            let foreign = self.foreign_deleted_count(uids).await?;
            if foreign > 0 {
                return Err(Error::Imap(format!(
                    "the server does not support UIDPLUS and {foreign} other message(s) in this mailbox are already marked \\Deleted; refusing to move because the fallback EXPUNGE would delete messages that were not selected"
                )));
            }
        }

        self.inner
            .uid_copy(&set, &wire_target)
            .await
            .map_err(|e| Error::Imap(format!("UID COPY to {target} failed: {e}")))?;
        self.delete_messages(uids).await
    }

    /// Copy messages to another mailbox without removing from source.
    pub async fn copy_messages(&mut self, uids: &[u32], target: &str) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        let set = uid_set(uids);
        let wire_target = decode::mutf7_encode(target);
        self.inner
            .uid_copy(&set, &wire_target)
            .await
            .map_err(|e| Error::Imap(format!("UID COPY to {target} failed: {e}")))
    }

    /// Mark messages `\Deleted` and expunge them from the selected mailbox.
    ///
    /// On servers without UIDPLUS the only way to expunge is a plain `EXPUNGE`,
    /// which removes *all* `\Deleted` messages in the selected mailbox —
    /// including ones other clients marked. Such a deletion is refused when
    /// it would remove messages that were not selected.
    pub async fn delete_messages(&mut self, uids: &[u32]) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.store_flags_command(uids, "+", &["\\Deleted".to_owned()])
            .await?;
        if self.supports_uidplus {
            let mut stream = Box::pin(
                self.inner
                    .uid_expunge(uid_set(uids))
                    .await
                    .map_err(|e| Error::Imap(format!("UID EXPUNGE failed: {e}")))?,
            );
            while stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("UID EXPUNGE failed: {e}")))?
                .is_some()
            {}
        } else {
            // No UIDPLUS: a plain EXPUNGE removes *every* message flagged
            // \Deleted in the selected mailbox, including ones other clients
            // marked. Refuse the deletion when that would destroy messages we
            // did not select, and roll back our own \Deleted flags so the
            // mailbox is left as we found it.
            let foreign = match self.foreign_deleted_count(uids).await {
                Ok(count) => count,
                Err(error) => {
                    // Without the flags there is no way to prove that the
                    // expunge only removes the selected messages.
                    self.rollback_deleted_flags(uids).await;
                    return Err(Error::Imap(format!(
                        "could not inspect the existing \\Deleted flags ({error}); refusing to EXPUNGE on a server without UIDPLUS"
                    )));
                }
            };
            if foreign > 0 {
                self.rollback_deleted_flags(uids).await;
                return Err(Error::Imap(format!(
                    "the server does not support UIDPLUS and {foreign} other message(s) in this mailbox are already marked \\Deleted; refusing to EXPUNGE because it would delete messages that were not selected"
                )));
            }
            let mut stream = Box::pin(
                self.inner
                    .expunge()
                    .await
                    .map_err(|e| Error::Imap(format!("EXPUNGE failed: {e}")))?,
            );
            while stream
                .try_next()
                .await
                .map_err(|e| Error::Imap(format!("EXPUNGE failed: {e}")))?
                .is_some()
            {}
        }
        Ok(())
    }

    /// Undo the `\Deleted` flag that was set before a refused expunge.
    ///
    /// Leaves the mailbox as it was before the deletion attempt, so a later
    /// attempt does not trip over flags this client set.
    async fn rollback_deleted_flags(&mut self, uids: &[u32]) {
        if let Err(error) = self
            .store_flags_command(uids, "-", &["\\Deleted".to_owned()])
            .await
        {
            tracing::warn!(%error, "could not roll back the \\Deleted flags");
        }
    }

    /// Number of messages in the selected mailbox that are marked `\Deleted`
    /// but are not part of `uids`.
    ///
    /// A plain `EXPUNGE` would remove those as well, so a caller that cannot
    /// use `UID EXPUNGE` has to know about them.
    async fn foreign_deleted_count(&mut self, uids: &[u32]) -> Result<usize> {
        let flags = self.fetch_all_flags().await?;
        Ok(flags
            .iter()
            .filter(|(uid, flags)| is_foreign_deleted(uid, flags, uids))
            .count())
    }

    /// Append a raw message, for example a copy of an outgoing message to the
    /// Sent folder.
    pub async fn append(&mut self, mailbox: &str, flags: &str, raw: &[u8]) -> Result<()> {
        // `flags` arrives as a parenthesized flag list, e.g. `(\Seen)`.
        let inner = flags.trim_start_matches('(').trim_end_matches(')');
        for flag in inner.split_whitespace() {
            validate_flag(flag)?;
        }
        let wire = decode::mutf7_encode(mailbox);
        self.inner
            .append(&wire, Some(flags), None, raw)
            .await
            .map_err(|e| Error::Imap(format!("APPEND to {mailbox} failed: {e}")))
    }

    /// Create a new folder on the IMAP server.
    pub async fn create_folder(&mut self, name: &str) -> Result<()> {
        let wire = decode::mutf7_encode(name);
        self.inner
            .create(&wire)
            .await
            .map_err(|e| Error::Imap(format!("CREATE {name} failed: {e}")))
    }

    /// Rename a folder on the IMAP server.
    pub async fn rename_folder(&mut self, old_name: &str, new_name: &str) -> Result<()> {
        let old = decode::mutf7_encode(old_name);
        let new = decode::mutf7_encode(new_name);
        self.inner
            .rename(&old, &new)
            .await
            .map_err(|e| Error::Imap(format!("RENAME {old_name} -> {new_name} failed: {e}")))
    }

    /// Delete a folder on the IMAP server.
    pub async fn delete_folder(&mut self, name: &str) -> Result<()> {
        let wire = decode::mutf7_encode(name);
        self.inner
            .delete(&wire)
            .await
            .map_err(|e| Error::Imap(format!("DELETE {name} failed: {e}")))
    }

    /// Subscribe to a folder on the IMAP server.
    pub async fn subscribe_folder(&mut self, name: &str) -> Result<()> {
        let wire = decode::mutf7_encode(name);
        self.inner
            .subscribe(&wire)
            .await
            .map_err(|e| Error::Imap(format!("SUBSCRIBE {name} failed: {e}")))
    }

    /// Unsubscribe from a folder on the IMAP server.
    pub async fn unsubscribe_folder(&mut self, name: &str) -> Result<()> {
        let wire = decode::mutf7_encode(name);
        self.inner
            .unsubscribe(&wire)
            .await
            .map_err(|e| Error::Imap(format!("UNSUBSCRIBE {name} failed: {e}")))
    }
}

/// Render UIDs as an IMAP sequence set, compressing consecutive runs into
/// `a:b` ranges. A 10k-message bulk flag op otherwise builds a ~60KB command
/// line that some servers reject.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted: Vec<u32> = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut iter = sorted.into_iter();
    let Some(mut start) = iter.next() else {
        return String::new();
    };
    let mut end = start;
    for uid in iter {
        if uid == end + 1 {
            end = uid;
        } else {
            parts.push(uid_range(start, end));
            start = uid;
            end = uid;
        }
    }
    parts.push(uid_range(start, end));
    parts.join(",")
}

fn uid_range(start: u32, end: u32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    }
}

/// Validate a single IMAP flag before it is interpolated into a `UID STORE`
/// command.
///
/// Flags are stored as bare atoms (`RFC 3501 §9`): any byte outside the
/// atom-char set would let a corrupt or malicious flag value inject protocol
/// tokens into the command, so it is rejected. System flags start with `\`
/// followed by ASCII letters (e.g. `\Seen`, `\Answered`, `\Deleted`).
pub fn validate_flag(flag: &str) -> Result<()> {
    let invalid = |why: &str| Error::Protocol(format!("invalid IMAP flag {flag:?}: {why}"));

    if flag.is_empty() {
        return Err(invalid("empty"));
    }
    if let Some(rest) = flag.strip_prefix('\\') {
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(invalid("system flags must be \\ followed by ASCII letters"));
        }
        return Ok(());
    }
    for &b in flag.as_bytes() {
        let forbidden = matches!(
            b,
            b'(' | b')' | b'{' | b'}' | b'%' | b'*' | b'"' | b'\\' | b']'
        ) || b == b' '
            || b.is_ascii_control()
            || b >= 0x80;
        if forbidden {
            return Err(invalid("contains a character that is not an atom-char"));
        }
    }
    Ok(())
}

/// Whether a message is flagged `\Deleted` without being part of `uids`.
///
/// A plain `EXPUNGE` removes those messages as well, so a caller that cannot
/// use `UID EXPUNGE` has to know about them.
fn is_foreign_deleted(uid: &u32, flags: &[String], uids: &[u32]) -> bool {
    !uids.contains(uid)
        && flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("\\Deleted"))
}

fn remote_folder(name: &Name) -> RemoteFolder {
    let attributes: Vec<String> = name.attributes().iter().map(attribute_string).collect();
    // Mailbox names arrive in Modified UTF-7 (RFC 3501 §5.1.3); decode them so
    // non-ASCII names are stored and displayed as Unicode.
    let decoded = decode::mutf7_decode(name.name());
    RemoteFolder {
        role: FolderRole::from_imap(&decoded, &attributes),
        name: decoded,
        delimiter: name.delimiter().unwrap_or("/").to_owned(),
        attributes,
    }
}

fn attribute_string(attribute: &NameAttribute<'_>) -> String {
    match attribute {
        NameAttribute::NoInferiors => "\\Noinferiors".into(),
        NameAttribute::NoSelect => "\\Noselect".into(),
        NameAttribute::Marked => "\\Marked".into(),
        NameAttribute::Unmarked => "\\Unmarked".into(),
        NameAttribute::All => "\\All".into(),
        NameAttribute::Archive => "\\Archive".into(),
        NameAttribute::Drafts => "\\Drafts".into(),
        NameAttribute::Flagged => "\\Flagged".into(),
        NameAttribute::Junk => "\\Junk".into(),
        NameAttribute::Sent => "\\Sent".into(),
        NameAttribute::Trash => "\\Trash".into(),
        NameAttribute::Extension(value) => value.to_string(),
        other => format!("{other:?}"),
    }
}

fn flag_to_string(flag: Flag<'_>) -> String {
    match flag {
        Flag::Seen => "\\Seen".into(),
        Flag::Answered => "\\Answered".into(),
        Flag::Flagged => "\\Flagged".into(),
        Flag::Deleted => "\\Deleted".into(),
        Flag::Draft => "\\Draft".into(),
        Flag::Recent => "\\Recent".into(),
        Flag::MayCreate => "\\*".into(),
        Flag::Custom(value) => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth2_uses_the_stored_token_when_present() {
        assert_eq!(
            oauth2_access_token("stored-token", "caller-secret").expect("token"),
            "stored-token"
        );
    }

    #[test]
    fn oauth2_falls_back_to_the_callers_token_slot() {
        assert_eq!(
            oauth2_access_token("", "caller-secret").expect("token"),
            "caller-secret"
        );
    }

    #[test]
    fn oauth2_with_no_token_is_an_error_not_a_plaintext_fallback() {
        // This is the downgrade-protection regression: an OAuth2 account must
        // never proceed to LOGIN with an empty secret.
        let error = oauth2_access_token("", "").expect_err("no token");
        assert!(
            error.to_string().contains("access token not configured"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn uid_set_is_a_comma_separated_list() {
        assert_eq!(uid_set(&[1, 2, 3]), "1:3");
        assert_eq!(uid_set(&[]), "");
    }

    #[test]
    fn uid_set_compresses_consecutive_runs() {
        assert_eq!(uid_set(&[5, 1, 2, 3, 9, 11, 12]), "1:3,5,9,11:12");
        // Duplicates and unsorted input must not produce duplicate ranges.
        assert_eq!(uid_set(&[3, 3, 1, 2]), "1:3");
        assert_eq!(uid_set(&[42]), "42");
        // A 10k-message bulk op stays a tiny command line.
        let many: Vec<u32> = (1..=10_000).collect();
        assert_eq!(uid_set(&many), "1:10000");
    }

    #[test]
    fn foreign_deleted_messages_are_detected() {
        let selected = vec![1, 2];
        // A selected message is ours: the expunge would remove it anyway.
        assert!(!is_foreign_deleted(&1, &["\\Deleted".into()], &selected));
        // Another client's message: the expunge would remove it too.
        assert!(is_foreign_deleted(&3, &["\\Deleted".into()], &selected));
        // Not deleted: safe to expunge.
        assert!(!is_foreign_deleted(&3, &["\\Seen".into()], &selected));
    }

    #[test]
    fn the_deleted_flag_is_matched_case_insensitively() {
        assert!(is_foreign_deleted(&3, &["\\deleted".into()], &[1]));
    }

    #[test]
    fn noselect_folders_are_not_selectable() {
        let folder = RemoteFolder {
            name: "Archives".into(),
            delimiter: "/".into(),
            attributes: vec!["\\Noselect".into(), "\\HasChildren".into()],
            role: FolderRole::Other,
        };
        assert!(!folder.is_selectable());
    }

    #[test]
    fn special_use_attributes_map_to_roles() {
        let make = |name: &str, attrs: &[&str]| RemoteFolder {
            name: name.into(),
            delimiter: "/".into(),
            attributes: attrs.iter().map(|a| (*a).to_owned()).collect(),
            role: FolderRole::from_imap(
                name,
                &attrs.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
            ),
        };
        assert_eq!(make("INBOX", &[]).role, FolderRole::Inbox);
        assert_eq!(make("Gesendet", &["\\Sent"]).role, FolderRole::Sent);
        assert_eq!(make("Papierkorb", &["\\Trash"]).role, FolderRole::Trash);
        assert_eq!(make("custom", &["\\Noselect"]).role, FolderRole::Other);
    }

    #[test]
    fn flag_injection_is_rejected() {
        assert!(validate_flag("\\Seen").is_ok());
        assert!(validate_flag("$Junk").is_ok());
        assert!(validate_flag("keyword").is_ok());
        assert!(validate_flag("bad flag").is_err()); // space
        assert!(validate_flag("bad)flag").is_err()); // )
        assert!(validate_flag("bad{flag").is_err()); // {
        assert!(validate_flag("").is_err()); // empty
        assert!(validate_flag("\\Bad Chars").is_err()); // space after \
        assert!(validate_flag("\\Bad*").is_err()); // wildcard after \
        assert!(validate_flag("ctrl\u{1}").is_err()); // control char
        assert!(validate_flag("nönascii").is_err()); // non-ASCII
        assert!(validate_flag("bad*flag").is_err()); // list-wildcard
        assert!(validate_flag("bad\"flag").is_err()); // quoted-special
        assert!(validate_flag("bad\\flag").is_err()); // backslash
        assert!(validate_flag("bad]flag").is_err()); // ]
    }

    // ---------------- non-ASCII mailbox names on the wire ----------------
    //
    // Regression: SELECT / UID MOVE / UID COPY used to send the decoded
    // Unicode name verbatim while CREATE/APPEND encoded it. RFC 3501
    // servers reject raw UTF-8 mailbox names, so a folder like `Entwürfe`
    // could be created but never opened or moved into.

    /// Read one CRLF-terminated command line.
    async fn read_command_line<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        loop {
            let byte = stream.read_u8().await.ok()?;
            bytes.push(byte);
            if byte == b'\n' {
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
        }
    }

    /// A minimal plaintext IMAP server that records every command line and
    /// answers just enough for connect + SELECT + MOVE/COPY + LOGOUT.
    async fn spawn_wire_recording_server(
        lines: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            stream
                .write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n")
                .await
                .expect("greeting");
            while let Some(line) = read_command_line(&mut stream).await {
                lines.lock().expect("lines").push(line.clone());
                let upper = line.to_ascii_uppercase();
                let tag = line.split_whitespace().next().unwrap_or("t").to_owned();
                if upper.contains(" LOGIN") {
                    stream
                        .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                        .await
                        .expect("login ok");
                } else if upper.contains("CAPABILITY") {
                    stream
                        .write_all(b"* CAPABILITY IMAP4rev1 MOVE UIDPLUS\r\n")
                        .await
                        .expect("capability");
                    stream
                        .write_all(format!("{tag} OK CAPABILITY completed\r\n").as_bytes())
                        .await
                        .expect("capability ok");
                } else if upper.contains(" SELECT") {
                    stream
                        .write_all(
                            b"* FLAGS (\\Seen \\Deleted)\r\n\
                              * 0 EXISTS\r\n\
                              * 0 RECENT\r\n\
                              * OK [UIDVALIDITY 1] UIDs valid\r\n\
                              * OK [UIDNEXT 1] next UID\r\n",
                        )
                        .await
                        .expect("select data");
                    stream
                        .write_all(format!("{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes())
                        .await
                        .expect("select ok");
                } else if upper.contains(" LOGOUT") {
                    stream.write_all(b"* BYE bye\r\n").await.expect("bye");
                    stream
                        .write_all(format!("{tag} OK LOGOUT completed\r\n").as_bytes())
                        .await
                        .expect("logout ok");
                    return;
                } else {
                    // UID MOVE / UID COPY / anything else: acknowledge.
                    stream
                        .write_all(format!("{tag} OK completed\r\n").as_bytes())
                        .await
                        .expect("generic ok");
                }
            }
        });
        (port, task)
    }

    async fn connect_plaintext(port: u16) -> ImapSession {
        let mut settings = crate::account::ServerSettings::imap("127.0.0.1", "ada");
        settings.port = port;
        settings.security = crate::account::Security::None;
        let tls = crate::tls::client_config().expect("tls config");
        ImapSession::connect(&settings, "secret", tls)
            .await
            .expect("connect")
    }

    #[tokio::test]
    async fn select_encodes_non_ascii_mailbox_names() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (port, server) = spawn_wire_recording_server(Arc::clone(&lines)).await;
        let mut session = connect_plaintext(port).await;
        session.select("Entwürfe").await.expect("select");
        drop(session);
        server.abort();
        let lines = lines.lock().expect("lines");
        let select = lines
            .iter()
            .find(|line| line.to_ascii_uppercase().contains(" SELECT"))
            .expect("a SELECT command was sent");
        assert!(
            select.contains("Entw&APw-rfe"),
            "SELECT must carry the modified-UTF-7 name: {select}"
        );
        assert!(
            !select.contains('ü'),
            "SELECT must not carry raw UTF-8: {select}"
        );
    }

    #[tokio::test]
    async fn move_and_copy_encode_non_ascii_target_names() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (port, server) = spawn_wire_recording_server(Arc::clone(&lines)).await;
        let mut session = connect_plaintext(port).await;
        session.select("INBOX").await.expect("select");
        session.move_messages(&[1], "Entwürfe").await.expect("move");
        session.copy_messages(&[2], "Envoyés").await.expect("copy");
        drop(session);
        server.abort();
        let lines = lines.lock().expect("lines");
        let move_cmd = lines
            .iter()
            .find(|line| line.to_ascii_uppercase().contains("UID MOVE"))
            .expect("a UID MOVE command was sent");
        assert!(
            move_cmd.contains("Entw&APw-rfe"),
            "UID MOVE must carry the modified-UTF-7 target: {move_cmd}"
        );
        let copy_cmd = lines
            .iter()
            .find(|line| line.to_ascii_uppercase().contains("UID COPY"))
            .expect("a UID COPY command was sent");
        assert!(
            copy_cmd.contains("Envoy&AOk-s"),
            "UID COPY must carry the modified-UTF-7 target: {copy_cmd}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains('ü') && !line.contains('é')),
            "no command may carry raw UTF-8 mailbox names: {lines:?}"
        );
    }
}
