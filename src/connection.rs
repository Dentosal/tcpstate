use core::time::Duration;

use crate::event::{Events, WaitUntil};
use crate::options::*;
use crate::rx::*;
use crate::state::{ChannelState, ConnectionState};
use crate::timers::*;
use crate::tx::*;
use crate::UserData;
use crate::*;

pub struct Connection<U: UserData> {
    pub(crate) remote: U::Addr,
    connection_state: ConnectionState,
    dup_ack_count: u8,
    congestation_window: u16,
    pub(crate) tx: TxBuffer,
    pub(crate) rx: RxBuffer,
    pub(crate) timings: Timings,
    /// Duration the retransmit timer was last armed with
    pub(crate) re_tx_timeout: Duration,
    /// Time spent retransmitting (or probing) without the peer making progress
    pub(crate) re_tx_elapsed: Duration,
    /// Segment being timed for an RTT sample: (seqn after it, send time).
    /// Cleared when anything is retransmitted (Karn's algorithm).
    pub(crate) rtt_probe: Option<(SeqN, U::Time)>,
    /// Window last advertised by the peer, for duplicate ACK detection
    peer_window: u16,
    pub(crate) timers: Timers<U::Time>,
    events: Events<WaitUntil>,
    pub(crate) options: SocketOptions,
    pub(crate) user_data: U,
}

impl<U: UserData> Connection<U> {
    pub fn user_data(&self) -> &U {
        &self.user_data
    }

    pub fn user_data_mut(&mut self) -> &mut U {
        &mut self.user_data
    }

    pub fn options(&self) -> &SocketOptions {
        &self.options
    }

    pub fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.options
    }

    /// New socket in initial state
    pub fn new(remote: U::Addr, user_data: U) -> Self {
        Self {
            remote,
            connection_state: ConnectionState::Closed,
            dup_ack_count: 0,
            congestation_window: INITIAL_WINDOW_SIZE,
            re_tx_timeout: Duration::ZERO,
            re_tx_elapsed: Duration::ZERO,
            rtt_probe: None,
            peer_window: 0,
            rx: RxBuffer::default(),
            tx: TxBuffer::default(),
            timings: Timings::default(),
            timers: Timers::default(),
            events: Events::new(),
            options: SocketOptions::default(),
            user_data,
        }
    }

    pub(crate) fn trigger_event<F>(&mut self, f: F, r: Result<(), Error>)
    where
        F: Fn(WaitUntil) -> bool,
    {
        for (_, cookie) in self.events.suspended.drain_filter(|(wait, _)| f(*wait)) {
            log::trace!("Triggered cookie {:?} with result {:?}", cookie, r);
            self.user_data.event(cookie, r);
        }
    }

    pub fn remote(&self) -> U::Addr {
        self.remote
    }

    pub fn state(&self) -> ConnectionState {
        self.connection_state
    }

    /// All state accesses are done using this so they can be logged
    /// and relevant events triggered
    pub(crate) fn set_state(&mut self, state: ConnectionState) {
        log::trace!("State {:?} => {:?}", self.connection_state, state);

        // Check that the transition is valid
        self.connection_state.debug_validate_transition(state);

        // Transition
        self.connection_state = state;

        // Triggers
        if let ConnectionState::Established {
            tx_state,
            rx_state,
            close_called,
            ..
        } = self.connection_state
        {
            self.trigger_event(|w| w == WaitUntil::Established, Ok(()));

            // FIN-WAIT-2 after close: don't wait for the peer's FIN forever
            if close_called
                && tx_state == ChannelState::Closed
                && rx_state != ChannelState::Closed
                && self.timers.fin_wait_2.is_none()
            {
                self.set_timer_fin_wait_2(FIN_WAIT_2_TIMEOUT);
            }
        }

        // Reduce state
        if let ConnectionState::Established {
            tx_state: ChannelState::Closed,
            rx_state: ChannelState::Closed,
            close_called: true,
            close_active,
        } = self.connection_state
        {
            if close_active {
                self.set_state(ConnectionState::TimeWait);
                self.timers.clear();
                self.set_timer_timewait(MAX_SEGMENT_LIFETIME * 2);
            } else {
                self.clear();
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        log::trace!(
            "Clear: State {:?} => {:?}",
            self.connection_state,
            ConnectionState::Closed
        );

        self.connection_state = ConnectionState::Closed;
        self.dup_ack_count = 0;
        self.congestation_window = INITIAL_WINDOW_SIZE;
        self.re_tx_timeout = Duration::ZERO;
        self.re_tx_elapsed = Duration::ZERO;
        self.rtt_probe = None;
        self.peer_window = 0;
        self.rx = RxBuffer::default();
        self.tx = TxBuffer::default();
        self.timings = Timings::default();
        self.timers = Timers::default();
        self.trigger_event(|_| true, Err(Error::ConnectionClosing));
    }

    /// Fail all pending calls with `error`, and move to Reset state
    fn reset_with(&mut self, error: Error) {
        log::trace!(
            "Reset: State {:?} => {:?} ({:?})",
            self.connection_state,
            ConnectionState::Reset,
            error
        );
        self.trigger_event(|_| true, Err(error));
        self.clear();
        self.connection_state = ConnectionState::Reset;
    }

    /// Retransmission made no progress for too long: reset the connection
    pub(crate) fn give_up(&mut self) {
        if matches!(
            self.connection_state,
            ConnectionState::SynReceived | ConnectionState::Established { .. }
        ) {
            self.send_rst();
        }
        self.reset_with(Error::TimedOut);
    }

    fn send_rst(&mut self) {
        self.user_data.send(
            self.remote,
            SegmentMeta {
                seqn: self.tx.next,
                ackn: SeqN::ZERO,
                window: self.rx.curr_window(),
                flags: SegmentFlags::RST,
                data: Vec::new(),
            },
        );
    }

    /// Send an ACK for the current state, even if an identical one was sent already
    fn send_bare_ack(&mut self) {
        let window = self.rx.curr_window();
        self.tx.last_sent = Some((self.tx.next, self.rx.ackd, window));
        self.user_data.send(
            self.remote,
            SegmentMeta {
                seqn: self.tx.next,
                ackn: self.rx.ackd,
                window,
                flags: SegmentFlags::ACK,
                data: Vec::new(),
            },
        );
    }

    /// Zero window probe. Uses an already ACK'd sequence number,
    /// which the peer must reject by replying with an ACK containing
    /// its current window.
    pub(crate) fn send_window_probe(&mut self) {
        self.user_data.send(
            self.remote,
            SegmentMeta {
                seqn: self.tx.next.wrapping_sub(1),
                ackn: self.rx.ackd,
                window: self.rx.curr_window(),
                flags: SegmentFlags::ACK,
                data: Vec::new(),
            },
        );
    }

    /// Data (or FIN) is queued but not yet sent
    pub(crate) fn has_unsent_data(&self) -> bool {
        self.tx.tx.available_bytes() > 0 || (self.tx.tx.fin() && !self.tx.fin_sent)
    }

    /// Record a sent segment for retransmission, and time it if nothing is being timed
    fn on_send(&mut self, seg: SegmentMeta) {
        if seg.seq_size() != 0 && self.rtt_probe.is_none() {
            self.rtt_probe = Some((seg.seqn_after(), U::Time::now()));
        }
        self.tx.on_send(seg);
    }

    /// Take an RTT sample if `ackn` covers the timed segment
    fn rtt_on_ack(&mut self, ackn: SeqN) {
        if let Some((end, sent)) = self.rtt_probe {
            if end.lte(ackn) {
                self.rtt_probe = None;
                let rtt = U::Time::now().duration_since(sent);
                self.timings.update_rtt(rtt);
            }
        }
    }

    /// Resend the oldest unacknowledged segment
    pub(crate) fn retransmit_head(&mut self) {
        if let Some(seg) = self.tx.re_tx.front() {
            log::trace!("Resending {:?}", seg);
            let seg = seg.clone();
            // Karn: an ACK can't tell which copy it is for, so don't time it
            self.rtt_probe = None;
            self.user_data.send(self.remote, seg);
        }
    }

    /// RFC793, page 26 and 69
    fn check_segment_seq_ok(&self, seg: &SegmentMeta) -> bool {
        let len = seg.seq_size();
        if self.rx.curr_window() == 0 {
            len == 0 && seg.seqn == self.rx.ackd
        } else if len == 0 {
            self.rx.in_window(seg.seqn)
        } else {
            self.rx.in_window(seg.seqn) || self.rx.in_window(seg.last_seqn())
        }
    }

    /// Remove ACK'd segments from re_tx queue
    fn clear_re_tx_range(&mut self, end: SeqN) {
        log::trace!("Clearing re_tx buffer until {}", end);

        // Trigger events
        self.trigger_event(
            |w| {
                if let WaitUntil::Acknowledged { seqn } = w {
                    seqn.lte(end)
                } else {
                    false
                }
            },
            Ok(()),
        );

        // Clear queue
        loop {
            let Some(head) = self.tx.re_tx.get(0) else {
                log::trace!("re_tx queue empty");
                return;
            };

            if !head.seqn_after().lte(end) {
                log::trace!(
                    "Not removing item from re_tx queue {:?}",
                    (end, head.seqn_after())
                );
                return;
            }

            log::trace!("Removing item from re_tx queue {:?}", head);
            let _ = self.tx.re_tx.pop_front();
        }
    }

    /// Establish a connection
    pub fn call_connect(&mut self) -> Result<(), Error> {
        log::trace!("state: {:?}", self.connection_state);
        log::trace!("call_connect {:?}", self.remote);
        if matches!(
            self.connection_state,
            ConnectionState::Closed | ConnectionState::Reset
        ) {
            self.set_state(ConnectionState::SynSent);
            self.tx.init(SeqN::new(self.user_data.new_seqn()));
            let seg = SegmentMeta {
                seqn: self.tx.init_seqn,
                ackn: SeqN::ZERO,
                window: self.rx.curr_window(),
                flags: SegmentFlags::SYN,
                data: Vec::new(),
            };
            self.user_data.send(self.remote, seg.clone());
            self.on_send(seg);
            self.set_timer_re_tx(self.timings.rto);
            self.events.return_continue_after(WaitUntil::Established)
        } else {
            Err(Error::InvalidStateTransition)
        }
    }

    /// Send some data
    /// RFC 793 page 55
    pub fn call_send(&mut self, input_data: Vec<u8>) -> Result<(), Error> {
        if let Ok(s) = core::str::from_utf8(&input_data) {
            log::trace!("call_send {:?}", s);
        } else {
            log::trace!("call_send {:?}", input_data);
        }
        log::trace!("state: {:?}", self.connection_state);
        match self.connection_state {
            ConnectionState::Reset => Err(Error::ConnectionReset),
            ConnectionState::Closed | ConnectionState::Listen => Err(Error::NotConnected),
            ConnectionState::TimeWait => Err(Error::ConnectionClosing),
            ConnectionState::SynSent | ConnectionState::SynReceived => {
                if self.tx.tx.fin() {
                    return Err(Error::ConnectionClosing);
                }
                if input_data.is_empty() {
                    return Ok(());
                }
                self.tx.tx.write_bytes(input_data);
                log::trace!("send: buffered");
                // Completes when everything buffered so far has been ACK'd
                let end = self
                    .tx
                    .next
                    .wrapping_add(self.tx.tx.available_bytes() as u32);
                self.events
                    .return_continue_after(WaitUntil::Acknowledged { seqn: end })
            }
            ConnectionState::Established { tx_state, .. } => {
                if tx_state != ChannelState::Open {
                    return Err(Error::ConnectionClosing);
                }
                if input_data.is_empty() {
                    return Ok(());
                }
                self.tx.tx.write_bytes(input_data);
                log::trace!("send: buffered hs={:?}", self.tx.unack_has_space());
                // TODO: sub MAX_SEGMENT_SIZE segment header
                // TODO: Nagle algo
                let avail = self.tx.tx.available_bytes();
                if self.tx.unack_has_space()
                    && (avail >= MAX_SEGMENT_SIZE
                        || (avail > 0 && self.options.nagle_delay == Duration::ZERO))
                {
                    self.send_ack();
                } else if !self.tx.unack_has_space() && self.timers.re_tx.is_none() {
                    // Zero window: start the persist timer
                    self.set_timer_re_tx(self.timings.rto);
                }
                Ok(())
            }
        }
    }

    /// Amount of data available for receiving without blocking
    pub fn recv_available(&mut self) -> usize {
        self.rx.available_bytes()
    }

    /// Receive some data. Returns as soon as any data is available,
    /// and at most `buffer.len()` bytes. Returns `Ok(0)` at end of stream.
    pub fn call_recv(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        log::trace!("call_recv len={}", buffer.len());
        log::trace!("state: {:?}", self.connection_state);
        match self.connection_state {
            ConnectionState::Reset => Err(Error::ConnectionReset),
            ConnectionState::Closed => Err(Error::NotConnected),
            ConnectionState::TimeWait => Err(Error::ConnectionClosing),
            ConnectionState::Listen | ConnectionState::SynSent | ConnectionState::SynReceived => {
                log::debug!("Suspending read request until the connection is established");
                self.events.return_retry_after(WaitUntil::Established)
            }
            ConnectionState::Established {
                close_called: true, ..
            } => Err(Error::ConnectionClosing),
            ConnectionState::Established {
                rx_state,
                tx_state,
                close_called,
                close_active,
            } => match rx_state {
                ChannelState::Closed => Ok(0),
                ChannelState::Open => {
                    if self.rx.available_bytes() == 0 {
                        log::debug!("Suspending read request until data is available");
                        return self.events.return_retry_after(WaitUntil::Recv);
                    }

                    let data = self.rx.read_bytes(buffer.len());
                    buffer[..data.len()].copy_from_slice(&data);
                    self.maybe_send_window_update();
                    Ok(data.len())
                }
                ChannelState::Fin => {
                    // Return the rest of the data, or as much as we can fit into the buffer
                    let data = self.rx.read_bytes(buffer.len());
                    buffer[..data.len()].copy_from_slice(&data);

                    if data.len() < buffer.len() {
                        self.set_state(ConnectionState::Established {
                            tx_state,
                            rx_state: ChannelState::Closed,
                            close_called,
                            close_active,
                        });
                    }

                    Ok(data.len())
                }
            },
        }
    }

    /// After the user has read data, tell the peer if the window has opened enough
    /// (receiver-side silly window syndrome avoidance, RFC 1122 4.2.3.3)
    fn maybe_send_window_update(&mut self) {
        let advertised = self.tx.last_sent.map_or(0, |(_, _, w)| w);
        let current = self.rx.curr_window();
        let threshold = (MAX_SEGMENT_SIZE as u16).min(self.rx.window_size() / 2);
        if current > advertised && current - advertised >= threshold {
            log::trace!("Window update {} => {}", advertised, current);
            self.send_ack();
        }
    }

    /// Closes the send channel: FIN is sent after all queued data.
    /// Like POSIX `shutdown(SHUT_WR)`, doesn't wait for anything.
    pub fn call_shutdown(&mut self) -> Result<(), Error> {
        log::trace!("call_shutdown");
        log::trace!("state: {:?}", self.connection_state);
        let (rx_state, close_active) = match self.connection_state {
            ConnectionState::Reset => return Err(Error::ConnectionReset),
            ConnectionState::Closed => return Err(Error::NotConnected),
            ConnectionState::TimeWait => return Err(Error::ConnectionClosing),
            ConnectionState::Listen | ConnectionState::SynSent => {
                self.clear();
                return Ok(());
            }
            ConnectionState::SynReceived => (ChannelState::Open, false),
            ConnectionState::Established {
                tx_state: ChannelState::Open,
                rx_state,
                close_called: false,
                close_active,
            } => (rx_state, close_active),
            ConnectionState::Established { .. } => return Err(Error::ConnectionClosing),
        };

        self.tx.tx.mark_fin();
        self.set_state(ConnectionState::Established {
            tx_state: ChannelState::Fin,
            rx_state,
            close_called: false,
            // We sent FIN first, so we'll have to wait in TimeWait
            close_active: close_active || rx_state == ChannelState::Open,
        });
        self.send_ack();
        Ok(())
    }

    /// Close the socket, like POSIX `close` without `SO_LINGER`: returns immediately,
    /// and the connection is closed gracefully in the background.
    /// The socket can no longer be used, but must still be given segments and
    /// timer ticks until its state is `Closed`.
    ///
    /// Unread received data, or data received after this call, resets
    /// the connection instead (RFC 2525 section 2.17).
    pub fn call_close(&mut self) -> Result<(), Error> {
        log::trace!("call_close");
        log::trace!("state: {:?}", self.connection_state);
        let (tx_state, rx_state, close_active) = match self.connection_state {
            ConnectionState::Reset => return Err(Error::ConnectionReset),
            ConnectionState::Closed => return Err(Error::NotConnected),
            ConnectionState::TimeWait => return Err(Error::ConnectionClosing),
            ConnectionState::Listen | ConnectionState::SynSent => {
                self.clear();
                return Ok(());
            }
            ConnectionState::SynReceived => (ChannelState::Open, ChannelState::Open, false),
            ConnectionState::Established {
                close_called: true, ..
            } => return Err(Error::ConnectionClosing),
            ConnectionState::Established {
                tx_state,
                rx_state,
                close_active,
                ..
            } => (tx_state, rx_state, close_active),
        };

        if self.rx.available_bytes() > 0 {
            log::debug!("Closed with unread data, resetting the connection");
            self.send_rst();
            self.clear();
            return Ok(());
        }

        // Nobody can recv anymore
        self.trigger_event(|w| w == WaitUntil::Recv, Err(Error::ConnectionClosing));

        if tx_state == ChannelState::Open {
            self.tx.tx.mark_fin();
        }

        self.set_state(ConnectionState::Established {
            tx_state: tx_state.max(ChannelState::Fin),
            // A received FIN no longer needs to be read by the user
            rx_state: if rx_state == ChannelState::Fin {
                ChannelState::Closed
            } else {
                rx_state
            },
            close_called: true,
            close_active: close_active || rx_state == ChannelState::Open,
        });

        // Possibly already reduced to TimeWait or Closed
        if matches!(self.connection_state, ConnectionState::Established { .. }) {
            self.send_ack();
        }
        Ok(())
    }

    /// Request closing the socket
    /// Will never block to wait for completion of ongoing calls
    pub fn call_abort(&mut self) -> Result<(), Error> {
        log::trace!("call_abort");
        log::trace!("state: {:?}", self.connection_state);
        match self.connection_state {
            ConnectionState::Reset => Err(Error::ConnectionReset),
            ConnectionState::Closed => Err(Error::NotConnected),
            ConnectionState::Listen | ConnectionState::SynSent => {
                self.trigger_event(|_| true, Err(Error::ConnectionReset));
                self.clear();
                Ok(())
            }
            ConnectionState::SynReceived | ConnectionState::Established { .. } => {
                self.send_rst();
                self.trigger_event(|_| true, Err(Error::ConnectionReset));
                self.clear();
                Ok(())
            }
            ConnectionState::TimeWait => {
                self.clear();
                Ok(())
            }
        }
    }

    /// Sends an ACK, together with as much buffered data (and FIN) as the window allows.
    pub(crate) fn send_ack(&mut self) {
        loop {
            self.send_one_segment();

            let more = self.tx.space_available() > 0 && self.has_unsent_data();
            if !more {
                break;
            }
        }

        // Data is blocked by a zero window: start the persist timer
        if self.timers.re_tx.is_none() && self.has_unsent_data() {
            self.set_timer_re_tx(self.timings.rto);
        }
    }

    /// Sends a single ACK segment, including any data from buffer if possible.
    fn send_one_segment(&mut self) {
        let limit = MAX_SEGMENT_SIZE.min(self.tx.space_available() as usize);

        let (tx_data, tx_fin) = if limit == 0 {
            (Vec::new(), false)
        } else {
            self.tx.tx.read_bytes(limit)
        };

        if self.tx.fin_sent {
            debug_assert!(tx_data.is_empty(), "Data must not be sent after FIN");
        }

        let flags = if tx_fin && !self.tx.fin_sent {
            debug_assert_eq!(self.connection_state.tx(), ChannelState::Fin);
            self.tx.fin_sent = true;
            SegmentFlags::FIN | SegmentFlags::ACK
        } else {
            SegmentFlags::ACK
        };

        let seg = SegmentMeta {
            seqn: self.tx.next,
            ackn: self.rx.ackd,
            window: self.rx.curr_window(),
            flags,
            data: tx_data,
        };

        if seg.seq_size() == 0 && Some((seg.seqn, seg.ackn, seg.window)) == self.tx.last_sent {
            log::trace!("Skipping duplicate resend");
            return;
        }

        let needs_resend = seg.seq_size() != 0;

        self.on_send(seg.clone());
        self.user_data.send(self.remote, seg);

        // Start the retransmit timer, unless it's already running for earlier segments
        if needs_resend && self.tx.re_tx.len() == 1 {
            self.set_timer_re_tx(self.timings.rto);
        }
    }

    /// Called on incoming segment
    /// See RFC 793 page 64
    pub fn on_segment(&mut self, seg: SegmentMeta) {
        log::trace!("on_segment {:?}", seg);
        log::trace!("state: {:?}", self.connection_state);

        match self.connection_state {
            ConnectionState::Closed | ConnectionState::Reset => {
                log::trace!("Connection closed, replying");
                if let Some(resp) = response_to_closed(seg) {
                    self.user_data.send(self.remote, resp);
                }
            }
            ConnectionState::Listen => {
                if seg.flags.contains(SegmentFlags::RST) {
                    return;
                }

                if seg.flags.contains(SegmentFlags::ACK) {
                    if let Some(resp) = response_to_closed(seg) {
                        self.user_data.send(self.remote, resp);
                    }
                    return;
                }

                if !seg.flags.contains(SegmentFlags::SYN) {
                    log::warn!("Invalid packet received, dropping");
                    return;
                }

                self.rx.init(seg.seqn);
                self.tx.init(SeqN::new(self.user_data.new_seqn()));
                // TODO: queue data, control if any available
                assert!(seg.data.is_empty(), "TODO");
                self.tx.window = seg.window;
                self.peer_window = seg.window;
                self.set_state(ConnectionState::SynReceived);
                let seg = SegmentMeta {
                    seqn: self.tx.init_seqn,
                    ackn: self.rx.ackd,
                    window: self.rx.curr_window(),
                    flags: SegmentFlags::SYN | SegmentFlags::ACK,
                    data: Vec::new(),
                };

                self.set_timer_re_tx(self.timings.rto);
                self.on_send(seg.clone());
                self.user_data.send(self.remote, seg);
            }

            ConnectionState::SynSent => {
                let has_ack = seg.flags.contains(SegmentFlags::ACK);

                if has_ack && !self.tx.is_acceptable_ack(seg.ackn) {
                    if !seg.flags.contains(SegmentFlags::RST) {
                        self.user_data.send(
                            self.remote,
                            SegmentMeta {
                                seqn: seg.ackn,
                                ackn: SeqN::ZERO,
                                window: 0,
                                flags: SegmentFlags::RST,
                                data: Vec::new(),
                            },
                        );
                    }
                    return;
                }

                if seg.flags.contains(SegmentFlags::RST) {
                    // RST is only valid here together with an acceptable ACK
                    if has_ack {
                        self.reset_with(Error::ConnectionReset);
                    }
                    return;
                }

                if seg.flags.contains(SegmentFlags::SYN) && has_ack {
                    self.rx.init(seg.seqn);
                    self.rtt_on_ack(seg.ackn);
                    self.clear_re_tx_range(seg.ackn);
                    self.tx.unack = seg.ackn;
                    self.tx.window = seg.window;
                    self.peer_window = seg.window;
                    self.re_tx_elapsed = Duration::ZERO;
                    self.timers.re_tx = None;
                    log::trace!("Our SYN has been SYN-ACK'd");
                    self.set_state(ConnectionState::FULLY_OPEN);
                    self.send_ack();
                }
                // TODO: simultaneous open (SYN without ACK)
            }
            ConnectionState::TimeWait
            | ConnectionState::SynReceived
            | ConnectionState::Established { .. } => {
                self.on_segment_synchronized(seg);
            }
        }
    }

    /// Segment processing in synchronized states.
    /// RFC 793 page 69 onwards.
    fn on_segment_synchronized(&mut self, seg: SegmentMeta) {
        if !self.check_segment_seq_ok(&seg) {
            log::trace!("Non-acceptable segment {:#?}\n{:?}", seg, self.rx);
            if self.connection_state == ConnectionState::TimeWait
                && seg.flags.contains(SegmentFlags::FIN)
            {
                // Retransmitted FIN: our ACK was lost. Restart the 2 MSL timeout.
                self.set_timer_timewait(MAX_SEGMENT_LIFETIME * 2);
            }
            if !seg.flags.contains(SegmentFlags::RST) {
                self.send_bare_ack();
            }
            return;
        }

        if seg.flags.contains(SegmentFlags::RST) {
            match self.connection_state {
                ConnectionState::SynReceived => {
                    self.clear();
                    self.set_state(ConnectionState::Listen);
                }
                ConnectionState::Established { .. } => {
                    self.reset_with(Error::ConnectionReset);
                }
                ConnectionState::TimeWait => {
                    self.clear();
                }
                _ => unreachable!(),
            }
            return;
        }

        if seg.flags.contains(SegmentFlags::SYN) {
            log::warn!("Peer error: SYN");
            // Error! Send reset, flush all queues
            self.send_rst();
            self.reset_with(Error::ConnectionReset);
            return;
        }

        if !seg.flags.contains(SegmentFlags::ACK) {
            log::trace!("Segment without ACK, dropping");
            return;
        }

        if self.connection_state == ConnectionState::SynReceived {
            if self.tx.is_acceptable_ack(seg.ackn) {
                self.set_state(ConnectionState::FULLY_OPEN);
            } else {
                log::trace!("Unacceptable ACK in SynReceived, sending RST");
                self.user_data.send(
                    self.remote,
                    SegmentMeta {
                        seqn: seg.ackn,
                        ackn: SeqN::ZERO,
                        window: 0,
                        flags: SegmentFlags::RST,
                        data: Vec::new(),
                    },
                );
                return;
            }
        }

        // ACK processing
        if seg.ackn.lt(self.tx.unack) {
            log::trace!("Old duplicate ACK, ignoring the ACK field");
        } else if !seg.ackn.in_range_inclusive(self.tx.unack, self.tx.next) {
            log::warn!(
                "ACK for data not yet sent {:?}",
                (self.tx.unack, seg.ackn, self.tx.next)
            );
            self.send_bare_ack();
            return;
        } else {
            if self.tx.unack != seg.ackn {
                // New valid ACK
                let acked = seg.ackn.raw().wrapping_sub(self.tx.unack.raw());

                self.rtt_on_ack(seg.ackn);
                self.dup_ack_count = 0;

                // Window update subroutine
                if self.congestation_window <= SLOW_START_TRESHOLD {
                    self.congestation_window = self.congestation_window.saturating_mul(2);
                } else {
                    self.congestation_window = self
                        .congestation_window
                        .saturating_add(acked.min(u16::MAX as u32) as u16);
                }

                self.clear_re_tx_range(seg.ackn);
                self.tx.unack = seg.ackn;
                self.re_tx_elapsed = Duration::ZERO;
                if self.tx.re_tx.is_empty() {
                    self.timers.re_tx = None;
                } else {
                    self.set_timer_re_tx(self.timings.rto);
                }
            } else if self.tx.re_tx.is_empty() {
                // Peer is alive and responding, e.g. to a zero window probe
                self.re_tx_elapsed = Duration::ZERO;
            } else if seg.seq_size() == 0 && seg.window == self.peer_window {
                // Duplicate ACK: the peer is receiving segments, but one before them is missing.
                // RFC 5681 section 3.2
                self.dup_ack_count = self.dup_ack_count.saturating_add(1);
                if self.dup_ack_count == 3 {
                    log::trace!("Three duplicate ACKs, fast retransmit");
                    let in_flight = self.tx.next.raw().wrapping_sub(self.tx.unack.raw());
                    self.congestation_window = (in_flight / 2)
                        .max(2 * MAX_SEGMENT_SIZE as u32)
                        .min(u16::MAX as u32) as u16;
                    self.retransmit_head();
                }
            }

            self.peer_window = seg.window;
            self.tx.window = seg.window.min(self.congestation_window);

            if let ConnectionState::Established {
                rx_state,
                tx_state,
                close_called,
                close_active,
            } = self.connection_state
            {
                if tx_state == ChannelState::Fin && self.tx.fin_sent && seg.ackn == self.tx.next {
                    log::trace!("ACK for our FIN received");
                    debug_assert!(self.tx.tx.is_empty());
                    debug_assert!(self.tx.re_tx.is_empty());
                    self.set_state(ConnectionState::Established {
                        tx_state: ChannelState::Closed,
                        rx_state,
                        close_called,
                        close_active,
                    });
                }
            }
        }

        // The ACK may have completed closing the connection
        if !matches!(self.connection_state, ConnectionState::Established { .. }) {
            return;
        }

        // Segment data and FIN
        if seg.seq_size() != 0 {
            let fin_before = self.rx.fin_received();
            let has_data = !seg.data.is_empty();
            let outcome = self.rx.on_segment(seg);

            if has_data && outcome != RxOutcome::Duplicate && self.connection_state.close_called() {
                // Nobody will read this (RFC 2525 section 2.17)
                log::debug!("Data received after close, resetting the connection");
                self.send_rst();
                self.clear();
                return;
            }

            match outcome {
                RxOutcome::Delivered => {
                    if self.rx.available_bytes() > 0 || self.rx.fin_received() {
                        self.trigger_event(|w| w == WaitUntil::Recv, Ok(()));
                    }
                }
                RxOutcome::OutOfOrder | RxOutcome::Duplicate => {
                    // Tell the peer what we are still missing
                    self.send_bare_ack();
                }
            }

            if !fin_before && self.rx.fin_received() {
                log::trace!("Got FIN packet");
                if let ConnectionState::Established {
                    tx_state,
                    close_called,
                    close_active,
                    ..
                } = self.connection_state
                {
                    self.set_state(ConnectionState::Established {
                        tx_state,
                        // After close, there's no user to read the FIN
                        rx_state: if close_called {
                            ChannelState::Closed
                        } else {
                            ChannelState::Fin
                        },
                        close_called,
                        close_active,
                    });
                }
            }
        }

        // ACK received data, and send any data the window now allows
        match self.connection_state {
            ConnectionState::Established { .. } => self.send_ack(),
            // The peer's FIN completed an active close: it still needs an ACK
            ConnectionState::TimeWait => self.send_bare_ack(),
            _ => {}
        }
    }
}
