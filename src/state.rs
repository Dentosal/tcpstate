#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ChannelState {
    /// Data is allowed to flow through
    Open,
    /// End of data on this channel has been reached, indicated by a FIN packet.
    ///
    /// On sending side, FIN is queued for sending (after any buffered data)
    /// and no more data will be accepted.
    ///
    /// On receiving side, FIN has been received and ACK'd, but the user
    /// hasn't read the end of the stream yet.
    Fin,
    /// Sending side: our FIN has been ACK'd.
    /// Receiving side: the user has read the end of the stream, or called close.
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ConnectionState {
    /// Server: Waiting for a connection request from any client.
    Listen,
    /// Client: SYN packet sent, waiting for SYN-ACK response.
    SynSent,
    /// Server: SYN packet received, SYN-ACK sent.
    SynReceived,
    /// Connection is open and operational, or in the process of closing down
    Established {
        tx_state: ChannelState,
        rx_state: ChannelState,
        /// User has called close: the socket can't be used anymore,
        /// and the connection is torn down in the background
        close_called: bool,
        /// We called close before receiving FIN, so we must enter TimeWait before closing
        close_active: bool,
    },
    /// Waiting for to make sure the other side has time to close the connections.
    TimeWait,
    /// Connection has been terminated due to an reset, and the next call returns that
    Reset,
    /// Connection has been closed, or has never been opened at all. Initial state.
    Closed,
}
impl ConnectionState {
    pub const FULLY_OPEN: Self = Self::Established {
        tx_state: ChannelState::Open,
        rx_state: ChannelState::Open,
        close_called: false,
        close_active: false,
    };

    /// Check for some invalid transitions
    pub fn debug_validate_transition(self, to: ConnectionState) {
        if let ConnectionState::Established {
            tx_state,
            rx_state,
            close_called,
            close_active,
        } = self
        {
            if let ConnectionState::Established {
                tx_state: to_tx_state,
                rx_state: to_rx_state,
                close_called: to_close_called,
                close_active: to_close_active,
            } = to
            {
                debug_assert!(tx_state <= to_tx_state);
                debug_assert!(rx_state <= to_rx_state);
                debug_assert!(close_called <= to_close_called);
                debug_assert!(close_active <= to_close_active);
                if close_called {
                    debug_assert!(to_tx_state >= ChannelState::Fin);
                }
            }
        }
    }

    pub fn tx(self) -> ChannelState {
        match self {
            ConnectionState::SynSent | ConnectionState::SynReceived => ChannelState::Open,
            ConnectionState::Established { tx_state, .. } => tx_state,
            ConnectionState::Listen
            | ConnectionState::TimeWait
            | ConnectionState::Reset
            | ConnectionState::Closed => ChannelState::Closed,
        }
    }

    pub fn rx(self) -> ChannelState {
        match self {
            ConnectionState::SynSent | ConnectionState::SynReceived => ChannelState::Open,
            ConnectionState::Established { rx_state, .. } => rx_state,
            ConnectionState::Listen
            | ConnectionState::TimeWait
            | ConnectionState::Reset
            | ConnectionState::Closed => ChannelState::Closed,
        }
    }

    pub fn close_called(self) -> bool {
        match self {
            ConnectionState::SynSent | ConnectionState::SynReceived => false,
            ConnectionState::Established { close_called, .. } => close_called,
            ConnectionState::Listen
            | ConnectionState::TimeWait
            | ConnectionState::Reset
            | ConnectionState::Closed => panic!("Invalid in this context"),
        }
    }

    pub fn close_active(self) -> bool {
        match self {
            ConnectionState::SynSent | ConnectionState::SynReceived => false,
            ConnectionState::Established { close_active, .. } => close_active,
            ConnectionState::TimeWait => true,
            ConnectionState::Listen | ConnectionState::Reset | ConnectionState::Closed => {
                panic!("Invalid in this context")
            }
        }
    }

    /// Have we queued a FIN packet (it may not be sent yet)?
    pub fn fin_queued(self) -> bool {
        debug_assert!(self != Self::Closed, "Why is this called in Closed state?");
        matches!(
            self,
            Self::Established {
                tx_state: ChannelState::Fin | ChannelState::Closed,
                ..
            } | Self::TimeWait
        )
    }

    /// Have we received a FIN packet
    pub fn fin_received(self) -> bool {
        debug_assert!(self != Self::Closed, "Why is this called in Closed state?");
        matches!(
            self,
            Self::Established {
                rx_state: ChannelState::Fin | ChannelState::Closed,
                ..
            } | Self::TimeWait
        )
    }

    /// Output buffer must be empty by now
    pub fn output_buffer_guaranteed_clear(self) -> bool {
        debug_assert!(self != Self::Closed, "Why is this called in Closed state?");
        matches!(
            self,
            Self::Established {
                rx_state: ChannelState::Closed,
                ..
            } | Self::TimeWait
        )
    }
}
