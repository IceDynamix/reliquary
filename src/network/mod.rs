//! Parse network packets transmitted between the game and the server
//!
//! The game talks to its servers over UDP. [`GameSniffer`] takes the payload of each UDP datagram,
//! so whatever wraps it (Ethernet, IP, UDP) has to be removed by the caller, for example with the
//! `etherparse` crate. The datagram's ports tell which way it went, see [`PacketDirection::from_ports`].
//!
//! Payloads are built up in following layers depending on the purpose of the packet:
//!
//! - Packets for connection management ([`GamePacket::Connection`])
//!     - **[`ConnectionPacket`]**, containing events for connection establishment/disconnection
//! - Packets for game commands ([`GamePacket::Commands`])
//!     - **KCP**, handled using [`kcp`]
//!         - The KCP header contains an extra field that needs to be removed
//!           to be compatible with the regular KCP protocol
//!     - **[`GameCommand`]**, encrypted using XOR
//!     - **Protobuf**, payload, needs to be parsed into using the types generated in [`command::proto`]
//!
//! [`GameCommand`]s are encrypted using an XOR-key.
//! One of the first packets sent is a request for a new key from a seed.
//! That key is used for the rest of the packets.
//! This means the recording for packets needs to start before the game starts (train hyperdrive).
//!
//! ## Example
//! ```
//! use reliquary::network::{ConnectionPacket, GamePacket, GameSniffer, PacketDirection};
//!
//! // Source port, destination port and payload of each UDP datagram
//! let datagrams: Vec<(u16, u16, Vec<u8>)> = vec![/**/];
//!
//! let mut sniffer = GameSniffer::new();
//! for (source_port, destination_port, payload) in datagrams {
//!     let Some(direction) = PacketDirection::from_ports(source_port, destination_port) else {
//!         continue; // Not game traffic
//!     };
//!
//!     match sniffer.receive_packet(direction, &payload) {
//!         Ok(packets) => {
//!             for pkt in packets {
//!                 match pkt {
//!                     GamePacket::Connection(ConnectionPacket::Disconnected) => {
//!                         println!("Disconnected!");
//!                         break;
//!                     }
//!                     GamePacket::Commands { conv_id, result: Ok(command) } => {
//!                         println!("[{}] {:?}", conv_id, command.get_command_name());
//!                     }
//!                     _ => {}
//!                 }
//!             }
//!         }
//!         Err(e) => eprintln!("Error: {}", e),
//!     }
//! }
//! ```
//!

use std::collections::{HashMap, VecDeque};
use std::fmt::Write;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use thiserror::Error;
use tracing::{info, info_span, instrument, trace, warn};

use crate::network::command::GameCommand;
use crate::network::command::command_id;
use crate::network::command::proto::PlayerGetTokenScRsp::PlayerGetTokenScRsp;
use crate::network::connection::parse_connection_packet;
use crate::network::crypto::{
    decrypt_command, get_game_version, lookup_initial_key, new_key_from_seed,
};
use crate::network::kcp::KcpSniffer;

pub use crate::network::command::GameCommandError;
pub use crate::network::connection::ConnectionPacketError;
pub use crate::network::kcp::KcpError;

fn bytes_as_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut output, b| {
        let _ = write!(output, "{b:02x}");
        output
    })
}

pub mod command;

mod connection;
mod crypto;
mod kcp;

/// The UDP ports the game's servers use
pub const PORTS: [u16; 2] = [23301, 23302];

#[derive(Error, Debug)]
pub enum NetworkError {
    #[error(transparent)]
    ConnectionPacket(#[from] ConnectionPacketError),
    #[error(transparent)]
    Kcp(#[from] KcpError),
    #[error(transparent)]
    GameCommand(#[from] GameCommandError),
}

/// Top-level packet sent by the game
pub enum GamePacket {
    Connection(ConnectionPacket),
    Commands {
        conv_id: u32,
        result: Result<GameCommand, GameCommandError>,
    },
}

/// Packet for connection management
pub enum ConnectionPacket {
    HandshakeRequested,
    Disconnected,
    HandshakeEstablished { conv_id: u32 },
}

/// Which way a packet went, as seen from the client
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub enum PacketDirection {
    Sent,
    Received,
}

impl PacketDirection {
    /// Tells the direction from the ports of a UDP datagram. `None` if neither is one of the
    /// server's [`PORTS`], which means it isn't game traffic
    pub fn from_ports(source: u16, destination: u16) -> Option<Self> {
        if PORTS.contains(&source) {
            Some(Self::Received)
        } else if PORTS.contains(&destination) {
            Some(Self::Sent)
        } else {
            None
        }
    }
}

/// Per-conversation state for KCP and command handling
struct ConversationSniffer {
    conv_id: u32,
    sent_kcp: KcpSniffer,
    recv_kcp: KcpSniffer,
    key: Option<Vec<u8>>,
    // Commands sent by client that couldn't be decrypted due to a version mismatch.
    // We buffer the raw command bytes and retry after we learn the new session key
    // from PlayerGetTokenScRsp.
    pending_sent: VecDeque<Vec<u8>>,
    // Commands that were successfully retried after setting the new key. These are
    // emitted with the next receive_packet() response.
    deferred_commands: Vec<GameCommand>,
}

impl ConversationSniffer {
    fn new(conv_id: u32) -> Self {
        Self {
            conv_id,
            sent_kcp: KcpSniffer::new(conv_id),
            recv_kcp: KcpSniffer::new(conv_id),
            key: None,
            pending_sent: VecDeque::new(),
            deferred_commands: Vec::new(),
        }
    }

    fn receive_kcp_segment(
        &mut self,
        direction: PacketDirection,
        kcp_seg: &[u8],
        initial_keys: &HashMap<u32, Vec<u8>>,
    ) -> Result<Vec<Result<GameCommand, GameCommandError>>, KcpError> {
        let kcp = match direction {
            PacketDirection::Sent => &mut self.sent_kcp,
            PacketDirection::Received => &mut self.recv_kcp,
        };

        kcp.receive_segments(kcp_seg).map(|segments| {
            segments
                .into_iter()
                .map(|data| self.receive_command(direction, data, initial_keys))
                .collect()
        })
    }

    #[instrument(skip_all, fields(conv_id = self.conv_id, len = data.len()))]
    fn receive_command(
        &mut self,
        direction: PacketDirection,
        mut data: Vec<u8>,
        initial_keys: &HashMap<u32, Vec<u8>>,
    ) -> Result<GameCommand, GameCommandError> {
        // Keep original bytes in case we need to buffer on version mismatch (client-sent only)
        let original_data = if matches!(direction, PacketDirection::Sent) {
            Some(data.clone())
        } else {
            None
        };

        let key = match self.key.as_ref() {
            Some(key) => key,
            None => match lookup_initial_key(initial_keys, get_game_version(&data)) {
                Some(key) => {
                    self.key = Some(key);
                    self.key.as_ref().unwrap()
                }
                None => return Err(GameCommandError::DecryptionKeyMissing),
            },
        };

        decrypt_command(key, &mut data);

        let decrypted_version = get_game_version(&data);
        if decrypted_version != 0 {
            warn!(
                decrypted = decrypted_version,
                "decrypted version does not match expected version"
            );

            // If the client sent this command, we likely used an outdated key.
            // Buffer the original bytes and retry after we get PlayerGetTokenScRsp.
            if let Some(orig) = original_data {
                self.pending_sent.push_back(orig);
            }
            return Err(GameCommandError::VersionMismatch);
        }

        let command = GameCommand::try_new(data)?;

        let span = info_span!("command", ?command);
        let _enter = span.enter();

        info!("received");
        trace!(data = BASE64_STANDARD.encode(&command.proto_data), "data");

        if command.command_id == command_id::PlayerGetTokenScRsp {
            let token_command = command.parse_proto::<PlayerGetTokenScRsp>().unwrap();
            let seed = token_command.secret_key_seed;
            info!(?seed, "setting new session key");
            self.key = Some(new_key_from_seed(seed));

            // Now that we have the new session key, retry any buffered client-sent
            // commands that previously failed with VersionMismatch.
            while let Some(bytes) = self.pending_sent.pop_front() {
                match self.receive_command(PacketDirection::Sent, bytes.clone(), initial_keys) {
                    Ok(cmd) => {
                        // Defer emission to receive_packet so we can include
                        // these in the same output batch.
                        self.deferred_commands.push(cmd);
                    }
                    Err(GameCommandError::VersionMismatch) => {
                        // Still mismatched; push back and stop to avoid a busy loop.
                        // We'll try again when another key update occurs.
                        // (Shouldn't normally happen.)
                        // Re-queue at the front to preserve order for next retry.
                        self.pending_sent.push_front(bytes);
                        break;
                    }
                    Err(e) => {
                        warn!(?e, "failed to retry buffered sent command");
                    }
                }
            }
        }

        Ok(command)
    }

    fn take_deferred_commands(&mut self) -> Vec<GameCommand> {
        std::mem::take(&mut self.deferred_commands)
    }
}

#[derive(Default)]
pub struct GameSniffer {
    conversations: HashMap<u32, ConversationSniffer>,
    initial_keys: HashMap<u32, Vec<u8>>,
}

impl GameSniffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_initial_keys(mut self, initial_keys: HashMap<u32, Vec<u8>>) -> Self {
        self.initial_keys = initial_keys;
        self
    }

    /// Decodes the payload of a UDP datagram, without any of the headers around it.
    ///
    /// `direction` has to be right, as each side of a conversation is decoded on its own.
    #[instrument(skip_all, fields(len = payload.len()))]
    pub fn receive_packet(
        &mut self,
        direction: PacketDirection,
        payload: &[u8],
    ) -> Result<Vec<GamePacket>, NetworkError> {
        if let Some(packet) = parse_connection_packet(payload)? {
            if let ConnectionPacket::HandshakeEstablished { conv_id } = packet {
                info!(conv_id, "handshake established, creating new conversation");
                self.conversations
                    .insert(conv_id, ConversationSniffer::new(conv_id));
            }

            return Ok(vec![GamePacket::Connection(packet)]);
        }

        let conv_id = kcp::validate_kcp_segment(payload)?;

        // Get or create conversation
        let conversation = self
            .conversations
            .entry(conv_id)
            .or_insert_with(|| ConversationSniffer::new(conv_id));

        let mut commands: Vec<GamePacket> = conversation
            .receive_kcp_segment(direction, payload, &self.initial_keys)?
            .into_iter()
            .map(|result| GamePacket::Commands { conv_id, result })
            .collect();

        // Emit any deferred commands from key update
        for cmd in conversation.take_deferred_commands() {
            commands.push(GamePacket::Commands {
                conv_id,
                result: Ok(cmd),
            });
        }

        Ok(commands)
    }
}
