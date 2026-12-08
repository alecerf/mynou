//! What a running client changes without reopening: its queue, peer and
//! free-space limits, the default transfer policy and the check rate. The
//! manager and listener read them at each turn, so a change closes no
//! transfer and sends no announce of its own.
use super::{ClientMode, DownloadConfig, TransferPolicy};
use std::sync::{
    RwLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

pub(super) struct Tuning {
    max_active: AtomicUsize,
    max_seeding: AtomicUsize,
    max_peers: AtomicUsize,
    min_free_bytes: AtomicU64,
    check_limit_bps: AtomicU64,
    /// The policy of transfers that have none of their own.
    policy: RwLock<TransferPolicy>,
    /// Counts the changes, so that the manager notices one.
    revision: AtomicU64,
}

impl Tuning {
    pub(super) fn new(config: &DownloadConfig, policy: TransferPolicy, mode: &ClientMode) -> Self {
        Self {
            max_active: AtomicUsize::new(config.max_active),
            max_seeding: AtomicUsize::new(config.max_seeding),
            max_peers: AtomicUsize::new(config.max_peers),
            min_free_bytes: AtomicU64::new(config.min_free_bytes),
            check_limit_bps: AtomicU64::new(mode.check_limit_bps),
            policy: RwLock::new(policy),
            revision: AtomicU64::new(0),
        }
    }

    /// Sets `config`'s limits to those in force now.
    pub(super) fn apply_to(&self, config: &mut DownloadConfig) {
        config.max_active = self.max_active.load(Ordering::Acquire);
        config.max_seeding = self.max_seeding.load(Ordering::Acquire);
        config.max_peers = self.max_peers.load(Ordering::Acquire);
        config.min_free_bytes = self.min_free_bytes.load(Ordering::Acquire);
    }

    /// `config` with the limits in force now.
    pub(super) fn current(&self, config: &DownloadConfig) -> DownloadConfig {
        let mut config = config.clone();
        self.apply_to(&mut config);
        config
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(super) fn max_peers(&self) -> usize {
        self.max_peers.load(Ordering::Acquire)
    }

    pub(super) fn check_limit_bps(&self) -> u64 {
        self.check_limit_bps.load(Ordering::Acquire)
    }

    /// The policy of transfers without one of their own.
    pub(super) fn defaults(&self) -> TransferPolicy {
        self.policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Takes the limits of `config`, `policy`, which must be valid, and the
    /// check rate of `mode`.
    pub(super) fn set(&self, config: &DownloadConfig, policy: TransferPolicy, mode: &ClientMode) {
        self.max_active.store(config.max_active, Ordering::Release);
        self.max_seeding
            .store(config.max_seeding, Ordering::Release);
        self.max_peers.store(config.max_peers, Ordering::Release);
        self.min_free_bytes
            .store(config.min_free_bytes, Ordering::Release);
        self.check_limit_bps
            .store(mode.check_limit_bps, Ordering::Release);
        *self.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
}
