use core::time::Duration;

use crate::options::{MAX_RTO, RETRANSMIT_GIVE_UP};
use crate::state::ConnectionState;
use crate::{Connection, Error, UserData, UserTime};

/// Timings per https://datatracker.ietf.org/doc/html/rfc6298
#[derive(Debug, Clone)]
pub struct Timers<T: UserTime> {
    pub(crate) re_tx: Option<T>,
    pub(crate) timewait: Option<T>,
    pub(crate) usertime: Option<T>,
    /// FIN-WAIT-2 timeout after close
    pub(crate) fin_wait_2: Option<T>,
}

impl<T: UserTime> Default for Timers<T> {
    fn default() -> Self {
        Self {
            re_tx: None,
            timewait: None,
            usertime: None,
            fin_wait_2: None,
        }
    }
}

impl<T: UserTime> Timers<T> {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

impl<U: UserData> Connection<U> {
    pub(crate) fn set_timer_re_tx(&mut self, duration: Duration) {
        let deadline = U::Time::now().add(duration);
        self.re_tx_timeout = duration;
        self.timers.re_tx = Some(deadline);
        self.user_data.add_timeout(deadline);
    }

    pub(crate) fn set_timer_timewait(&mut self, duration: Duration) {
        let deadline = U::Time::now().add(duration);
        self.timers.timewait = Some(deadline);
        self.user_data.add_timeout(deadline);
    }

    pub(crate) fn set_timer_fin_wait_2(&mut self, duration: Duration) {
        let deadline = U::Time::now().add(duration);
        self.timers.fin_wait_2 = Some(deadline);
        self.user_data.add_timeout(deadline);
    }

    pub(crate) fn set_timer_usertime(&mut self, duration: Duration) {
        let deadline = U::Time::now().add(duration);
        self.timers.usertime = Some(deadline);
        self.user_data.add_timeout(deadline);
    }

    /// Retransmission timer, which doubles as the persist timer
    /// (zero window probing) when there is nothing to retransmit.
    pub(crate) fn on_timer_re_tx(&mut self) {
        log::trace!("on_timer_re_tx");
        match self.state() {
            ConnectionState::Listen
            | ConnectionState::SynSent
            | ConnectionState::SynReceived
            | ConnectionState::Established { .. } => {}
            ConnectionState::TimeWait | ConnectionState::Reset | ConnectionState::Closed => {
                return;
            }
        }

        let elapsed = self.re_tx_elapsed + self.re_tx_timeout;
        if elapsed >= RETRANSMIT_GIVE_UP {
            log::debug!("No progress in {:?}, giving up", elapsed);
            self.give_up();
            return;
        }
        self.re_tx_elapsed = elapsed;

        if !self.tx.re_tx.is_empty() {
            self.retransmit_head();
        } else if self.has_unsent_data() {
            if self.tx.space_available() > 0 {
                // Window has opened, but no segment has been sent since
                self.send_ack();
                return;
            }
            log::trace!("Zero window, sending a probe");
            self.send_window_probe();
        } else {
            return;
        }

        let next = (self.re_tx_timeout * 2)
            .min(MAX_RTO)
            .min(RETRANSMIT_GIVE_UP - elapsed);
        self.set_timer_re_tx(next);
    }

    pub(crate) fn on_timer_timewait(&mut self) {
        log::trace!("on_timer_timewait");
        assert!(self.state() == ConnectionState::TimeWait);
        self.clear();
    }

    pub(crate) fn on_timer_usertime(&mut self) {
        log::trace!("on_timer_usertime");
        self.trigger_event(|_| true, Err(Error::TimedOut));
        self.clear();
    }

    /// To be called whenever a timer expires, or simply periodically
    pub fn on_time_tick(&mut self, time: U::Time) {
        log::trace!("state: {:?}", self.state());
        log::trace!("on_timeout");

        if self.timers.re_tx.map_or(false, |t| t <= time) {
            self.timers.re_tx = None;
            self.on_timer_re_tx();
        }

        if self.timers.timewait.map_or(false, |t| t <= time) {
            self.timers.timewait = None;
            self.on_timer_timewait();
        }

        if self.timers.fin_wait_2.map_or(false, |t| t <= time) {
            self.timers.fin_wait_2 = None;
            log::debug!("FIN-WAIT-2 timeout, peer never sent FIN");
            self.clear();
        }

        if self.timers.usertime.map_or(false, |t| t <= time) {
            self.timers.usertime = None;
            self.on_timer_usertime();
        }
    }
}
