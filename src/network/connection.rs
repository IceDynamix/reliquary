use thiserror::Error;
use tracing::{info, instrument, trace, warn};

use crate::network::ConnectionPacket;

/// Payloads up to this size manage the connection, larger ones are KCP segments
const MAX_CONNECTION_PAYLOAD: usize = 20;

/// Returns `None` if the payload is made of KCP segments instead
#[instrument(skip_all, fields(len = payload.len()))]
pub fn parse_connection_packet(
    payload: &[u8],
) -> Result<Option<ConnectionPacket>, ConnectionPacketError> {
    if payload.len() > MAX_CONNECTION_PAYLOAD {
        return Ok(None);
    }

    let packet = match read_u32(payload, 0)? {
        0xFF => {
            info!("handshake requested");
            ConnectionPacket::HandshakeRequested
        }
        404 => {
            warn!("disconnected packet");
            ConnectionPacket::Disconnected
        }
        _ => {
            trace!("handshake established");
            let conv_id = read_u32(payload, 4)?;
            ConnectionPacket::HandshakeEstablished { conv_id }
        }
    };

    Ok(Some(packet))
}

fn read_u32(payload: &[u8], offset: usize) -> Result<u32, ConnectionPacketError> {
    payload
        .get(offset..)
        .and_then(|rest| rest.first_chunk())
        .map(|bytes| u32::from_be_bytes(*bytes))
        .ok_or(ConnectionPacketError::PayloadTooShort)
}

#[derive(Error, Debug)]
pub enum ConnectionPacketError {
    #[error("packet payload too short")]
    PayloadTooShort,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_cut_short_are_rejected() {
        let handshake = [0, 0, 1, 0x45, 0, 0, 0, 7];
        for len in 0..handshake.len() {
            assert!(
                matches!(
                    parse_connection_packet(&handshake[..len]),
                    Err(ConnectionPacketError::PayloadTooShort)
                ),
                "{len} bytes"
            );
        }

        assert!(matches!(
            parse_connection_packet(&handshake),
            Ok(Some(ConnectionPacket::HandshakeEstablished { conv_id: 7 }))
        ));
    }
}
