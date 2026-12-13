use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

use crate::input::InputEvent;
use crate::video::VideoFragment;

/// First byte of every datagram.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video = 1,
    Input = 2,
    Control = 3,
}

/// Session control messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    /// Viewer -> host, first message of a session.
    Hello {
        protocol: u16,
        viewer_name: String,
        max_width: u32,
        max_height: u32,
    },
    /// Host -> viewer, describes the stream that follows.
    StreamInfo {
        codec: Codec,
        width: u32,
        height: u32,
        fps: u16,
        display_id: u32,
    },
    /// Viewer -> host, a frame was lost; send an IDR frame as soon as possible.
    RequestKeyframe,
    /// Viewer -> host, periodic receiver report used for bitrate adaptation.
    ReceiverReport {
        received_frames: u32,
        lost_frames: u32,
        avg_decode_us: u32,
    },
    Ping {
        id: u32,
        sent_us: u64,
    },
    Pong {
        id: u32,
        sent_us: u64,
    },
    /// Either direction: clipboard text.
    Clipboard {
        text: String,
    },
    Bye,
    /// Host -> viewer: the session could not be started (e.g. missing permission).
    SessionError {
        message: String,
    },
    // New variants only at the end: older programs then just ignore them.
    /// Viewer -> host, after the stream started: the viewer's program version.
    /// A host with auto-update follows a newer viewer.
    Version {
        version: String,
    },
    /// Host -> viewer: the host installs `version` and restarts; connect again shortly.
    Updating {
        version: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
}

/// A decoded datagram.
#[derive(Debug, Clone, PartialEq)]
pub enum Datagram {
    Video(VideoFragment),
    Input(InputEvent),
    Control(Control),
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("empty datagram")]
    Empty,
    #[error("unknown datagram kind {0}")]
    UnknownKind(u8),
    #[error("truncated video header")]
    Truncated,
    #[error("bad payload: {0}")]
    Postcard(#[from] postcard::Error),
}

impl Datagram {
    pub fn encode(&self) -> Bytes {
        match self {
            Datagram::Video(f) => f.encode(),
            Datagram::Input(ev) => encode_serde(Kind::Input, ev),
            Datagram::Control(c) => encode_serde(Kind::Control, c),
        }
    }

    pub fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        let kind = *buf.first().ok_or(DecodeError::Empty)?;
        match kind {
            k if k == Kind::Video as u8 => Ok(Datagram::Video(VideoFragment::decode(buf)?)),
            k if k == Kind::Input as u8 => Ok(Datagram::Input(postcard::from_bytes(&buf[1..])?)),
            k if k == Kind::Control as u8 => {
                Ok(Datagram::Control(postcard::from_bytes(&buf[1..])?))
            }
            k => Err(DecodeError::UnknownKind(k)),
        }
    }
}

fn encode_serde<T: Serialize>(kind: Kind, value: &T) -> Bytes {
    let mut out = BytesMut::with_capacity(64);
    out.put_u8(kind as u8);
    // Serializing our own enums into a Vec cannot fail.
    let body = postcard::to_stdvec(value).expect("postcard serialization");
    out.extend_from_slice(&body);
    out.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Variants added later keep the indices of the older ones, so old and new
    /// programs still understand each other's existing messages.
    #[test]
    fn older_variants_keep_their_encoding() {
        let bye = Datagram::Control(Control::Bye).encode();
        assert_eq!(&bye[1..], &[7]);
    }

    #[test]
    fn control_roundtrip() {
        let msgs = [
            Control::Hello {
                protocol: 1,
                viewer_name: "MacBook".into(),
                max_width: 3840,
                max_height: 2160,
            },
            Control::RequestKeyframe,
            Control::Ping {
                id: 7,
                sent_us: 123_456,
            },
            Control::SessionError {
                message: "Keine Berechtigung".into(),
            },
            Control::Clipboard {
                text: "Grüße".into(),
            },
            Control::Version {
                version: "0.2.0".into(),
            },
            Control::Updating {
                version: "0.2.0".into(),
            },
        ];
        for m in msgs {
            let d = Datagram::Control(m);
            assert_eq!(Datagram::decode(d.encode()).unwrap(), d);
        }
    }

    #[test]
    fn input_roundtrip() {
        let d = Datagram::Input(InputEvent::Key {
            hid_usage: 0x04,
            down: true,
        });
        assert_eq!(Datagram::decode(d.encode()).unwrap(), d);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Datagram::decode(Bytes::new()).is_err());
        assert!(Datagram::decode(Bytes::from_static(&[99, 1, 2])).is_err());
    }
}
