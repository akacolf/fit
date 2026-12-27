//! Dying on purpose, for tests.

/// The steps of a landing, in order. Between any two of them fit may be killed.
/// `FIT_DIE_AT=<step>` makes a debug build stop there as if by `kill -9`: no
/// destructors run, and only the system cleans up. Release builds ignore it.
pub fn step(name: &str) {
    if cfg!(debug_assertions) && std::env::var_os("FIT_DIE_AT").is_some_and(|at| at == name) {
        std::process::exit(137);
    }
}

/// A place where something may go wrong that tests cannot bring about otherwise.
/// `FIT_FAIL_AT=<name>` makes it fail in a debug build.
pub fn may_fail(name: &str) -> std::io::Result<()> {
    if cfg!(debug_assertions) && std::env::var_os("FIT_FAIL_AT").is_some_and(|at| at == name) {
        return Err(std::io::Error::other(format!("{name} failed on purpose")));
    }
    Ok(())
}
