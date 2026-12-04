//! Checks `snow` against the cacophony vectors Antumi's phone link was
//! verified with, for the two patterns Helm uses.

use serde::Deserialize;
use snow::{Builder, HandshakeState};

/// One cacophony test vector.
#[derive(Deserialize)]
struct Vector {
    protocol_name: String,
    init_prologue: String,
    init_static: String,
    init_ephemeral: String,
    #[serde(default)]
    init_psks: Vec<String>,
    resp_prologue: String,
    resp_static: String,
    resp_ephemeral: String,
    #[serde(default)]
    resp_psks: Vec<String>,
    handshake_hash: String,
    messages: Vec<Message>,
}

/// One message of a vector: what is sent and what goes on the wire.
#[derive(Deserialize)]
struct Message {
    payload: String,
    ciphertext: String,
}

/// The file holding the vectors.
#[derive(Deserialize)]
struct VectorFile {
    vectors: Vec<Vector>,
}

/// Inputs for building one side of a vector's handshake.
struct Side<'a> {
    pattern: &'a str,
    prologue: &'a [u8],
    static_key: &'a [u8],
    ephemeral: &'a [u8],
    psk: Option<[u8; 32]>,
}

impl Side<'_> {
    /// Builds the handshake state with the vector's fixed keys.
    fn build(&self, initiator: bool) -> HandshakeState {
        let mut builder =
            Builder::new(self.pattern.parse().expect("test setup failed"))
                .local_private_key(self.static_key)
                .expect("test setup failed")
                .prologue(self.prologue)
                .expect("test setup failed")
                .fixed_ephemeral_key_for_testing_only(self.ephemeral);
        if let Some(psk) = &self.psk {
            builder = builder.psk(3, psk).expect("test setup failed");
        }
        if initiator {
            builder.build_initiator().expect("test setup failed")
        } else {
            builder.build_responder().expect("test setup failed")
        }
    }
}

/// Decodes the first PSK of a vector side, if it has one.
fn first_psk(psks: &[String]) -> Option<[u8; 32]> {
    psks.first().map(|psk| {
        hex::decode(psk)
            .expect("test setup failed")
            .try_into()
            .expect("test setup failed")
    })
}

#[test]
fn snow_matches_antumi_vectors() {
    let file: VectorFile =
        serde_json::from_str(include_str!("fixtures/noise-vectors.json"))
            .unwrap();
    assert_eq!(file.vectors.len(), 2);

    for vector in &file.vectors {
        let decode = |value: &str| hex::decode(value).unwrap();
        let (init_prologue, init_static, init_ephemeral) = (
            decode(&vector.init_prologue),
            decode(&vector.init_static),
            decode(&vector.init_ephemeral),
        );
        let (resp_prologue, resp_static, resp_ephemeral) = (
            decode(&vector.resp_prologue),
            decode(&vector.resp_static),
            decode(&vector.resp_ephemeral),
        );
        let mut initiator = Side {
            pattern: &vector.protocol_name,
            prologue: &init_prologue,
            static_key: &init_static,
            ephemeral: &init_ephemeral,
            psk: first_psk(&vector.init_psks),
        }
        .build(true);
        let mut responder = Side {
            pattern: &vector.protocol_name,
            prologue: &resp_prologue,
            static_key: &resp_static,
            ephemeral: &resp_ephemeral,
            psk: first_psk(&vector.resp_psks),
        }
        .build(false);

        let mut wire = vec![0u8; 65535];
        let mut read = vec![0u8; 65535];
        let (handshake, transport) = vector.messages.split_at(3);

        // XX has three handshake messages: initiator, responder, initiator.
        for (index, message) in handshake.iter().enumerate() {
            let (writer, reader) = if index % 2 == 0 {
                (&mut initiator, &mut responder)
            } else {
                (&mut responder, &mut initiator)
            };
            let len = writer
                .write_message(&decode(&message.payload), &mut wire)
                .unwrap();
            assert_eq!(
                hex::encode(&wire[..len]),
                message.ciphertext,
                "{} handshake message {index}",
                vector.protocol_name
            );
            let len = reader.read_message(&wire[..len], &mut read).unwrap();
            assert_eq!(hex::encode(&read[..len]), message.payload);
        }
        assert_eq!(
            hex::encode(initiator.get_handshake_hash()),
            vector.handshake_hash
        );

        let mut initiator = initiator.into_transport_mode().unwrap();
        let mut responder = responder.into_transport_mode().unwrap();
        // Transport messages keep alternating, starting with the responder.
        for (index, message) in transport.iter().enumerate() {
            let (writer, reader) = if index % 2 == 0 {
                (&mut responder, &mut initiator)
            } else {
                (&mut initiator, &mut responder)
            };
            let len = writer
                .write_message(&decode(&message.payload), &mut wire)
                .unwrap();
            assert_eq!(
                hex::encode(&wire[..len]),
                message.ciphertext,
                "{} transport message {index}",
                vector.protocol_name
            );
            let len = reader.read_message(&wire[..len], &mut read).unwrap();
            assert_eq!(hex::encode(&read[..len]), message.payload);
        }
    }
}
