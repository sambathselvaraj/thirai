use prost::Message;
use thirai_core::{CastError, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const DEFAULT_MEDIA_RECEIVER_APP_ID: &str = "CC1AD845";

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";

const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// CASTV2 protobuf `CastMessage` schema (`cast_channel.proto`).
#[derive(Clone, PartialEq, Message)]
pub struct CastMessage {
    #[prost(int32, required, tag = "1")]
    pub protocol_version: i32,
    #[prost(string, required, tag = "2")]
    pub source_id: String,
    #[prost(string, required, tag = "3")]
    pub destination_id: String,
    #[prost(string, required, tag = "4")]
    pub namespace: String,
    /// 0 = STRING (utf8), 1 = BINARY
    #[prost(int32, required, tag = "5")]
    pub payload_type: i32,
    #[prost(string, optional, tag = "6")]
    pub payload_utf8: Option<String>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub payload_binary: Option<Vec<u8>>,
}

impl CastMessage {
    pub fn json(source: &str, dest: &str, namespace: &str, json: &str) -> Self {
        Self {
            protocol_version: 0, // CASTV2_1_0
            source_id: source.to_string(),
            destination_id: dest.to_string(),
            namespace: namespace.to_string(),
            payload_type: 0,
            payload_utf8: Some(json.to_string()),
            payload_binary: None,
        }
    }

    pub fn encode_frame(&self) -> Vec<u8> {
        let len = self.encoded_len();
        let mut out = Vec::with_capacity(4 + len);
        out.extend_from_slice(&(len as u32).to_be_bytes());
        self.encode(&mut out).expect("vec encode cannot fail");
        out
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, msg: &CastMessage) -> Result<()> {
    let bytes = msg.encode_frame();
    writer
        .write_all(&bytes)
        .await
        .map_err(|e| CastError::Backend {
            backend: "cast".into(),
            message: format!("failed to write CASTV2 frame: {e}"),
        })?;
    writer.flush().await.map_err(|e| CastError::Backend {
        backend: "cast".into(),
        message: format!("failed to flush CASTV2 frame: {e}"),
    })
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<CastMessage> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| CastError::Backend {
            backend: "cast".into(),
            message: format!("failed to read CASTV2 length: {e}"),
        })?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(CastError::Backend {
            backend: "cast".into(),
            message: format!("invalid CASTV2 frame size: {len}"),
        });
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|e| CastError::Backend {
            backend: "cast".into(),
            message: format!("failed to read CASTV2 payload: {e}"),
        })?;
    CastMessage::decode(buf.as_slice()).map_err(|e| CastError::Backend {
        backend: "cast".into(),
        message: format!("invalid CASTV2 protobuf payload: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[tokio::test]
    async fn castv2_frame_roundtrip() {
        let msg = CastMessage::json("sender-0", "receiver-0", NS_HEARTBEAT, r#"{"type":"PING"}"#);
        let frame = msg.encode_frame();
        let mut cursor = std::io::Cursor::new(frame);
        let decoded = read_frame(&mut cursor).await.unwrap();
        assert_eq!(decoded, msg);
    }

    proptest! {
        #[test]
        fn cast_message_roundtrip_arbitrary(
            src in "[a-z0-9-]{1,16}",
            dst in "[a-z0-9-]{1,16}",
            ns in "[a-z0-9:.]{1,32}",
            body in ".*"
        ) {
            let msg = CastMessage::json(&src, &dst, &ns, &body);
            let framed = msg.encode_frame();
            let len = u32::from_be_bytes(framed[..4].try_into().unwrap()) as usize;
            prop_assert_eq!(len + 4, framed.len());
            let decoded = CastMessage::decode(&framed[4..]).unwrap();
            prop_assert_eq!(decoded, msg);
        }
    }
}
