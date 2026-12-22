use std::ops::ControlFlow;
use std::pin::Pin;

use axum::extract::ws::{CloseFrame, Message as RawMessage, Utf8Bytes, close_code};
use bytes::{BufMut as _, BytesMut};
use futures_util::sink::{Sink, SinkExt as _};
use futures_util::stream::{Stream, TryStreamExt as _};
use tokio::sync::mpsc;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use super::heartbeat_timer::HeartbeatTimer;
use super::message::{self, IncomingMessage, OutgoingMessage, OutgoingMessageData};

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(60);
const MESSAGE_QUEUE_SIZE: usize = 16;

pub(in crate::ws) trait Socket:
    Stream<Item = Result<RawMessage, <Self as Socket>::Error>>
    + Sink<RawMessage, Error = <Self as Socket>::Error>
    + Unpin
{
    type Error;
}

impl<S: ?Sized, E> Socket for S
where
    S: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error = E> + Unpin,
{
    type Error = E;
}

pub(in crate::ws) struct Connection<S> {
    /// The underlying socket.
    socket: S,

    /// A scratch buffer for encoding outgoing messages.
    encode_buffer: BytesMut,

    /// A keepalive timer.
    heartbeat_timer: Pin<Box<HeartbeatTimer>>,

    /// Queue of received messages.
    incoming_messages: mpsc::Sender<IncomingMessage>,

    /// Queue of messages to be sent.
    outgoing_messages: mpsc::Receiver<OutgoingMessage>,
}

pub(in crate::ws) struct ConnectionHandle {
    /// Queue of received messages.
    incoming_messages: mpsc::Receiver<IncomingMessage>,

    /// Queue of messages to be sent.
    outgoing_messages: mpsc::Sender<OutgoingMessage>,
}

struct RemoteClosed {
    close_frame: Option<CloseFrame>,
}

impl<S> Connection<S> {
    pub fn new(socket: S) -> (Self, ConnectionHandle) {
        let (incoming_messages_tx, incoming_messages_rx) = mpsc::channel(MESSAGE_QUEUE_SIZE);
        let (outgoing_messages_tx, outgoing_messages_rx) = mpsc::channel(MESSAGE_QUEUE_SIZE);

        let conn = Self {
            socket,
            encode_buffer: BytesMut::new(),
            heartbeat_timer: Box::pin(HeartbeatTimer::new(HEARTBEAT_TIMEOUT)),
            incoming_messages: incoming_messages_tx,
            outgoing_messages: outgoing_messages_rx,
        };

        let conn_handle = ConnectionHandle {
            incoming_messages: incoming_messages_rx,
            outgoing_messages: outgoing_messages_tx,
        };

        (conn, conn_handle)
    }

    pub async fn close(mut self, close_frame: Option<CloseFrame>)
    where
        S: Socket,
    {
        let close_message = RawMessage::Close(close_frame);
        _ = self.socket.send(close_message).await;
    }

    pub async fn poll(
        &mut self,
        cancellation_token: &CancellationToken,
    ) -> Result<ControlFlow<()>, <S as Socket>::Error>
    where
        S: Socket,
    {
        loop {
            select! {
                biased;

                () = cancellation_token.cancelled() => {
                    let close_message = RawMessage::Close(Some(CloseFrame {
                        code: close_code::AWAY,
                        reason: "shutting down".into(),
                    }));
                    _ = self.socket.send(close_message).await;
                    break Ok(ControlFlow::Break(()));
                },

                () = self.heartbeat_timer.as_mut().wait() => {
                    let close_message = RawMessage::Close(Some(CloseFrame {
                        code: close_code::POLICY,
                        reason: "heartbeat timeout".into(),
                    }));
                    _ = self.socket.send(close_message).await;
                    break Ok(ControlFlow::Break(()));
                },

                Some(message) = self.outgoing_messages.recv() =>
                    self.send_message(message).await?,

                maybe_message = self.socket.try_next() => {
                    if let Some(message) = maybe_message? {
                        if let ControlFlow::Break(RemoteClosed { close_frame }) =
                            self.handle_incoming_message(message).await?
                        {
                            info!(?close_frame, "client closed the connection");
                            break Ok(ControlFlow::Break(()));
                        }
                    } else {
                        break Ok(ControlFlow::Break(()));
                    }
                },
            }
        }
    }

    async fn handle_incoming_message(
        &mut self,
        message: RawMessage,
    ) -> Result<ControlFlow<RemoteClosed>, <S as Socket>::Error>
    where
        S: Socket,
    {
        let Self {
            ref mut heartbeat_timer,
            ref mut incoming_messages,
            ..
        } = *self;

        heartbeat_timer.as_mut().reset();

        let payload: &[u8] = match message {
            RawMessage::Text(ref payload) => payload.as_ref(),
            RawMessage::Binary(ref payload) => payload.as_ref(),
            RawMessage::Ping(payload) => {
                info!(payload.size = payload.len(), "PING");
                return Ok(ControlFlow::Continue(()));
            },
            RawMessage::Pong(payload) => {
                info!(payload.size = payload.len(), "PONG");
                return Ok(ControlFlow::Continue(()));
            },
            RawMessage::Close(close_frame) => {
                return Ok(ControlFlow::Break(RemoteClosed { close_frame }));
            },
        };

        match IncomingMessage::from_raw(payload) {
            Ok(message) => {
                _ = incoming_messages.send(message).await;
                Ok(ControlFlow::Continue(()))
            },
            Err(message::DecodeError::MissingId(error)) => {
                let message =
                    OutgoingMessage::new(OutgoingMessageData::Error { message: error.to_string() });
                self.send_message(message).await?;
                Ok(ControlFlow::Continue(()))
            },
            Err(message::DecodeError::InvalidPayload(error)) => {
                let error_message = error.to_string();
                let message =
                    OutgoingMessage::with_id(error.decoded_id, OutgoingMessageData::Error {
                        message: error_message,
                    });
                self.send_message(message).await?;
                Ok(ControlFlow::Continue(()))
            },
        }
    }

    async fn send_message(&mut self, message: OutgoingMessage) -> Result<(), <S as Socket>::Error>
    where
        S: Socket,
    {
        let Self { ref mut socket, ref mut encode_buffer, .. } = *self;
        let (encoded_message, encoded_message_size) =
            encode_outgoing_message(message, encode_buffer);
        socket.send(encoded_message).await?;
        if !encode_buffer.try_reclaim(encoded_message_size) {
            debug!("failed to reclaim encode buffer memory");
        }
        Ok(())
    }
}

impl ConnectionHandle {
    pub async fn send_message(&self, message: OutgoingMessage) {
        _ = self.outgoing_messages.send(message).await;
    }

    pub async fn recv_message(&mut self) -> Option<IncomingMessage> {
        self.incoming_messages.recv().await
    }
}

fn encode_outgoing_message(message: OutgoingMessage, buf: &mut BytesMut) -> (RawMessage, usize) {
    if let Err(error) = message.to_raw(buf.writer()) {
        panic!("failed to encode outgoing message ({message:?}): {error}")
    }

    let payload: Utf8Bytes = buf.split().freeze().try_into().expect("JSON is UTF8");
    let payload_size = payload.len();

    (RawMessage::text(payload), payload_size)
}
