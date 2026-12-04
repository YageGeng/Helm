//! Noise handshakes for the link between a phone and the computer running
//! Helm.
//!
//! The design follows Antumi's phone link: pairing runs
//! `Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s` with the one-time pairing code as
//! the PSK, and every later connection runs `Noise_XX_25519_ChaChaPoly_BLAKE2s`
//! with both sides pinning the other's static key. The prologue binds the
//! cleartext opening message, so a relay cannot swap the mode or pairing id.

use blake2::{Blake2s256, Digest};
use snow::{Builder, HandshakeState};

/// Pattern used while pairing a new phone.
pub const PAIR_PATTERN: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
/// Pattern used by every connection after pairing.
pub const CONNECT_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
/// Version of the phone link carried in the prologue.
pub const LINK_VERSION: u32 = 1;

/// Errors raised while setting up a handshake.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The Noise library rejected a key, pattern or message.
    #[error("noise handshake failed: {0}")]
    Noise(#[from] snow::Error),
}

/// Which of the two handshakes a connection runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkMode {
    /// First contact: the phone proves it scanned the QR code.
    Pair {
        /// Identifier of the pairing offer shown in the QR code.
        pairing_id: String,
        /// One-time pairing code, mixed in as the PSK.
        psk: [u8; 32],
    },
    /// A phone that is already paired reconnects.
    Connect,
}

impl LinkMode {
    /// Returns the full Noise protocol name for this mode.
    pub fn pattern(&self) -> &'static str {
        match self {
            LinkMode::Pair { .. } => PAIR_PATTERN,
            LinkMode::Connect => CONNECT_PATTERN,
        }
    }

    /// Returns the prologue both sides mix in before the first message.
    pub fn prologue(&self) -> Vec<u8> {
        match self {
            LinkMode::Pair { pairing_id, .. } => {
                format!("helm-mobile/{LINK_VERSION}/pair/{pairing_id}")
                    .into_bytes()
            }
            LinkMode::Connect => {
                format!("helm-mobile/{LINK_VERSION}/connect/").into_bytes()
            }
        }
    }

    /// Builds the handshake state for one side of the link.
    ///
    /// `remote_static` pins the peer's static key when it is already known
    /// (the phone knows the computer's key from the QR code). XX still sends
    /// the key in the handshake, so callers must compare it with
    /// `HandshakeState::get_remote_static` once the handshake ends.
    pub fn handshake(
        &self,
        local_private: &[u8],
        initiator: bool,
    ) -> Result<HandshakeState, LinkError> {
        let prologue = self.prologue();
        let mut builder = Builder::new(self.pattern().parse()?)
            .local_private_key(local_private)?
            .prologue(&prologue)?;
        if let LinkMode::Pair { psk, .. } = self {
            // XXpsk3 mixes the PSK after the third message token.
            builder = builder.psk(3, psk)?;
        }
        let state = if initiator {
            builder.build_initiator()?
        } else {
            builder.build_responder()?
        };
        Ok(state)
    }
}

/// The six-digit code both screens show after a pairing handshake.
///
/// It is derived from the handshake hash, so it only matches on both sides
/// when no one sat between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCode(String);

impl PairingCode {
    /// Derives the code from a finished handshake's hash.
    pub fn from_handshake_hash(handshake_hash: &[u8]) -> Self {
        let digest = Blake2s256::new()
            .chain_update(handshake_hash)
            .chain_update(b"helm-pair-code")
            .finalize();
        // A BLAKE2s digest is 32 bytes, so the first four always exist.
        let head = digest.first_chunk::<4>().copied().unwrap_or_default();
        let value = u32::from_be_bytes(head);
        Self(format!("{:06}", value % 1_000_000))
    }

    /// Returns the code as shown to the user.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a full three-message XX handshake between two states and
    /// returns both finished states.
    fn run_handshake(
        mut initiator: HandshakeState,
        mut responder: HandshakeState,
    ) -> (HandshakeState, HandshakeState) {
        let mut wire = [0u8; 1024];
        let mut payload = [0u8; 1024];
        let len = initiator.write_message(&[], &mut wire).unwrap();
        responder.read_message(&wire[..len], &mut payload).unwrap();
        let len = responder.write_message(&[], &mut wire).unwrap();
        initiator.read_message(&wire[..len], &mut payload).unwrap();
        let len = initiator.write_message(&[], &mut wire).unwrap();
        responder.read_message(&wire[..len], &mut payload).unwrap();
        (initiator, responder)
    }

    #[test]
    fn pairing_handshake_agrees_on_code_and_keys() {
        let builder = Builder::new(PAIR_PATTERN.parse().unwrap());
        let phone = builder.generate_keypair().unwrap();
        let computer = Builder::new(PAIR_PATTERN.parse().unwrap())
            .generate_keypair()
            .unwrap();
        let mode = LinkMode::Pair {
            pairing_id: "offer-1".to_owned(),
            psk: [7; 32],
        };

        let (phone_state, computer_state) = run_handshake(
            mode.handshake(&phone.private, true).unwrap(),
            mode.handshake(&computer.private, false).unwrap(),
        );

        assert_eq!(
            phone_state.get_remote_static(),
            Some(computer.public.as_slice())
        );
        assert_eq!(
            PairingCode::from_handshake_hash(phone_state.get_handshake_hash()),
            PairingCode::from_handshake_hash(
                computer_state.get_handshake_hash()
            ),
        );
    }

    #[test]
    fn pairing_fails_with_a_different_psk() {
        let phone = Builder::new(PAIR_PATTERN.parse().unwrap())
            .generate_keypair()
            .unwrap();
        let computer = Builder::new(PAIR_PATTERN.parse().unwrap())
            .generate_keypair()
            .unwrap();
        let pairing_id = "offer-1".to_owned();
        let phone_mode = LinkMode::Pair {
            pairing_id: pairing_id.clone(),
            psk: [1; 32],
        };
        let computer_mode = LinkMode::Pair {
            pairing_id,
            psk: [2; 32],
        };
        let mut initiator = phone_mode.handshake(&phone.private, true).unwrap();
        let mut responder =
            computer_mode.handshake(&computer.private, false).unwrap();

        let mut wire = [0u8; 1024];
        let mut payload = [0u8; 1024];
        let len = initiator.write_message(&[], &mut wire).unwrap();
        responder.read_message(&wire[..len], &mut payload).unwrap();
        let len = responder.write_message(&[], &mut wire).unwrap();
        initiator.read_message(&wire[..len], &mut payload).unwrap();
        let len = initiator.write_message(&[], &mut wire).unwrap();
        // The PSK is mixed in the third message, so the responder rejects it.
        responder
            .read_message(&wire[..len], &mut payload)
            .expect_err("a different PSK must fail the third message");
    }

    #[test]
    fn pairing_code_is_six_digits() {
        let code = PairingCode::from_handshake_hash(&[0u8; 32]);
        assert_eq!(code.as_str().len(), 6);
        assert!(code.as_str().bytes().all(|byte| byte.is_ascii_digit()));
    }
}
