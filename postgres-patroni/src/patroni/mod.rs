//! Patroni runner components
//!
//! This module provides the core functionality for running Patroni:
//! - Configuration parsing from environment
//! - YAML config generation
//! - Health checking
//! - Process monitoring

mod backup_watcher;
pub mod cluster_proof;
mod config;
mod credential_pin;
pub mod etcd_kv;
pub mod etcd_preflight;
mod exit_history;
mod health;
pub mod log_relay;
mod monitoring;
mod page_cache;
pub mod preload;
mod reconcile;
pub mod rest;
pub mod rest_preflight;
mod self_heal;
mod slot_recovery;
pub mod snapshot_pause;
mod yaml;

pub use backup_watcher::{
    spawn as spawn_backup_watcher, spawn_with_mode as spawn_backup_watcher_with_mode, WatcherMode,
};
pub use config::{Config, Credential, RestapiAddressSource};
pub use credential_pin::{
    apply_credential_pin, credential_drift, credentials_from_env_requested, pin_for_boot,
    read_credential_pin, read_credential_pin_copy, read_rotation_journal_copy,
    remove_rotation_journal_copy, sync_credential_pin_copy, write_credential_pin,
    write_rotation_journal_copy, PinOutcome, PinSource, PinnedCredentials,
    CREDENTIAL_PIN_COPY_FILE, CREDENTIAL_PIN_FILE, ROTATION_JOURNAL_COPY_FILE,
    ROTATION_JOURNAL_FILE,
};
pub use health::check_health;
pub use monitoring::{clear_clone_wipe_attempts, clone_wipe_ledger_path, run_monitoring_loop};
pub use reconcile::reconcile_pgbackrest_archive_config;
pub use self_heal::spawn as spawn_self_heal_watcher;
pub use slot_recovery::spawn as spawn_slot_recovery_watcher;
pub use yaml::{generate_patroni_config, update_pg_hba_for_replication};

pub mod scram;
