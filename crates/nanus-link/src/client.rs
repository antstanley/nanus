//! The client half of the link: an interface talking to an agent.
//!
//! ## Why the handshake is read in `connect`
//!
//! A socket that accepts a connection and then says nothing is indistinguishable from a
//! hung agent. Reading the `Ready` frame before returning means a client that has a
//! [`Client`] has proof of an agent — its workspace, its model, and the version it speaks —
//! and a socket that was something else entirely has already failed.
//!
//! ## Why attaching is a request
//!
//! A connection used to *be* a conversation: connect, and you had a session. That is a
//! pleasant default and it made the lifetimes work, but it left no way to say which
//! conversation you wanted. So a client sends [`Request::New`] or [`Request::Attach`] and is
//! told what it got in a [`Frame::Attached`]; a connection may re-attach, and the session it
//! leaves keeps running without it because the *agent* holds the session, not the
//! connection. [`crate::protocol`] argues the trade in full.

use std::path::Path;

use crate::transport::{OwnedReadHalf, OwnedWriteHalf, Stream};
use tokio::io::{AsyncWriteExt as _, BufReader};

use crate::error::{LinkError, LinkResult};
use crate::protocol::{
    AgentInfo, ApprovalScope, ApprovalState, Frame, PROTOCOL_VERSION, Request, SessionInfo,
    StreamMark, encode,
};
use crate::wire::read_message;

/// What an attachment told a client: the session, and where its stream stood.
///
/// The second half is what makes catching up exact. A client reads the store only through the
/// frontier here, applies the backlog that follows, and then the live frames; a file that has
/// grown since is clipped to the frontier rather than read to its end, because what lies past it
/// is already on its way down the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    /// The session.
    pub session: SessionInfo,
    /// The stream's epoch, watermark and durable frontier at the attachment barrier.
    pub stream: StreamMark,
}

/// A connection to an agent.
pub struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    info: AgentInfo,
}

impl Client {
    /// Connects to the agent listening at `path` and reads its handshake.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Connect`] when nothing is listening, [`LinkError::Inaccessible`]
    /// when something is but may not be opened, [`LinkError::OtherUser`] when the agent at a
    /// Unix socket runs as another user, [`LinkError::Unverified`] when a Windows agent
    /// cannot prove it is this user's, [`LinkError::Closed`] when the peer hung up before its
    /// handshake, and [`LinkError::Protocol`] when the handshake is not one.
    pub async fn connect(path: &Path) -> LinkResult<Self> {
        let stream = Stream::connect(path).await?;
        Self::open(stream).await
    }

    /// Reads the handshake from an already-connected stream.
    ///
    /// Separate from [`Client::connect`] so that a test can hand it one end of a
    /// connected pair, which is a link with no filesystem and no path length to worry
    /// about.
    ///
    /// # Errors
    ///
    /// As [`Client::connect`], minus the connection itself.
    pub async fn open(stream: impl Into<Stream>) -> LinkResult<Self> {
        let (read_half, writer) = stream.into().into_split();
        let mut reader = BufReader::new(read_half);
        let Some(frame) = read_message::<Frame, _>(&mut reader).await? else {
            return Err(LinkError::Closed);
        };
        let Frame::Ready(info) = frame else {
            return Err(LinkError::protocol(format!(
                "the agent opened with {frame:?} rather than its handshake"
            )));
        };
        // Refused here, before the connection is usable, because every frame after this one
        // is read with this build's vocabulary: a version mismatch is a sentence now rather
        // than a decode error about a field halfway through a turn.
        if info.version != PROTOCOL_VERSION {
            return Err(LinkError::Version {
                agent: info.version,
                client: PROTOCOL_VERSION,
            });
        }
        Ok(Self {
            reader,
            writer,
            info,
        })
    }

    /// Returns what the agent said about itself.
    #[must_use]
    pub const fn info(&self) -> &AgentInfo {
        &self.info
    }

    /// Sends one request.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the write fails.
    pub async fn send(&mut self, request: &Request) -> LinkResult<()> {
        let mut line = encode(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// Reads the next frame, or `None` when the agent closed the connection.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the read fails and [`LinkError::Protocol`] when
    /// the line is not a frame.
    pub async fn next(&mut self) -> LinkResult<Option<Frame>> {
        read_message::<Frame, _>(&mut self.reader).await
    }

    /// Asks the agent to start a session and attach this client to it.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Agent`] when the agent refuses — a name that is already taken
    /// is the ordinary reason — and [`LinkError::Protocol`] when the reply is not an
    /// attachment.
    pub async fn start(&mut self, name: Option<String>) -> LinkResult<SessionInfo> {
        Ok(self.start_at(name).await?.session)
    }

    /// Starts a session as [`Client::start`] does, and keeps where its stream stood.
    ///
    /// # Errors
    ///
    /// As [`Client::start`].
    pub async fn start_at(&mut self, name: Option<String>) -> LinkResult<Attachment> {
        self.send(&Request::New { name }).await?;
        self.attached().await
    }

    /// Asks the agent to attach this client to an existing session.
    ///
    /// The reference is a name or an id; the agent prefers a session it is already
    /// holding to one on disk.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Agent`] when nothing answers to the reference, and
    /// [`LinkError::Protocol`] when the reply is not an attachment.
    pub async fn attach(&mut self, session: &str) -> LinkResult<SessionInfo> {
        Ok(self.attach_at(session).await?.session)
    }

    /// Attaches as [`Client::attach`] does, and keeps where the session's stream stood.
    ///
    /// The frontier is what an interface reads the store through; see [`Attachment`].
    ///
    /// # Errors
    ///
    /// As [`Client::attach`].
    pub async fn attach_at(&mut self, session: &str) -> LinkResult<Attachment> {
        self.send(&Request::Attach {
            session: session.to_owned(),
        })
        .await?;
        self.attached().await
    }

    /// Asks the agent which sessions it is holding open.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Protocol`] when the reply is not a listing and
    /// [`LinkError::Closed`] when the agent hung up instead of answering.
    pub async fn sessions(&mut self) -> LinkResult<Vec<SessionInfo>> {
        self.send(&Request::Sessions).await?;
        // Frames that are not the reply are discarded rather than reported: an attached
        // connection is pushed frames the agent decides to send — the approval state, a
        // prompt somebody else typed — and a client asking a question of its own should not
        // fail because one of them arrived first. This is the same rule `attached` follows.
        loop {
            match self.next().await? {
                Some(Frame::Sessions { held }) => return Ok(held),
                Some(Frame::Failed { message }) => return Err(LinkError::agent(message)),
                Some(other) => {
                    tracing::debug!(frame = ?other, "discarding a frame that is not the listing");
                }
                None => return Err(LinkError::Closed),
            }
        }
    }

    /// Answers an approval question.
    ///
    /// `always` records the tool for the session rather than granting the one call, which is
    /// the option an interface offers as "always allow".
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the write fails.
    pub async fn approve(&mut self, call_id: &str, allow: bool, always: bool) -> LinkResult<()> {
        self.send(&Request::Approve {
            call_id: call_id.to_owned(),
            allow,
            always,
            scope: ApprovalScope::Session,
        })
        .await
    }

    /// Allows the call a question is about, and every later call to its tool in every session
    /// the agent holds.
    ///
    /// The option an interface offers as "always allow, every session". The agent answers every
    /// attached client with [`Frame::ApprovedToolsChanged`], which is what a host records in its
    /// own configuration if the approval should outlive the agent.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the write fails.
    pub async fn approve_for_agent(&mut self, call_id: &str) -> LinkResult<()> {
        self.send(&Request::Approve {
            call_id: call_id.to_owned(),
            allow: true,
            always: true,
            scope: ApprovalScope::Agent,
        })
        .await
    }

    /// Replaces the agent's approval state.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the write fails.
    pub async fn set_approval(&mut self, state: ApprovalState) -> LinkResult<()> {
        self.send(&Request::SetApproval { state }).await
    }

    /// Reads the reply to a `New` or an `Attach`.
    ///
    /// Frames from the session this client is *leaving* are discarded rather than
    /// reported as a protocol failure. A client that attaches again on a live connection
    /// is walking away from a conversation that may still be talking, and those frames
    /// belong to the session it has just left — the reply it is waiting for is the only
    /// thing it can act on. A freshly opened connection cannot receive them at all, so
    /// the discard never happens in the ordinary path.
    async fn attached(&mut self) -> LinkResult<Attachment> {
        loop {
            match self.next().await? {
                Some(Frame::Attached { session, stream }) => {
                    return Ok(Attachment { session, stream });
                }
                // A refusal is the agent answering the question rather than a broken link,
                // so it keeps its own message instead of being reported as a protocol
                // failure.
                Some(Frame::Failed { message }) => return Err(LinkError::agent(message)),
                Some(other) => {
                    tracing::debug!(frame = ?other, "discarding a frame from the session being left");
                }
                None => return Err(LinkError::Closed),
            }
        }
    }

    /// Splits the connection into a reader and a sender.
    ///
    /// A client that both watches a session and sends to it has to do both at once — a
    /// prompt sent while frames are still arriving must not stop the frames — and a
    /// single value cannot be borrowed mutably by two futures in one `select!`. Splitting
    /// is what makes the two directions independent, which is also how they are.
    #[must_use]
    pub fn split(self) -> (ClientReader, ClientSender) {
        (
            ClientReader {
                reader: self.reader,
            },
            ClientSender {
                writer: self.writer,
            },
        )
    }

    /// Asks the agent to describe itself.
    ///
    /// # Errors
    ///
    /// Returns an error when the request cannot be sent or the reply is not the
    /// description that was asked for.
    pub async fn ask_status(&mut self) -> LinkResult<AgentInfo> {
        self.send(&Request::Status).await?;
        // As `sessions`: a pushed frame is not a reason to fail a question this client asked.
        loop {
            match self.next().await? {
                Some(Frame::Status(info)) => return Ok(info),
                Some(Frame::Failed { message }) => return Err(LinkError::agent(message)),
                Some(other) => {
                    tracing::debug!(frame = ?other, "discarding a frame that is not the status");
                }
                None => return Err(LinkError::Closed),
            }
        }
    }

    /// Asks the agent to stop serving.
    ///
    /// Unix returns after sending. Windows keeps the pipe open until `Bye` or EOF, with a
    /// five-second deadline, because closing a pipe client can discard an unread request.
    /// EOF is accepted because the agent can stop before its acknowledgement is flushed.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the request cannot be sent. On Windows, also returns
    /// an error if the server neither acknowledges nor closes within five seconds, or sends
    /// a different reply: keeping the pipe open prevents an unread request being discarded.
    pub async fn request_shutdown(&mut self) -> LinkResult<()> {
        self.send(&Request::Shutdown).await?;
        #[cfg(windows)]
        wait_for_shutdown(self.next()).await?;
        Ok(())
    }
}

/// Retains the Windows pipe until the server consumes its shutdown request.
#[cfg(windows)]
async fn wait_for_shutdown(
    receive: impl Future<Output = LinkResult<Option<Frame>>>,
) -> LinkResult<()> {
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the agent did not acknowledge shutdown within 5s",
            )
        })??;
    match reply {
        Some(Frame::Bye) | None => Ok(()),
        Some(other) => Err(LinkError::protocol(format!(
            "the agent answered shutdown with {other:?}"
        ))),
    }
}

/// The reading half of a connection.
pub struct ClientReader {
    reader: BufReader<OwnedReadHalf>,
}

impl ClientReader {
    /// Reads the next frame, or `None` when the agent closed the connection.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the read fails and [`LinkError::Protocol`] when
    /// the line is not a frame.
    pub async fn next(&mut self) -> LinkResult<Option<Frame>> {
        read_message::<Frame, _>(&mut self.reader).await
    }
}

/// The writing half of a connection.
pub struct ClientSender {
    writer: OwnedWriteHalf,
}

impl ClientSender {
    /// Sends one request.
    ///
    /// # Errors
    ///
    /// Returns [`LinkError::Io`] when the write fails.
    pub async fn send(&mut self, request: &Request) -> LinkResult<()> {
        let mut line = encode(request)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }
}

impl core::fmt::Debug for Client {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Client")
            .field("workspace", &self.info.workspace)
            .field("model", &self.info.model)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use tokio::net::UnixStream;

    use super::*;

    fn pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().unwrap_or_else(|error| panic!("a socket pair: {error}"))
    }

    #[tokio::test]
    async fn a_handshake_that_is_not_a_handshake_is_refused() {
        let (agent, client) = pair();
        let mut agent = agent;
        let written = {
            let mut line = encode(&Frame::Bye).unwrap_or_else(|error| panic!("{error}"));
            line.push('\n');
            agent.write_all(line.as_bytes()).await
        };
        assert!(written.is_ok(), "the peer writes");
        drop(agent);

        let opened = Client::open(client).await;
        assert!(matches!(opened, Err(LinkError::Protocol(_))), "{opened:?}");
    }

    #[tokio::test]
    async fn a_split_connection_reads_and_writes_independently() {
        // What the split is for: a client watching a session can send while frames are
        // still arriving, which a single borrow of one value cannot express.
        let (agent, client) = pair();
        let mut agent = agent;
        let mut line = encode(&Frame::Ready(AgentInfo {
            workspace: "/work".to_owned(),
            model: "scripted".to_owned(),
            models: Vec::new(),
            effort: None,
            model_efforts: Vec::new(),
            model_inputs: Vec::new(),
            provider: String::new(),
            plan: String::new(),
            providers: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            tools: 0,
            version: PROTOCOL_VERSION,
        }))
        .unwrap_or_else(|error| panic!("{error}"));
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(opened.is_ok(), "{opened:?}");
        let Ok(client) = opened else { return };
        let (mut reader, mut sender) = client.split();

        let sent = sender
            .send(&Request::Prompt {
                text: "hello".to_owned(),
            })
            .await;
        assert!(sent.is_ok(), "{sent:?}");
        // The peer reads the request it was sent and answers.
        let mut echoed = String::new();
        let read = {
            use tokio::io::AsyncBufReadExt as _;
            let mut buffered = BufReader::new(&mut agent);
            buffered.read_line(&mut echoed).await
        };
        assert!(read.is_ok(), "the peer reads");
        assert!(echoed.contains("hello"), "{echoed}");
        // And the reader is still usable, which is the point. The peer is closed first,
        // so the next read is the end of the stream rather than a wait for a frame that
        // is never coming.
        drop(agent);
        assert_eq!(reader.next().await.ok().flatten(), None);
    }

    #[tokio::test]
    async fn a_frame_from_the_session_being_left_is_discarded() {
        // A client that attaches again on a live connection is walking away from a
        // conversation that may still be talking. Those frames are not a protocol error,
        // and the reply the client is waiting for is the only thing it can act on.
        let (agent, client) = pair();
        let mut agent = agent;
        let mut script = String::new();
        for frame in [
            Frame::Ready(AgentInfo {
                workspace: "/work".to_owned(),
                model: "scripted".to_owned(),
                models: Vec::new(),
                effort: None,
                model_efforts: Vec::new(),
                model_inputs: Vec::new(),
                provider: String::new(),
                plan: String::new(),
                providers: Vec::new(),
                allow_custom_models: false,
                configured_models: None,
                tools: 0,
                version: PROTOCOL_VERSION,
            }),
            Frame::Text {
                delta: "from the session being left".to_owned(),
            },
            Frame::Attached {
                session: SessionInfo {
                    session: "01a09558".to_owned(),
                    name: None,
                    title: None,
                    events: 0,
                    busy: false,
                    viewers: 1,
                },
                stream: StreamMark {
                    stream_epoch: "e1".to_owned(),
                    stream_watermark: 0,
                    frontier: crate::protocol::FrontierInfo {
                        session_id: "01a09558".to_owned(),
                        event_count: 0,
                        prefix_blake3: "00".repeat(32),
                        projection_revision: 0,
                    },
                    compaction_boundary: None,
                },
            },
        ] {
            let mut line = encode(&frame).unwrap_or_else(|error| panic!("{error}"));
            line.push('\n');
            script.push_str(&line);
        }
        let written = agent.write_all(script.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(opened.is_ok(), "{opened:?}");
        let Ok(mut client) = opened else { return };
        let attached = client.start(None).await;
        assert_eq!(
            attached.ok().map(|info| info.session),
            Some("01a09558".to_owned())
        );
    }

    #[tokio::test]
    async fn a_refused_attachment_keeps_the_agents_message() {
        // The agent answering "no" is not a broken link, and a caller has to be able to
        // tell the two apart: one is a name somebody else has, the other is a bug.
        let (agent, client) = pair();
        let mut agent = agent;
        let mut script = String::new();
        for frame in [
            Frame::Ready(AgentInfo {
                workspace: "/work".to_owned(),
                model: "scripted".to_owned(),
                models: Vec::new(),
                effort: None,
                model_efforts: Vec::new(),
                model_inputs: Vec::new(),
                provider: String::new(),
                plan: String::new(),
                providers: Vec::new(),
                allow_custom_models: false,
                configured_models: None,
                tools: 0,
                version: PROTOCOL_VERSION,
            }),
            Frame::Failed {
                message: "the name \"taken\" already belongs to session 01a0".to_owned(),
            },
        ] {
            let mut line = encode(&frame).unwrap_or_else(|error| panic!("{error}"));
            line.push('\n');
            script.push_str(&line);
        }
        let written = agent.write_all(script.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(opened.is_ok(), "{opened:?}");
        let Ok(mut client) = opened else { return };
        let attached = client.start(Some("taken".to_owned())).await;
        match attached {
            Err(LinkError::Agent(message)) => assert!(message.contains("taken"), "{message}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_peer_that_hangs_up_before_its_handshake_is_a_closed_error() {
        let (agent, client) = pair();
        drop(agent);
        let opened = Client::open(client).await;
        assert!(matches!(opened, Err(LinkError::Closed)), "{opened:?}");
    }

    /// A handshake from another version is refused with a sentence naming both.
    ///
    /// This is the failure the version field exists to turn from a decode error mid-turn
    /// into a diagnosis. The two halves ship together, but a stale interface binary beside a
    /// rebuilt core is exactly the case a person cannot see from the outside.
    #[tokio::test]
    async fn a_handshake_from_another_version_is_refused_by_name() {
        let (agent, client) = pair();
        let mut agent = agent;
        let mut line = encode(&Frame::Ready(AgentInfo {
            workspace: "/work".to_owned(),
            model: "scripted".to_owned(),
            models: Vec::new(),
            effort: None,
            model_efforts: Vec::new(),
            model_inputs: Vec::new(),
            provider: String::new(),
            plan: String::new(),
            providers: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            tools: 0,
            version: PROTOCOL_VERSION.saturating_add(1),
        }))
        .unwrap_or_else(|error| panic!("{error}"));
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        match opened {
            Err(LinkError::Version { agent, client }) => {
                assert_eq!(agent, PROTOCOL_VERSION.saturating_add(1));
                assert_eq!(client, PROTOCOL_VERSION);
            }
            other => panic!("expected a version refusal, got {other:?}"),
        }
    }

    /// A version-13 client against a version-12 agent is refused at the handshake, by name: an
    /// agent at 12 would read an agent-wide approval as a session's, granting less than the person
    /// chose without saying so, so the mismatch must end the connection before any request is sent.
    #[tokio::test]
    async fn a_v13_client_is_refused_by_an_agent_at_12() {
        let (agent, client) = pair();
        let mut agent = agent;
        let mut line = encode(&Frame::Ready(AgentInfo {
            workspace: "/work".to_owned(),
            model: "scripted".to_owned(),
            models: Vec::new(),
            effort: None,
            model_efforts: Vec::new(),
            model_inputs: Vec::new(),
            provider: String::new(),
            plan: String::new(),
            providers: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            tools: 0,
            version: PROTOCOL_VERSION.saturating_sub(1),
        }))
        .unwrap_or_else(|error| panic!("{error}"));
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        match Client::open(client).await {
            Err(LinkError::Version { agent, client }) => {
                assert_eq!(agent, 12, "the agent names its own version");
                assert_eq!(client, PROTOCOL_VERSION);
                assert_eq!(client, 13);
            }
            other => panic!("expected a version refusal, got {other:?}"),
        }
    }

    /// And a build too old to send a version is refused too, rather than assumed to speak
    /// this one: silence is not agreement.
    #[tokio::test]
    async fn an_unversioned_handshake_is_refused() {
        let (agent, client) = pair();
        let mut agent = agent;
        // No `version` field, as a build that predates it writes.
        let mut line =
            String::from(r#"{"frame":"ready","workspace":"/work","model":"m","tools":0}"#);
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(
            matches!(opened, Err(LinkError::Version { agent: 0, .. })),
            "an unversioned handshake is version zero: {opened:?}"
        );
    }

    /// An agent one version behind — the attachment semantics before the durable frontier — is
    /// refused at its handshake, and nothing has been asked of it by then.
    ///
    /// The old peer's attachment means "read the whole stored file, then apply the backlog",
    /// which against a session that checkpoints mid-turn draws the checkpointed part twice. So
    /// the refusal has to come before the first request rather than as a decode error later:
    /// the peer is read to its end after the refusal, and the client wrote nothing to it.
    #[tokio::test]
    async fn an_agent_from_before_the_durable_frontier_is_refused_before_any_request() {
        use tokio::io::AsyncReadExt as _;

        let (agent, client) = pair();
        let mut agent = agent;
        let mut line = encode(&Frame::Ready(AgentInfo {
            workspace: "/work".to_owned(),
            model: "scripted".to_owned(),
            models: Vec::new(),
            effort: None,
            model_efforts: Vec::new(),
            model_inputs: Vec::new(),
            provider: String::new(),
            plan: String::new(),
            providers: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            tools: 0,
            version: 9,
        }))
        .unwrap_or_else(|error| panic!("{error}"));
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(
            matches!(opened, Err(LinkError::Version { agent: 9, client }) if client == PROTOCOL_VERSION),
            "{opened:?}"
        );
        // The client is gone, and it sent nothing: no `new`, no `attach`, no prompt.
        drop(opened);
        let mut received = Vec::new();
        let read = agent.read_to_end(&mut received).await;
        assert!(read.is_ok(), "{read:?}");
        assert!(
            received.is_empty(),
            "nothing was asked of an agent the client refused: {:?}",
            String::from_utf8_lossy(&received)
        );
        assert_ne!(
            PROTOCOL_VERSION, 9,
            "the attachment change moved the version"
        );
    }

    #[tokio::test]
    async fn a_handshake_is_kept_as_the_agents_description() {
        let (agent, client) = pair();
        let info = AgentInfo {
            workspace: "/work".to_owned(),
            model: "deepseek-flash".to_owned(),
            models: vec!["deepseek-flash".to_owned(), "deepseek-v4-pro".to_owned()],
            effort: Some(crate::protocol::EffortState::Medium),
            model_efforts: Vec::new(),
            model_inputs: Vec::new(),
            provider: String::new(),
            plan: String::new(),
            providers: Vec::new(),
            allow_custom_models: false,
            configured_models: None,
            tools: 7,
            version: PROTOCOL_VERSION,
        };
        let expected = info.clone();
        let mut agent = agent;
        let mut line = encode(&Frame::Ready(info)).unwrap_or_else(|error| panic!("{error}"));
        line.push('\n');
        let written = agent.write_all(line.as_bytes()).await;
        assert!(written.is_ok(), "the peer writes");

        let opened = Client::open(client).await;
        assert!(opened.is_ok(), "{opened:?}");
        let Ok(client) = opened else { return };
        assert_eq!(client.info(), &expected);
    }
}

#[cfg(windows)]
#[cfg(test)]
mod pipe_shutdown_tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_accepts_bye_or_a_peer_that_has_already_closed() {
        for reply in [Some(Frame::Bye), None] {
            assert!(
                wait_for_shutdown(std::future::ready(Ok(reply)))
                    .await
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    async fn shutdown_refuses_a_wrong_reply_or_a_peer_that_never_answers() {
        let wrong = std::future::ready(Ok(Some(Frame::Text {
            delta: String::from("not an acknowledgement"),
        })));
        assert!(matches!(
            wait_for_shutdown(wrong).await,
            Err(LinkError::Protocol(_))
        ));
        let error = wait_for_shutdown(std::future::pending()).await.unwrap_err();
        assert!(
            matches!(error, LinkError::Io(source) if source.kind() == std::io::ErrorKind::TimedOut)
        );
    }
}
