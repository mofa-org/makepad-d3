//! Backpressure control for streaming data sources.
//!
//! Provides a bounded, thread-safe streaming channel and [`DataSource`]
//! implementation ([`BackpressureStreamingSource`]) for scenarios where
//! producers emit data faster than the UI render loop can consume it.
//!
//! # Example
//!
//! ```
//! use makepad_d3::data::{
//!     BackpressureConfig, BackpressureStrategy, BackpressureStreamingSource, DataPoint,
//!     DataSource, DataSourceEvent,
//! };
//!
//! let config = BackpressureConfig::new()
//!     .with_strategy(BackpressureStrategy::DropOldest)
//!     .with_watermarks(500, 1000)
//!     .with_max_buffer_size(2000);
//!
//! let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);
//! tx.send(DataPoint::from_y(42.0)).unwrap();
//!
//! assert!(matches!(source.poll(), DataSourceEvent::Append(_)));
//! ```

use super::{DataPoint, DataSource, DataSourceConfig, DataSourceEvent, DataSourceState};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Strategy applied when incoming streaming data exceeds capacity or rate limits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackpressureStrategy {
    /// Remove the oldest buffered point when the buffer is full.
    #[default]
    DropOldest,
    /// Reject the incoming point when the buffer is full.
    DropNewest,
    /// Keep every Nth point (`0` is clamped to `1` so every point is kept).
    Sample(usize),
    /// Accept at most one point per interval and drop points arriving sooner.
    Throttle(Duration),
    /// Return [`BackpressureError::BufferFull`] to the sender when full.
    Fail,
    /// Block the sender until the consumer drains below capacity or disconnects.
    Block,
}

/// Configuration for [`BackpressureStreamingSource`].
#[derive(Clone, Debug)]
pub struct BackpressureConfig {
    /// Strategy used when incoming data exceeds limits.
    pub strategy: BackpressureStrategy,
    /// Buffer length at or below which active backpressure clears.
    pub low_watermark: usize,
    /// Buffer length at or above which backpressure activates.
    pub high_watermark: usize,
    /// Maximum number of points retained in the incoming buffer.
    pub max_buffer_size: usize,
    /// Whether to record detailed backpressure statistics.
    pub monitoring_enabled: bool,
    /// Underlying [`DataSourceConfig`] exposed via [`DataSource::config`].
    pub source_config: DataSourceConfig,
}

impl Default for BackpressureConfig {
    fn default() -> Self {
        Self {
            strategy: BackpressureStrategy::DropOldest,
            low_watermark: 256,
            high_watermark: 768,
            max_buffer_size: 1024,
            monitoring_enabled: true,
            source_config: DataSourceConfig::realtime(),
        }
    }
}

impl BackpressureConfig {
    /// Create a new configuration with default real-time settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the backpressure strategy.
    pub fn with_strategy(mut self, strategy: BackpressureStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Set the low and high watermark thresholds.
    ///
    /// Values are normalized so `low <= high <= max_buffer_size`.
    pub fn with_watermarks(mut self, low: usize, high: usize) -> Self {
        let (low, high) = if low <= high {
            (low, high)
        } else {
            (high, low)
        };
        self.low_watermark = low;
        self.high_watermark = high;
        self.normalize_bounds();
        self
    }

    /// Set the maximum incoming buffer size (clamped to at least `1`).
    pub fn with_max_buffer_size(mut self, max: usize) -> Self {
        self.max_buffer_size = max.max(1);
        self.normalize_bounds();
        self
    }

    /// Enable or disable backpressure statistics tracking.
    pub fn with_monitoring(mut self, enabled: bool) -> Self {
        self.monitoring_enabled = enabled;
        self
    }

    /// Set the underlying [`DataSourceConfig`].
    pub fn with_source_config(mut self, config: DataSourceConfig) -> Self {
        self.source_config = config;
        self
    }

    fn normalize_bounds(&mut self) {
        self.max_buffer_size = self.max_buffer_size.max(1);
        self.high_watermark = self.high_watermark.min(self.max_buffer_size);
        self.low_watermark = self.low_watermark.min(self.high_watermark);
    }
}

/// Runtime statistics describing backpressure behavior and buffer state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackpressureStats {
    /// Total number of points submitted to the sender.
    pub points_received: u64,
    /// Total number of points accepted into the buffer.
    pub points_accepted: u64,
    /// Total number of points dropped or rejected due to backpressure.
    pub points_dropped: u64,
    /// Number of times the source transitioned into backpressure state.
    pub backpressure_events: u64,
    /// Whether the source is currently in backpressure state.
    pub in_backpressure: bool,
    /// Total accumulated duration spent in backpressure state.
    pub time_in_backpressure: Duration,
    /// Current number of buffered points awaiting [`DataSource::poll`].
    pub current_buffer_size: usize,
}

impl BackpressureStats {
    /// Fraction of received points that were dropped (`0.0` when none received).
    pub fn drop_rate(&self) -> f64 {
        if self.points_received == 0 {
            0.0
        } else {
            self.points_dropped as f64 / self.points_received as f64
        }
    }
}

/// Errors returned by [`BackpressureSender`] when a send cannot complete.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum BackpressureError {
    /// Buffer reached capacity under [`BackpressureStrategy::Fail`].
    #[error("Backpressure buffer is full")]
    BufferFull,
    /// The receiving [`BackpressureStreamingSource`] was disconnected or dropped.
    #[error("Streaming data source is disconnected")]
    Disconnected,
}

#[derive(Debug)]
struct SharedBuffer {
    buffer: VecDeque<DataPoint>,
    disconnected: bool,
    sample_counter: u64,
    last_accepted_at: Option<Instant>,
    points_received: u64,
    points_accepted: u64,
    points_dropped: u64,
    backpressure_events: u64,
    in_backpressure: bool,
    backpressure_started_at: Option<Instant>,
    accumulated_backpressure_time: Duration,
}

impl SharedBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity.min(4096)),
            disconnected: false,
            sample_counter: 0,
            last_accepted_at: None,
            points_received: 0,
            points_accepted: 0,
            points_dropped: 0,
            backpressure_events: 0,
            in_backpressure: false,
            backpressure_started_at: None,
            accumulated_backpressure_time: Duration::ZERO,
        }
    }

    fn enter_backpressure(&mut self, monitoring: bool, now: Instant) {
        if !self.in_backpressure {
            self.in_backpressure = true;
            if monitoring {
                self.backpressure_events += 1;
                self.backpressure_started_at = Some(now);
            }
        }
    }

    fn exit_backpressure(&mut self, monitoring: bool, now: Instant) {
        if self.in_backpressure {
            self.in_backpressure = false;
            if monitoring {
                if let Some(started) = self.backpressure_started_at.take() {
                    self.accumulated_backpressure_time += now.saturating_duration_since(started);
                }
            } else {
                self.backpressure_started_at = None;
            }
        }
    }

    /// Use hysteresis (`>= high_watermark` to enter, `<= low_watermark` to exit)
    /// so backpressure state does not flicker when oscillating near one threshold.
    fn update_watermarks(&mut self, config: &BackpressureConfig, now: Instant) {
        let len = self.buffer.len();
        if !self.in_backpressure && len >= config.high_watermark {
            self.enter_backpressure(config.monitoring_enabled, now);
        } else if self.in_backpressure && len <= config.low_watermark {
            self.exit_backpressure(config.monitoring_enabled, now);
        }
    }

    fn snapshot_stats(&self, monitoring: bool) -> BackpressureStats {
        let live_extra = if monitoring {
            self.backpressure_started_at
                .map(|started| Instant::now().saturating_duration_since(started))
                .unwrap_or(Duration::ZERO)
        } else {
            Duration::ZERO
        };

        BackpressureStats {
            points_received: self.points_received,
            points_accepted: self.points_accepted,
            points_dropped: self.points_dropped,
            backpressure_events: self.backpressure_events,
            in_backpressure: self.in_backpressure,
            time_in_backpressure: self.accumulated_backpressure_time + live_extra,
            current_buffer_size: self.buffer.len(),
        }
    }
}

#[derive(Debug)]
struct BackpressureChannel {
    config: BackpressureConfig,
    state: Mutex<SharedBuffer>,
    space_available: Condvar,
}

/// Thread-safe producer handle for sending points into a [`BackpressureStreamingSource`].
#[derive(Clone, Debug)]
pub struct BackpressureSender {
    channel: Arc<BackpressureChannel>,
}

impl BackpressureSender {
    /// Send a single data point, applying the configured backpressure strategy.
    pub fn send(&self, point: DataPoint) -> Result<(), BackpressureError> {
        let mut guard = self.channel.state.lock().unwrap();
        if guard.disconnected {
            return Err(BackpressureError::Disconnected);
        }

        let cfg = &self.channel.config;
        let now = Instant::now();
        if cfg.monitoring_enabled {
            guard.points_received += 1;
        }

        match cfg.strategy {
            BackpressureStrategy::Block => {
                while guard.buffer.len() >= cfg.max_buffer_size && !guard.disconnected {
                    guard.enter_backpressure(cfg.monitoring_enabled, Instant::now());
                    guard = self.channel.space_available.wait(guard).unwrap();
                }
                if guard.disconnected {
                    return Err(BackpressureError::Disconnected);
                }
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, Instant::now());
                Ok(())
            }
            BackpressureStrategy::DropOldest => {
                if guard.buffer.len() >= cfg.max_buffer_size {
                    guard.buffer.pop_front();
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                }
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, now);
                Ok(())
            }
            BackpressureStrategy::DropNewest => {
                if guard.buffer.len() >= cfg.max_buffer_size {
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                    guard.update_watermarks(cfg, now);
                    return Ok(());
                }
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, now);
                Ok(())
            }
            BackpressureStrategy::Fail => {
                if guard.buffer.len() >= cfg.max_buffer_size {
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                    guard.enter_backpressure(cfg.monitoring_enabled, now);
                    return Err(BackpressureError::BufferFull);
                }
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, now);
                Ok(())
            }
            BackpressureStrategy::Sample(rate) => {
                let stride = rate.max(1) as u64;
                let idx = guard.sample_counter;
                guard.sample_counter += 1;

                if idx % stride != 0 {
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                    return Ok(());
                }

                // Still bound the buffer if the consumer stalls completely.
                if guard.buffer.len() >= cfg.max_buffer_size {
                    guard.buffer.pop_front();
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                }
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, now);
                Ok(())
            }
            BackpressureStrategy::Throttle(interval) => {
                let within_window = guard
                    .last_accepted_at
                    .map(|last| now.saturating_duration_since(last) < interval)
                    .unwrap_or(false);

                if within_window {
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                    return Ok(());
                }

                if guard.buffer.len() >= cfg.max_buffer_size {
                    guard.buffer.pop_front();
                    if cfg.monitoring_enabled {
                        guard.points_dropped += 1;
                    }
                }
                guard.last_accepted_at = Some(now);
                guard.buffer.push_back(point);
                if cfg.monitoring_enabled {
                    guard.points_accepted += 1;
                }
                guard.update_watermarks(cfg, now);
                Ok(())
            }
        }
    }

    /// Send a batch of data points, returning how many were accepted into the buffer.
    pub fn send_batch<I>(&self, points: I) -> Result<usize, BackpressureError>
    where
        I: IntoIterator<Item = DataPoint>,
    {
        let mut accepted = 0;
        for point in points {
            let before = self.stats().points_accepted;
            self.send(point)?;
            if self.stats().points_accepted > before || !self.channel.config.monitoring_enabled {
                accepted += 1;
            }
        }
        Ok(accepted)
    }

    /// Return `true` if the source is currently in backpressure state.
    pub fn is_backpressured(&self) -> bool {
        self.channel.state.lock().unwrap().in_backpressure
    }

    /// Return `true` if the receiving source has disconnected.
    pub fn is_disconnected(&self) -> bool {
        self.channel.state.lock().unwrap().disconnected
    }

    /// Snapshot current backpressure statistics.
    pub fn stats(&self) -> BackpressureStats {
        let guard = self.channel.state.lock().unwrap();
        guard.snapshot_stats(self.channel.config.monitoring_enabled)
    }
}

/// Thread-safe streaming [`DataSource`] with configurable backpressure control.
pub struct BackpressureStreamingSource {
    data: Vec<DataPoint>,
    channel: Arc<BackpressureChannel>,
    pending_events: VecDeque<DataSourceEvent>,
    state: DataSourceState,
}

impl BackpressureStreamingSource {
    /// Create a new source and sender pair with default [`BackpressureConfig`].
    pub fn new() -> (Self, BackpressureSender) {
        Self::with_backpressure(BackpressureConfig::default())
    }

    /// Create a new source and sender pair with the given [`BackpressureConfig`].
    pub fn with_backpressure(mut config: BackpressureConfig) -> (Self, BackpressureSender) {
        config.normalize_bounds();
        let channel = Arc::new(BackpressureChannel {
            state: Mutex::new(SharedBuffer::new(config.max_buffer_size)),
            config,
            space_available: Condvar::new(),
        });
        let sender = BackpressureSender {
            channel: Arc::clone(&channel),
        };
        let source = Self {
            data: Vec::new(),
            channel,
            pending_events: VecDeque::new(),
            state: DataSourceState::Connected,
        };
        (source, sender)
    }

    /// Return a snapshot of backpressure statistics.
    pub fn backpressure_stats(&self) -> BackpressureStats {
        let guard = self.channel.state.lock().unwrap();
        guard.snapshot_stats(self.channel.config.monitoring_enabled)
    }

    /// Return the active [`BackpressureConfig`].
    pub fn backpressure_config(&self) -> &BackpressureConfig {
        &self.channel.config
    }

    /// Reset cumulative backpressure counters while preserving current buffer state.
    pub fn reset_stats(&self) {
        let mut guard = self.channel.state.lock().unwrap();
        guard.points_received = 0;
        guard.points_accepted = 0;
        guard.points_dropped = 0;
        guard.backpressure_events = 0;
        guard.accumulated_backpressure_time = Duration::ZERO;
        if guard.in_backpressure {
            guard.backpressure_started_at = Some(Instant::now());
        } else {
            guard.backpressure_started_at = None;
        }
    }

    /// Return a slice of retained data points.
    pub fn data(&self) -> &[DataPoint] {
        &self.data
    }

    /// Return the number of retained data points.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Return `true` if no data points are retained.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    fn trim_to_max(&mut self) {
        let max_points = self.channel.config.source_config.max_points;
        if max_points > 0 && self.data.len() > max_points {
            let excess = self.data.len() - max_points;
            self.data.drain(0..excess);
        }
    }
}

impl Default for BackpressureStreamingSource {
    fn default() -> Self {
        let (source, _) = Self::new();
        source
    }
}

impl Drop for BackpressureStreamingSource {
    fn drop(&mut self) {
        // Wake any producers waiting in BackpressureStrategy::Block so they exit cleanly.
        let mut guard = self.channel.state.lock().unwrap();
        guard.disconnected = true;
        self.channel.space_available.notify_all();
    }
}

impl DataSource for BackpressureStreamingSource {
    fn poll(&mut self) -> DataSourceEvent {
        if let Some(event) = self.pending_events.pop_front() {
            return event;
        }

        if self.state != DataSourceState::Connected {
            return DataSourceEvent::None;
        }

        let drained: Vec<DataPoint> = {
            let mut guard = self.channel.state.lock().unwrap();
            if guard.buffer.is_empty() {
                return DataSourceEvent::None;
            }
            let points: Vec<DataPoint> = guard.buffer.drain(..).collect();
            guard.update_watermarks(&self.channel.config, Instant::now());
            // Notify any producers blocked waiting for buffer space.
            self.channel.space_available.notify_all();
            points
        };

        self.data.extend(drained.clone());
        self.trim_to_max();
        DataSourceEvent::Append(drained)
    }

    fn state(&self) -> DataSourceState {
        self.state
    }

    fn connect(&mut self) {
        {
            let mut guard = self.channel.state.lock().unwrap();
            guard.disconnected = false;
        }
        self.state = DataSourceState::Connected;
        self.pending_events.push_back(DataSourceEvent::Connected);
    }

    fn disconnect(&mut self) {
        {
            let mut guard = self.channel.state.lock().unwrap();
            guard.disconnected = true;
            self.channel.space_available.notify_all();
        }
        self.state = DataSourceState::Disconnected;
        self.pending_events.push_back(DataSourceEvent::Disconnected);
    }

    fn pause(&mut self) {
        self.state = DataSourceState::Paused;
    }

    fn resume(&mut self) {
        self.state = DataSourceState::Connected;
    }

    fn snapshot(&self) -> Vec<DataPoint> {
        self.data.clone()
    }

    fn config(&self) -> &DataSourceConfig {
        &self.channel.config.source_config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_drop_oldest_strategy() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::DropOldest)
            .with_max_buffer_size(3)
            .with_watermarks(1, 2);

        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        for i in 0..5 {
            tx.send(DataPoint::from_y(i as f64)).unwrap();
        }

        let stats = source.backpressure_stats();
        assert_eq!(stats.points_received, 5);
        assert_eq!(stats.points_dropped, 2);
        assert_eq!(stats.current_buffer_size, 3);
        assert!(stats.in_backpressure);

        match source.poll() {
            DataSourceEvent::Append(points) => {
                let ys: Vec<f64> = points.iter().map(|p| p.y).collect();
                assert_eq!(ys, vec![2.0, 3.0, 4.0]);
            }
            other => panic!("expected Append event, got {:?}", other),
        }

        let after_poll = source.backpressure_stats();
        assert_eq!(after_poll.current_buffer_size, 0);
        assert!(!after_poll.in_backpressure);
    }

    #[test]
    fn test_drop_newest_strategy() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::DropNewest)
            .with_max_buffer_size(3)
            .with_watermarks(1, 2);

        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        for i in 0..5 {
            tx.send(DataPoint::from_y(i as f64)).unwrap();
        }

        let stats = source.backpressure_stats();
        assert_eq!(stats.points_received, 5);
        assert_eq!(stats.points_accepted, 3);
        assert_eq!(stats.points_dropped, 2);

        match source.poll() {
            DataSourceEvent::Append(points) => {
                let ys: Vec<f64> = points.iter().map(|p| p.y).collect();
                assert_eq!(ys, vec![0.0, 1.0, 2.0]);
            }
            other => panic!("expected Append event, got {:?}", other),
        }
    }

    #[test]
    fn test_fail_strategy_returns_buffer_full() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Fail)
            .with_max_buffer_size(2)
            .with_watermarks(1, 2);

        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        assert_eq!(tx.send(DataPoint::from_y(1.0)), Ok(()));
        assert_eq!(tx.send(DataPoint::from_y(2.0)), Ok(()));
        assert_eq!(
            tx.send(DataPoint::from_y(3.0)),
            Err(BackpressureError::BufferFull)
        );

        let stats = source.backpressure_stats();
        assert_eq!(stats.points_received, 3);
        assert_eq!(stats.points_accepted, 2);
        assert_eq!(stats.points_dropped, 1);
        assert!(stats.in_backpressure);

        // Draining frees capacity for subsequent sends.
        assert!(matches!(source.poll(), DataSourceEvent::Append(_)));
        assert_eq!(tx.send(DataPoint::from_y(4.0)), Ok(()));
    }

    #[test]
    fn test_sample_strategy_and_zero_clamping() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Sample(3))
            .with_max_buffer_size(10);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        for i in 0..7 {
            tx.send(DataPoint::from_y(i as f64)).unwrap();
        }

        match source.poll() {
            DataSourceEvent::Append(points) => {
                let ys: Vec<f64> = points.iter().map(|p| p.y).collect();
                assert_eq!(ys, vec![0.0, 3.0, 6.0]);
            }
            other => panic!("expected Append event, got {:?}", other),
        }
        assert_eq!(source.backpressure_stats().points_dropped, 4);

        // Sample(0) must clamp to 1 rather than dividing by zero.
        let zero_cfg = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Sample(0))
            .with_max_buffer_size(10);
        let (mut zero_source, zero_tx) = BackpressureStreamingSource::with_backpressure(zero_cfg);
        zero_tx.send(DataPoint::from_y(1.0)).unwrap();
        zero_tx.send(DataPoint::from_y(2.0)).unwrap();
        assert!(matches!(zero_source.poll(), DataSourceEvent::Append(v) if v.len() == 2));
    }

    #[test]
    fn test_throttle_strategy() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Throttle(Duration::from_millis(60)))
            .with_max_buffer_size(10);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        tx.send(DataPoint::from_y(1.0)).unwrap();
        tx.send(DataPoint::from_y(2.0)).unwrap(); // Dropped within window.
        thread::sleep(Duration::from_millis(75));
        tx.send(DataPoint::from_y(3.0)).unwrap();

        match source.poll() {
            DataSourceEvent::Append(points) => {
                let ys: Vec<f64> = points.iter().map(|p| p.y).collect();
                assert_eq!(ys, vec![1.0, 3.0]);
            }
            other => panic!("expected Append event, got {:?}", other),
        }
        assert_eq!(source.backpressure_stats().points_dropped, 1);
    }

    #[test]
    fn test_block_strategy_wakes_on_poll() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Block)
            .with_max_buffer_size(2)
            .with_watermarks(1, 2);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        let handle = thread::spawn(move || {
            for i in 0..5 {
                tx.send(DataPoint::from_y(i as f64)).unwrap();
            }
        });

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.len() < 5 && Instant::now() < deadline {
            if let DataSourceEvent::Append(points) = source.poll() {
                received.extend(points.into_iter().map(|p| p.y));
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }

        handle.join().unwrap();
        assert_eq!(received, vec![0.0, 1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn test_block_strategy_unblocks_on_disconnect() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::Block)
            .with_max_buffer_size(1)
            .with_watermarks(0, 1);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        tx.send(DataPoint::from_y(1.0)).unwrap();

        let handle = thread::spawn(move || tx.send(DataPoint::from_y(2.0)));
        thread::sleep(Duration::from_millis(20));
        source.disconnect();

        assert_eq!(handle.join().unwrap(), Err(BackpressureError::Disconnected));
    }

    #[test]
    fn test_watermark_hysteresis_and_time_tracking() {
        let config = BackpressureConfig::new()
            .with_strategy(BackpressureStrategy::DropOldest)
            .with_max_buffer_size(10)
            .with_watermarks(2, 4);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        // Below high watermark (4): not in backpressure.
        for i in 0..3 {
            tx.send(DataPoint::from_y(i as f64)).unwrap();
        }
        assert!(!tx.is_backpressured());

        // Reaching high watermark (4) enters backpressure.
        tx.send(DataPoint::from_y(3.0)).unwrap();
        assert!(tx.is_backpressured());
        assert_eq!(source.backpressure_stats().backpressure_events, 1);

        thread::sleep(Duration::from_millis(15));
        assert!(source.backpressure_stats().time_in_backpressure >= Duration::from_millis(10));

        // Draining exits backpressure and preserves elapsed time.
        assert!(matches!(source.poll(), DataSourceEvent::Append(_)));
        assert!(!tx.is_backpressured());
        assert!(source.backpressure_stats().time_in_backpressure >= Duration::from_millis(10));
    }

    #[test]
    fn test_pause_prevents_draining_until_resumed() {
        let (mut source, tx) = BackpressureStreamingSource::new();
        source.pause();
        assert_eq!(source.state(), DataSourceState::Paused);

        tx.send(DataPoint::from_y(10.0)).unwrap();
        assert!(matches!(source.poll(), DataSourceEvent::None));
        assert_eq!(source.backpressure_stats().current_buffer_size, 1);

        source.resume();
        assert_eq!(source.state(), DataSourceState::Connected);
        assert!(matches!(source.poll(), DataSourceEvent::Append(v) if v.len() == 1));
    }

    #[test]
    fn test_monitoring_disabled_and_reset_stats() {
        let config = BackpressureConfig::new()
            .with_monitoring(false)
            .with_max_buffer_size(2);
        let (mut source, tx) = BackpressureStreamingSource::with_backpressure(config);

        tx.send(DataPoint::from_y(1.0)).unwrap();
        tx.send(DataPoint::from_y(2.0)).unwrap();
        tx.send(DataPoint::from_y(3.0)).unwrap();

        let stats = source.backpressure_stats();
        assert_eq!(stats.points_received, 0);
        assert_eq!(stats.points_dropped, 0);
        assert_eq!(stats.current_buffer_size, 2);
        assert_eq!(stats.drop_rate(), 0.0);

        source.reset_stats();
        assert!(matches!(source.poll(), DataSourceEvent::Append(v) if v.len() == 2));
    }
}
