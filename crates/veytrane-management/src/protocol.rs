//! Management request/response contracts and bounded IPC v1 framing.

use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeOwned, MapAccess, Visitor},
};
use serde_json::{Map, Value};
use std::{fmt, io};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use veytrane_transport::operation_id::TaskId;

pub const API_VERSION: u16 = 1;
pub const FRAME_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub api_version: u16,
    pub request_id: String,
    pub timeout_ms: u32,
    pub command: Command,
}

impl Request {
    pub fn new(command: Command) -> Self {
        Self {
            api_version: API_VERSION,
            request_id: format!("{:032x}", rand::random::<u128>()),
            timeout_ms: 30000,
            command,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.api_version != API_VERSION {
            return Err(io::Error::other("api_version_unsupported"));
        }
        if self.request_id.is_empty()
            || self.request_id.len() > 64
            || !self
                .request_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err(io::Error::other("invalid_request_id"));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 30000 {
            return Err(io::Error::other("invalid_timeout"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedtestDirection {
    #[default]
    Both,
    Upload,
    Download,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Status,
    Nearby,
    ConnectAddress {
        peer: String,
        addresses: Vec<std::net::SocketAddr>,
        password: Option<String>,
    },
    Config,
    Tasks {
        #[serde(default)]
        offset: usize,
    },
    Events {
        epoch: String,
        after: u64,
    },
    ConnectionLogs {
        epoch: Option<String>,
        #[serde(default)]
        after: u64,
    },
    Services {
        peer: String,
    },
    Connect {
        peer: String,
        password: Option<String>,
    },
    Disconnect {
        peer: String,
    },
    StartSpeed {
        peer: String,
        direction: SpeedtestDirection,
        seconds: u16,
    },
    StopSpeed {
        peer: String,
        task: TaskId,
    },
    StartForward {
        rule: String,
    },
    StopForward {
        rule: String,
    },
    ApplyConfig {
        expected_revision: u64,
        settings: serde_json::Value,
    },
    TrustVerified {
        expected_revision: u64,
        peer: String,
        generation: u64,
        name: String,
    },
    ConfigureRestart {
        expected_revision: u64,
        settings: serde_json::Value,
    },
    SetPassword {
        expected_revision: u64,
        password: String,
    },
    DiagnosticHistory {
        before: Option<u64>,
    },
    StartDiagnostics {
        seconds: u64,
    },
    StopDiagnostics {},
    Stop,
    #[serde(untagged)]
    File(FileRequest),
}

impl Command {
    pub fn file(command: &impl Serialize) -> io::Result<Self> {
        let fields = serde_json::to_value(command)?;
        serde_json::from_value(fields)
            .map(Self::File)
            .map_err(Into::into)
    }

    pub fn is_query(&self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::Nearby
                | Self::Config
                | Self::Tasks { .. }
                | Self::Events { .. }
                | Self::ConnectionLogs { .. }
                | Self::Services { .. }
                | Self::DiagnosticHistory { .. }
        ) || matches!(self, Self::File(request) if request.method() == "task_location")
    }
}

#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct FileRequest(Map<String, Value>);

impl FileRequest {
    fn method(&self) -> &str {
        self.0["method"].as_str().expect("validated file method")
    }

    pub fn decode<T: DeserializeOwned>(self) -> serde_json::Result<T> {
        serde_json::from_value(Value::Object(self.0))
    }
}

impl<'de> Deserialize<'de> for FileRequest {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileRequestVisitor;

        impl<'de> Visitor<'de> for FileRequestVisitor {
            type Value = FileRequest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a legacy IPC v1 file command")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<FileRequest, A::Error> {
                let mut fields = Map::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate file command field"));
                    }
                }
                match fields.get("method").and_then(Value::as_str) {
                    Some(
                        "send"
                        | "preview_directory"
                        | "pause"
                        | "resume"
                        | "cancel"
                        | "remove_history"
                        | "delete_received_file"
                        | "task_location"
                        | "confirm_directory"
                        | "cancel_directory",
                    ) => Ok(FileRequest(fields)),
                    _ => Err(de::Error::custom("unknown file command method")),
                }
            }
        }

        deserializer.deserialize_map(FileRequestVisitor)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub api_version: u16,
    pub request_id: String,
    pub result: Option<serde_json::Value>,
    pub error: Option<ApiError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

impl Response {
    pub fn ok(id: &str, result: serde_json::Value) -> Self {
        Self {
            api_version: API_VERSION,
            request_id: id.into(),
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: &str, code: &str, message: impl ToString) -> Self {
        Self {
            api_version: API_VERSION,
            request_id: id.into(),
            result: None,
            error: Some(ApiError {
                code: code.into(),
                message: message.to_string().chars().take(4096).collect(),
            }),
        }
    }
}

pub async fn read<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin + ?Sized),
) -> io::Result<T> {
    let length = stream.read_u32().await? as usize;
    if length == 0 || length > FRAME_LIMIT {
        return Err(io::Error::other("IPC frame too large or empty"));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub async fn write<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin + ?Sized),
    value: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > FRAME_LIMIT {
        return Err(io::Error::other("IPC response too large; narrow the query"));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::{Command, Request};
    use serde_json::json;

    #[test]
    fn ipc_v1_file_and_speed_requests_keep_their_wire_shape() {
        let peer = "11111111111111111111111111111111";
        let task = "22222222222222222222222222222222";
        for command in [
            json!({"method": "tasks", "offset": 128}),
            json!({"method": "resume", "peer": peer, "task": task}),
            json!({"method": "start_speed", "peer": peer, "direction": "both", "seconds": 30}),
            json!({"method": "stop_speed", "peer": peer, "task": task}),
        ] {
            let value = json!({
                "api_version": 1,
                "request_id": "baseline-request",
                "timeout_ms": 30000,
                "command": command,
            });
            let request: Request = serde_json::from_value(value.clone()).unwrap();
            request.validate().unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), value);
        }
    }

    #[test]
    fn file_extension_cannot_accept_core_methods_or_duplicate_fields() {
        for command in [
            r#"{"method":"services","peer":"11111111111111111111111111111111","task":"22222222222222222222222222222222"}"#,
            r#"{"method":"missing"}"#,
            r#"{"method":"pause","task":"one","task":"two"}"#,
        ] {
            assert!(
                serde_json::from_str::<Command>(command).is_err(),
                "{command}"
            );
        }
        let location = Command::file(&json!({
            "method": "task_location",
            "task": "22222222222222222222222222222222",
        }))
        .unwrap();
        assert!(location.is_query());
        assert!(Command::file(&json!({"method": "status"})).is_err());
    }

    #[test]
    fn diagnostic_commands_keep_their_wire_shape_and_query_classification() {
        for (command, is_query) in [
            (
                json!({"method": "diagnostic_history", "before": null}),
                true,
            ),
            (json!({"method": "diagnostic_history", "before": 5}), true),
            (json!({"method": "start_diagnostics", "seconds": 30}), false),
            (json!({"method": "stop_diagnostics"}), false),
        ] {
            let parsed: Command = serde_json::from_value(command.clone()).unwrap();
            assert_eq!(parsed.is_query(), is_query);
            assert_eq!(serde_json::to_value(&parsed).unwrap(), command);
        }
        for command in [
            json!({"method": "start_diagnostics", "seconds": 30, "output": "/tmp/trace"}),
            json!({"method": "stop_diagnostics", "seconds": 30}),
        ] {
            assert!(serde_json::from_value::<Command>(command).is_err());
        }
    }
}
