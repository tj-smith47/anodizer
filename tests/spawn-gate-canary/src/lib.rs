//! The spawn gate canary: clippy must report this spawn as a disallowed
//! method.

/// Spawns `true` directly, the call the repository's clippy.toml disallows.
pub fn spawn_directly() -> std::io::Result<std::process::Child> {
    std::process::Command::new("true").spawn()
}
