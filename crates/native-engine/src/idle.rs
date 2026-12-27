//! A limit on silence instead of a limit on the whole request (#419).
//!
//! ureq only offers totals, and no total suits a transfer: it is too short for
//! a large file on a slow connection and far too long to notice a dead one.
//! This sits on top of the connection and applies to every single read and
//! write that has no other deadline.

use std::time::Duration;
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, Transport};

#[derive(Debug)]
pub(crate) struct IdleLimit(pub(crate) Duration);

impl<In: Transport> Connector<In> for IdleLimit {
    type Out = IdleTransport<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| IdleTransport {
            inner,
            idle: self.0,
        }))
    }
}

#[derive(Debug)]
pub(crate) struct IdleTransport<T> {
    inner: T,
    idle: Duration,
}

impl<T> IdleTransport<T> {
    fn limit(&self, timeout: NextTimeout, reason: ureq::Timeout) -> NextTimeout {
        if timeout.after.is_not_happening() {
            NextTimeout {
                after: self.idle.into(),
                reason,
            }
        } else {
            timeout
        }
    }
}

impl<T: Transport> Transport for IdleTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = self.limit(timeout, ureq::Timeout::SendBody);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = self.limit(timeout, ureq::Timeout::RecvBody);
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}
