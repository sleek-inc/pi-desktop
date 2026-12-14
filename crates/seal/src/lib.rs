//! End-to-end sealing of relay payloads (M1).
//!
//! Every device holds an X-Wing key pair. A host makes a random AES-256-GCM
//! key per session and wraps it for each trusted device. Payloads carry an
//! algorithm id so the scheme can change without a migration.
