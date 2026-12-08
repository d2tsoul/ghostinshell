use std::io::{self, BufRead, Write};

use gis_core::tree::Tree;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::frame::{FRAME_MARKER, Frame};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClientMessage {
    Hello {
        protocol: u32,
        client: String,
    },
    Request {
        id: u64,
        action: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
    GetTree {
        id: u64,
    },
    Subscribe,
    Attach {
        tab: u64,
        cols: u16,
        rows: u16,
    },
    Detach {
        tab: u64,
    },
    Resize {
        tab: u64,
        cols: u16,
        rows: u16,
    },
    Rows {
        id: u64,
        tab: u64,
        from: u64,
        count: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonMessage {
    Hello {
        protocol: u32,
        version: String,
        pid: u32,
    },
    Result {
        id: u64,
        #[serde(flatten)]
        outcome: Outcome,
    },
    /// Followed by one frame holding the tab's visible screen.
    Screen { tab: u64 },
    /// Followed by one frame holding the rows. `history` is how many rows
    /// of scrollback the tab held when it answered.
    Rows {
        id: u64,
        tab: u64,
        from: u64,
        count: u64,
        history: u64,
    },
    Exited {
        tab: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<i32>,
    },
    /// The whole tree: at once after `subscribe`, then after each change.
    Tree { tree: Tree },
    /// `socket.access` does not let this client in; the connection ends after it.
    Refused { reason: String },
}

/// A `result` carries exactly one of `ok` or `error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Ok(Value),
    Error(String),
}

/// What one read from a connection gives: a JSON line or a frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming<M> {
    Message(M),
    Frame(Frame),
}

/// Writes `message` as one JSON line.
pub fn write_message<M: Serialize>(writer: &mut impl Write, message: &M) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// Reads the next message or frame; `None` when the peer closed the connection.
pub fn read_incoming<M: DeserializeOwned>(
    reader: &mut impl BufRead,
) -> io::Result<Option<Incoming<M>>> {
    let Some(&first) = reader.fill_buf()?.first() else {
        return Ok(None);
    };
    if first == FRAME_MARKER {
        return Frame::read_from(reader).map(|frame| Some(Incoming::Frame(frame)));
    }
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let message = serde_json::from_str(&line)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(Incoming::Message(message)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn get_tree_parses_and_an_unknown_type_is_named() {
        let message: ClientMessage = serde_json::from_str(r#"{"type":"get-tree","id":3}"#).unwrap();
        assert_eq!(message, ClientMessage::GetTree { id: 3 });

        let err = serde_json::from_str::<ClientMessage>(r#"{"type":"bogus"}"#).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn a_result_holds_ok_or_error() {
        let ok = DaemonMessage::Result {
            id: 1,
            outcome: Outcome::Ok(json!({"tab": 4})),
        };
        let line = serde_json::to_value(&ok).unwrap();
        assert_eq!(line, json!({"type": "result", "id": 1, "ok": {"tab": 4}}));
        assert_eq!(serde_json::from_value::<DaemonMessage>(line).unwrap(), ok);

        let error = DaemonMessage::Result {
            id: 2,
            outcome: Outcome::Error("no tab 9".into()),
        };
        let line = serde_json::to_value(&error).unwrap();
        assert_eq!(
            line,
            json!({"type": "result", "id": 2, "error": "no tab 9"})
        );
        assert_eq!(
            serde_json::from_value::<DaemonMessage>(line).unwrap(),
            error
        );
    }

    #[test]
    fn a_tree_is_written_and_read_back() {
        let mut tree = Tree::new();
        tree.workspace_new();
        let message = DaemonMessage::Tree { tree: tree.clone() };
        let mut wire = Vec::new();
        write_message(&mut wire, &message).unwrap();

        let line: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(line["type"], "tree");
        assert_eq!(line["tree"], serde_json::to_value(&tree).unwrap());
        let read = read_incoming::<DaemonMessage>(&mut wire.as_slice()).unwrap();
        assert_eq!(read, Some(Incoming::Message(message)));
    }

    #[test]
    fn criterion_4_refused_is_written_and_read_back() {
        let message = DaemonMessage::Refused {
            reason: "no".into(),
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &message).unwrap();
        assert_eq!(wire, b"{\"type\":\"refused\",\"reason\":\"no\"}\n");
        let read = read_incoming::<DaemonMessage>(&mut wire.as_slice()).unwrap();
        assert_eq!(read, Some(Incoming::Message(message)));
    }

    #[test]
    fn messages_and_frames_share_one_stream() {
        let mut wire = Vec::new();
        write_message(&mut wire, &ClientMessage::Subscribe).unwrap();
        Frame {
            tab: 2,
            bytes: b"ls\n".to_vec(),
        }
        .write_to(&mut wire)
        .unwrap();
        write_message(&mut wire, &ClientMessage::Detach { tab: 2 }).unwrap();

        let mut reader = wire.as_slice();
        let mut read = || read_incoming::<ClientMessage>(&mut reader).unwrap();
        assert_eq!(read(), Some(Incoming::Message(ClientMessage::Subscribe)));
        assert_eq!(
            read(),
            Some(Incoming::Frame(Frame {
                tab: 2,
                bytes: b"ls\n".to_vec()
            }))
        );
        assert_eq!(
            read(),
            Some(Incoming::Message(ClientMessage::Detach { tab: 2 }))
        );
        assert_eq!(read(), None);
    }
}
