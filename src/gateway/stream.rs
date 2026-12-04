//! The ordered event stream behind [`Gateway::frames`](super::Gateway::frames).
//!
//! One channel carries every inbound frame and every status change, in the
//! order the supervisor saw them. The sending side never waits on the
//! consumer: a bounded channel that is full drops the event, counts it, and
//! reports the count as [`GatewayEvent::Lagged`] as soon as there is room.

use std::time::Duration;

use tokio::sync::mpsc::{self, error::TrySendError};

/// One event on the [`Gateway::frames`](super::Gateway::frames) stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayEvent {
    /// An inbound frame, as received (decompressed when it arrived as a
    /// binary frame). `s` is Discord's sequence number, not the library's.
    Frame {
        op: u8,
        s: Option<u64>,
        t: Option<String>,
        raw: String,
    },
    /// The connection status changed. Not repeated for an unchanged status,
    /// except right after a [`GatewayEvent::Lagged`] that counts it.
    Status {
        status: GatewayStatus,
        detail: Option<String>,
    },
    /// `dropped` events did not fit a bounded channel. Only sent on a
    /// [`FrameBuffer::Bounded`] stream. When a status change was among them,
    /// the latest one is sent again right after this.
    Lagged { dropped: u64 },
    /// A connection ended, or a reconnect attempt failed to open one. Sent
    /// before the wait for the next attempt, and before
    /// [`GatewayStatus::Stopped`] when the supervisor stops. Holds no URL and
    /// no token, so it can be logged as is.
    Disconnected {
        kind: DisconnectKind,
        /// The close frame's code; `None` for every other kind.
        code: Option<u16>,
        /// The close frame's reason, or the error of a failed socket or
        /// connect attempt; empty otherwise.
        reason: String,
    },
    /// The connection closed with 4002 (decode error) within 1.5 s of a
    /// guild subscription, the last frame of the caller's written on it, and
    /// the gateway dropped that subscription, so that no later session sends
    /// it again. A 4002 names no frame, so this is the likeliest cause, not a
    /// certain one. Sent
    /// right after that connection's [`GatewayEvent::Disconnected`]; send
    /// the subscription again to keep it after all.
    SubscriptionDropped {
        guild_id: u64,
        /// 37 for [`Gateway::subscribe_guild`](super::Gateway::subscribe_guild),
        /// 14 for [`Gateway::request_lazy_guild`](super::Gateway::request_lazy_guild).
        op: u8,
    },
}

/// Why a connection ended, as [`GatewayEvent::Disconnected`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectKind {
    /// Discord, or something on the way, sent a close frame.
    CloseFrame,
    /// The socket failed (a reset, a TLS or protocol error) without a close
    /// frame, or its `zlib-stream` could not be inflated. Browser and Node
    /// clients report this and [`Self::StreamEnded`] as close code 1006.
    StreamError,
    /// The socket ended without a close frame.
    StreamEnded,
    /// Discord asked for a reconnect (op 7).
    ReconnectRequest,
    /// Discord invalidated the session (op 9). The next connect RESUMEs when
    /// `resumable` and a session is held, and IDENTIFYs otherwise.
    InvalidSession { resumable: bool },
    /// A heartbeat was still unacknowledged when the next one was due.
    Zombie,
    /// No frame arrived for two heartbeat intervals.
    ReadTimeout,
    /// A reconnect attempt failed: no credential, the connect timeout, or a
    /// refused connection or handshake. No connection was open.
    ConnectFailed,
    /// [`Gateway::disconnect`](super::Gateway::disconnect), another
    /// [`Gateway::connect`](super::Gateway::connect), or dropping the
    /// gateway closed the connection.
    Shutdown,
}

/// The connection status reported on the event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayStatus {
    /// A socket is being opened, or is open and has not yet reached READY or
    /// RESUMED. On a reconnect, the status event's `detail` is why the last
    /// connection ended, the [`ReconnectCause`](super::ReconnectCause) as its
    /// `Debug` prints it: `Resume` (the next connect RESUMEs if a session is
    /// held), `Identify` (it IDENTIFYs) or `Failure` (it retries, and
    /// RESUMEs if a session is held). After a close frame, that is the close
    /// policy's verdict. `None` on the first connect.
    Connecting,
    /// READY or RESUMED arrived on the current connection.
    Live,
    /// Discord rejected the token (close 4004). Not terminal by itself: the
    /// close policy decides whether [`GatewayStatus::Connecting`] or
    /// [`GatewayStatus::Stopped`] follows.
    AuthFailed,
    /// The supervisor has exited. Always the last event; the channel closes
    /// after it.
    Stopped,
}

/// How [`Gateway::frames`](super::Gateway::frames) buffers events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBuffer {
    /// Never drops an event. Memory grows while the consumer falls behind.
    Unbounded,
    /// Holds at most this many events (minimum 1). Events beyond it are
    /// dropped, and counted in a [`GatewayEvent::Lagged`].
    Bounded(usize),
}

/// The receiving end of [`Gateway::frames`](super::Gateway::frames).
#[derive(Debug)]
pub struct GatewayEvents {
    rx: Receiver,
}

#[derive(Debug)]
enum Receiver {
    Bounded(mpsc::Receiver<GatewayEvent>),
    Unbounded(mpsc::UnboundedReceiver<GatewayEvent>),
}

impl GatewayEvents {
    /// The next event, or `None` once the supervisor has stopped and every
    /// event before that has been received.
    pub async fn recv(&mut self) -> Option<GatewayEvent> {
        match &mut self.rx {
            Receiver::Bounded(rx) => rx.recv().await,
            Receiver::Unbounded(rx) => rx.recv().await,
        }
    }

    /// The next event if one is ready.
    pub fn try_recv(&mut self) -> Result<GatewayEvent, mpsc::error::TryRecvError> {
        match &mut self.rx {
            Receiver::Bounded(rx) => rx.try_recv(),
            Receiver::Unbounded(rx) => rx.try_recv(),
        }
    }
}

/// How long the final `Stopped` may wait for room in a full bounded channel.
const STOPPED_GRACE: Duration = Duration::from_secs(1);

/// The sending end, owned by the supervisor through a shared slot.
#[derive(Debug)]
pub(crate) struct EventSink {
    tx: Sender,
    dropped: u64,
    /// The latest status event that did not fit. An unchanged status is not
    /// reported again, so it is resent after the next `Lagged`.
    dropped_status: Option<GatewayEvent>,
    /// A dropped status whose `Lagged` went out without it. It goes before
    /// anything else, or every later `Lagged` would take its place.
    owed_status: Option<GatewayEvent>,
    last_status: Option<GatewayStatus>,
}

#[derive(Debug)]
enum Sender {
    Bounded(mpsc::Sender<GatewayEvent>),
    Unbounded(mpsc::UnboundedSender<GatewayEvent>),
}

impl EventSink {
    pub(crate) fn channel(buffer: FrameBuffer) -> (Self, GatewayEvents) {
        let (tx, rx) = match buffer {
            FrameBuffer::Unbounded => {
                let (tx, rx) = mpsc::unbounded_channel();
                (Sender::Unbounded(tx), Receiver::Unbounded(rx))
            }
            FrameBuffer::Bounded(capacity) => {
                let (tx, rx) = mpsc::channel(capacity.max(1));
                (Sender::Bounded(tx), Receiver::Bounded(rx))
            }
        };
        (
            Self {
                tx,
                dropped: 0,
                dropped_status: None,
                owed_status: None,
                last_status: None,
            },
            GatewayEvents { rx },
        )
    }

    /// Deliver `event` without waiting. On a full bounded channel the event
    /// is dropped and counted.
    pub(crate) fn emit(&mut self, event: GatewayEvent) {
        match &self.tx {
            Sender::Unbounded(tx) => {
                let _ = tx.send(event);
            }
            Sender::Bounded(tx) => {
                if let Some(status) = self.owed_status.take() {
                    match tx.try_send(status) {
                        Ok(()) => {}
                        Err(TrySendError::Full(status)) => self.owed_status = Some(status),
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
                if self.dropped > 0 && self.owed_status.is_none() {
                    match tx.try_send(GatewayEvent::Lagged {
                        dropped: self.dropped,
                    }) {
                        Ok(()) => {
                            self.dropped = 0;
                            if let Some(status) = self.dropped_status.take() {
                                if let Err(TrySendError::Full(status)) = tx.try_send(status) {
                                    self.owed_status = Some(status);
                                }
                            }
                        }
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
                // Nothing overtakes a lag report or the status it owes.
                let event = if self.dropped > 0 || self.owed_status.is_some() {
                    event
                } else {
                    match tx.try_send(event) {
                        Err(TrySendError::Full(event)) => event,
                        Ok(()) | Err(TrySendError::Closed(_)) => return,
                    }
                };
                self.dropped += 1;
                if let GatewayEvent::Status { .. } = event {
                    self.dropped_status = Some(event);
                }
            }
        }
    }

    /// Report `status` unless it is the status last reported.
    pub(crate) fn status(&mut self, status: GatewayStatus, detail: Option<String>) {
        if self.last_status == Some(status) {
            return;
        }
        self.last_status = Some(status);
        self.emit(GatewayEvent::Status { status, detail });
    }

    /// Report [`GatewayStatus::Stopped`] and close the channel. A full bounded
    /// channel gets a short grace period, so the terminal event is not lost
    /// to a consumer that is merely slow.
    pub(crate) async fn finish(mut self, detail: Option<String>) {
        let stopped = GatewayEvent::Status {
            status: GatewayStatus::Stopped,
            detail,
        };
        match &self.tx {
            Sender::Unbounded(tx) => {
                let _ = tx.send(stopped);
            }
            Sender::Bounded(tx) => {
                let tx = tx.clone();
                let send = async {
                    if self.dropped > 0
                        && tx
                            .send(GatewayEvent::Lagged {
                                dropped: self.dropped,
                            })
                            .await
                            .is_ok()
                    {
                        self.dropped = 0;
                    }
                    let _ = tx.send(stopped).await;
                };
                let _ = tokio::time::timeout(STOPPED_GRACE, send).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u64) -> GatewayEvent {
        GatewayEvent::Frame {
            op: 0,
            s: Some(n),
            t: Some("X".to_string()),
            raw: n.to_string(),
        }
    }

    fn drain(events: &mut GatewayEvents) -> Vec<GatewayEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    #[test]
    fn unbounded_keeps_everything_in_order() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Unbounded);
        for n in 0..1000 {
            sink.emit(frame(n));
        }
        let got = drain(&mut events);
        assert_eq!(got.len(), 1000);
        assert_eq!(got[999], frame(999));
    }

    #[test]
    fn bounded_counts_what_it_drops_and_reports_it_when_room_returns() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(2));
        for n in 0..5 {
            sink.emit(frame(n));
        }
        assert_eq!(drain(&mut events), [frame(0), frame(1)]);
        sink.emit(frame(5));
        assert_eq!(
            drain(&mut events),
            [GatewayEvent::Lagged { dropped: 3 }, frame(5)]
        );
    }

    #[test]
    fn lagged_that_does_not_fit_keeps_counting() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(1));
        sink.emit(frame(0));
        sink.emit(frame(1));
        sink.emit(frame(2));
        assert_eq!(drain(&mut events), [frame(0)]);
        sink.emit(frame(3));
        // Lagged took the only slot, so frame 3 is dropped and counted.
        assert_eq!(drain(&mut events), [GatewayEvent::Lagged { dropped: 2 }]);
        sink.emit(frame(4));
        assert_eq!(drain(&mut events), [GatewayEvent::Lagged { dropped: 1 }]);
    }

    #[test]
    fn status_is_reported_only_on_change() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Unbounded);
        sink.status(GatewayStatus::Connecting, None);
        sink.status(GatewayStatus::Connecting, None);
        sink.status(GatewayStatus::Live, None);
        sink.status(GatewayStatus::Connecting, None);
        let statuses: Vec<_> = drain(&mut events)
            .into_iter()
            .map(|e| match e {
                GatewayEvent::Status { status, .. } => status,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            statuses,
            [
                GatewayStatus::Connecting,
                GatewayStatus::Live,
                GatewayStatus::Connecting
            ]
        );
    }

    #[test]
    fn a_dropped_status_follows_the_lag_report() {
        let status = |status| GatewayEvent::Status {
            status,
            detail: None,
        };
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(2));
        sink.status(GatewayStatus::Connecting, None);
        sink.emit(frame(0));
        sink.status(GatewayStatus::Live, None);
        assert_eq!(
            drain(&mut events),
            [status(GatewayStatus::Connecting), frame(0)]
        );
        sink.emit(frame(1));
        assert_eq!(
            drain(&mut events),
            [
                GatewayEvent::Lagged { dropped: 1 },
                status(GatewayStatus::Live)
            ],
            "Live is never reported again, so the consumer must get it here"
        );
        sink.emit(frame(2));
        assert_eq!(
            drain(&mut events),
            [GatewayEvent::Lagged { dropped: 1 }, frame(2)]
        );
    }

    #[test]
    fn a_status_that_missed_its_lag_report_goes_out_next() {
        let live = GatewayEvent::Status {
            status: GatewayStatus::Live,
            detail: None,
        };
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(1));
        sink.emit(frame(0));
        sink.emit(live.clone());
        let mut got = Vec::new();
        // The consumer drains the channel before every frame.
        for n in 1..4 {
            got.extend(drain(&mut events));
            sink.emit(frame(n));
        }
        got.extend(drain(&mut events));
        assert_eq!(
            got,
            [
                frame(0),
                GatewayEvent::Lagged { dropped: 1 },
                live,
                GatewayEvent::Lagged { dropped: 2 }
            ],
            "each new Lagged used to take the only slot, so Live never arrived"
        );
    }

    #[tokio::test]
    async fn finish_sends_stopped_last_and_closes_the_channel() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(4));
        sink.emit(frame(0));
        sink.finish(Some("shutdown".to_string())).await;
        assert_eq!(events.recv().await, Some(frame(0)));
        assert_eq!(
            events.recv().await,
            Some(GatewayEvent::Status {
                status: GatewayStatus::Stopped,
                detail: Some("shutdown".to_string())
            })
        );
        assert_eq!(events.recv().await, None);
    }

    #[tokio::test]
    async fn finish_waits_briefly_for_room() {
        let (mut sink, mut events) = EventSink::channel(FrameBuffer::Bounded(1));
        sink.emit(frame(0));
        sink.emit(frame(1));
        let finish = tokio::spawn(sink.finish(None));
        assert_eq!(events.recv().await, Some(frame(0)));
        assert_eq!(
            events.recv().await,
            Some(GatewayEvent::Lagged { dropped: 1 })
        );
        assert_eq!(
            events.recv().await,
            Some(GatewayEvent::Status {
                status: GatewayStatus::Stopped,
                detail: None
            })
        );
        assert_eq!(events.recv().await, None);
        finish.await.unwrap();
    }
}
