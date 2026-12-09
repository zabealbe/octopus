//! CUBIC that keeps the queue on the path short. CUBIC alone sends faster until a packet is lost, and a phone network
//! or a relay queues megabytes before it loses one, so a ping behind a video would wait seconds for its turn. Here a
//! queue that lasts a whole round trip slows CUBIC down as a router's congestion mark does, and the odd packet a radio
//! loses while no queue stands does not.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{Controller, ControllerFactory, ControllerMetrics, RttEstimator};
use noq_proto::congestion::{Cubic, CubicConfig};

/// How long every packet of a round trip may queue on the path.
const QUEUEING: Duration = Duration::from_millis(100);
/// The window queueing never shrinks. A delay that outlasts shrinking to it is the path's own.
const KEPT_WINDOW: u64 = 64 * 1024;
/// The share of the bytes sent that a path without a queue may lose before the loss counts as congestion: one in this.
const STRAY_LOSS: u64 = 50;

#[derive(Debug, Default)]
pub(crate) struct ShortQueueConfig(Arc<CubicConfig>);

impl ControllerFactory for ShortQueueConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let cubic = Cubic::new(Arc::clone(&self.0), now, current_mtu);
        Box::new(ShortQueue { cubic, queue: Queue::new(now), delivered: 0 })
    }
}

/// The queue on a path, as its acknowledgements tell it one round at a time: those from `began` until that of a packet
/// sent after it.
#[derive(Debug, Clone)]
struct Queue {
    /// The round trip of a packet that meets no queue.
    unqueued: Duration,
    began: Instant,
    fastest: Duration,
    /// Whether the round before slowed the sender, so this one's packets were sent before it slowed.
    slowed: bool,
    /// Whether the last round's packets all queued for a good part of `QUEUEING`.
    standing: bool,
}

impl Queue {
    fn new(now: Instant) -> Self {
        Self { unqueued: Duration::MAX, began: now, fastest: Duration::MAX, slowed: false, standing: false }
    }

    /// Whether the packet sent at `sent` and acknowledged at `now` ends a round that asks a sender with `window` to
    /// slow down.
    fn slows(&mut self, now: Instant, sent: Instant, window: u64) -> bool {
        self.fastest = self.fastest.min(now - sent);
        if sent < self.began {
            return false;
        }
        self.unqueued = self.unqueued.min(self.fastest);
        let queueing = self.fastest - self.unqueued;
        self.standing = queueing > QUEUEING / 4;
        let queued = !self.slowed && queueing > QUEUEING;
        self.slowed = queued && window > KEPT_WINDOW;
        if queued && !self.slowed {
            self.unqueued = self.fastest;
        }
        self.began = now;
        self.fastest = Duration::MAX;
        self.slowed
    }
}

#[derive(Debug, Clone)]
struct ShortQueue {
    cubic: Cubic,
    queue: Queue,
    /// The bytes acknowledged since a loss last came.
    delivered: u64,
}

impl Controller for ShortQueue {
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, pn: u64, app_limited: bool, rtt: &RttEstimator) {
        self.delivered += bytes;
        self.cubic.on_ack(now, sent, bytes, pn, app_limited, rtt);
        if self.queue.slows(now, sent, self.cubic.window()) {
            self.cubic.on_congestion_event(now, sent, false, true, 0, pn);
        }
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        is_ecn: bool,
        lost_bytes: u64,
        largest_lost_pn: u64,
    ) {
        let delivered = std::mem::take(&mut self.delivered);
        let stray = !self.queue.standing && lost_bytes.saturating_mul(STRAY_LOSS) <= delivered;
        if stray && !is_persistent_congestion && !is_ecn {
            return;
        }
        self.cubic.on_congestion_event(now, sent, is_persistent_congestion, is_ecn, lost_bytes, largest_lost_pn);
    }

    fn on_spurious_congestion_event(&mut self) {
        self.cubic.on_spurious_congestion_event();
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.cubic.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.cubic.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.cubic.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.cubic.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: u64 = 2 * KEPT_WINDOW;

    /// A path that acknowledges a packet every 10 ms, each `delay` after it was sent.
    struct Path {
        now: Instant,
        queue: Queue,
    }

    impl Path {
        /// How often a sender with `window` is asked to slow down over `acks` acknowledgements.
        fn slowed(&mut self, acks: u32, delay: impl Fn(u32) -> u64, window: u64) -> usize {
            let asked = (0..acks).filter(|ack| {
                self.now += Duration::from_millis(10);
                self.queue.slows(self.now, self.now - Duration::from_millis(delay(*ack)), window)
            });
            asked.count()
        }
    }

    #[test]
    fn only_a_queue_that_lasts_a_round_slows_the_sender_until_the_delay_proves_the_paths_own() {
        let now = Instant::now() + Duration::from_secs(10);
        let mut path = Path { now, queue: Queue::new(now) };
        assert_eq!(path.slowed(100, |_| 50, WIDE), 0, "no queue");
        assert_eq!(path.slowed(100, |ack| if ack % 4 == 0 { 50 } else { 400 }, WIDE), 0, "late packets among prompt");
        let asked = path.slowed(200, |_| 400, WIDE);
        assert!((2..=3).contains(&asked), "2 s of a 400 ms queue ask every other round, not {asked} times");
        assert_eq!(path.slowed(200, |_| 400, KEPT_WINDOW), 0, "the kept window");
        assert_eq!(path.slowed(200, |_| 400, WIDE), 0, "a delay that outlasted shrinking is the path's own");
        assert_eq!(path.slowed(100, |_| 50, WIDE), 0, "the path is fast again");
        assert!(path.slowed(200, |_| 400, WIDE) > 0, "and a queue on it counts from its new delay");
    }

    #[test]
    fn a_stray_loss_slows_the_sender_only_behind_a_queue() {
        let now = Instant::now();
        let lossy = |standing: bool, delivered: u64| {
            let sender = Arc::new(ShortQueueConfig::default()).build(now, 1200);
            let before = sender.window();
            let mut short = sender.into_any().downcast::<ShortQueue>().expect("the controller it builds");
            short.queue.standing = standing;
            short.delivered = delivered;
            short.on_congestion_event(now, now, false, false, 1200, 1);
            short.window() < before
        };
        assert!(!lossy(false, 1200 * STRAY_LOSS), "one packet in fifty, with no queue");
        assert!(lossy(false, 1200 * (STRAY_LOSS - 1)), "more than that");
        assert!(lossy(true, 1200 * STRAY_LOSS), "one behind a queue");
    }
}
