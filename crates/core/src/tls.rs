//! The rustls `CryptoProvider` every TLS path of anodizer uses.
//!
//! The provider is `aws-lc-rs`, rustls's own default: it offers the
//! post-quantum key exchange `X25519MLKEM768`, and `object_store` and
//! octocrab's JWT signing compile it for every release target anyway. No
//! dependency enables `ring`, so the binary holds one provider.
//!
//! Installing it as the process default at startup keeps a TLS client that
//! takes the default (`reqwest`, `object_store`, `hyper-rustls`) working if a
//! later dependency links a second provider: rustls then refuses to choose
//! and [panics] at the first client built without an explicit one.
//!
//! [panics]: https://docs.rs/rustls/0.23/rustls/crypto/struct.CryptoProvider.html#method.install_default

use rustls::crypto::CryptoProvider;

/// The [`CryptoProvider`] to build a rustls config with explicitly.
pub fn crypto_provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Set the process-default rustls [`CryptoProvider`] to [`crypto_provider`].
///
/// Call once, as early as possible, before any TLS handshake. Idempotent and
/// infallible to the caller: a second call (or a prior install, e.g. from a
/// test harness) leaves the existing default in place rather than erroring.
pub fn install_default_crypto_provider() {
    // `install_default` returns `Err` only when a default is already set.
    let _ = crypto_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_provider_offers_the_post_quantum_key_exchange() {
        assert!(
            crypto_provider()
                .kx_groups
                .iter()
                .any(|group| group.name() == rustls::NamedGroup::X25519MLKEM768)
        );
    }
}
