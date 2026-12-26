//! Tailnet-only HTTP and WebSocket edge for the transport-neutral hub core.
//!
//! The library never starts a listener by itself. The `clipmesh-hub` executable
//! is the explicit deployment boundary that loads a closed configuration and
//! calls [`HubEdge::bind`]. That listener owns both accepted socket addresses
//! and obtains WhoIs before it reads one HTTP byte.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use clipmesh_hub_core::{
    ClearAccepted, ClipContentV1, CoreError, FailureCode as CoreFailureCode, HubCore, PublishInput,
    RetainedClip, SessionEvent, StablePeerId,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use thiserror::Error;
use uuid::{Uuid, Variant, Version};

const PROTOCOL: &str = "clipmesh.v1";
use clipmesh_protocol::files::{FileRequest, FILE_WEBSOCKET_PROTOCOL, MAX_FILE_MESSAGE_BYTES};
const MAX_HEADERS: usize = 16_384;

const SYSTEM_LOCALAPI_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
const LOCALAPI_HOST: &str = "local-tailscaled.sock";
const LOCALAPI_RESPONSE_LIMIT: usize = 131_072;
const PEER_DIRECTORY_CACHE_TTL: Duration = Duration::from_secs(30);
const PEER_DIRECTORY_FAILURE_TTL: Duration = Duration::from_secs(5);
const MAX_PEER_DIRECTORY_ENTRIES: usize = 1_024;

/// The upstream LocalAPI response contract that this adapter supports.
///
/// This is Tailscale v1.100.0 at commit c811bb19bf3b0c89061ac7b7a073f6cd23b504d0.
/// That revision defines `ipnstate.Status` and `apitype.WhoIsResponse` with
/// every top-level field admitted below. A later daemon response must fail
/// closed until the contract is deliberately reviewed again.
pub const TAILSCALE_LOCALAPI_COMPATIBILITY_VERSION: &str = "v1.100.0";
pub const TAILSCALE_LOCALAPI_COMPATIBILITY_REVISION: &str =
    "c811bb19bf3b0c89061ac7b7a073f6cd23b504d0";

/// Concrete owner of the host-local Tailscale daemon socket.
///
/// It has no TCP fallback and deliberately returns only the two values the
/// edge is authorized to consume: local Tailnet addresses and a peer StableID.
#[derive(Clone, Debug)]
pub struct SystemLocalApi {
    socket_path: PathBuf,
}

impl SystemLocalApi {
    pub fn system() -> Self {
        Self {
            socket_path: PathBuf::from(SYSTEM_LOCALAPI_SOCKET),
        }
    }

    /// This constructor exists for process-local daemon simulation only. It
    /// does not create, bind, or activate a listener.
    #[cfg(test)]
    pub fn from_socket_path(path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: path.into(),
        }
    }

    fn self_addresses(&self) -> Result<Vec<IpAddr>, LocalApiError> {
        let value = self.status()?;
        let addresses = value
            .get("TailscaleIPs")
            .and_then(Value::as_array)
            .ok_or(LocalApiError::MalformedResponse)?;
        let mut parsed = Vec::with_capacity(addresses.len());
        for address in addresses {
            parsed.push(
                address
                    .as_str()
                    .and_then(|address| address.parse().ok())
                    .ok_or(LocalApiError::MalformedResponse)?,
            );
        }
        Ok(parsed)
    }

    /// Reads the daemon's current peer map. Tailscale uses public-key strings
    /// as map keys, so the stable identity comes from each PeerStatus `ID`.
    /// Only the daemon-provided DNSName is exposed.
    fn peer_directory(&self) -> Result<Vec<PeerDirectoryEntry>, LocalApiError> {
        let value = self.status()?;
        let object = value.as_object().ok_or(LocalApiError::MalformedResponse)?;
        let peers = match object.get("Peer") {
            None | Some(Value::Null) => None,
            Some(peers) => Some(peers.as_object().ok_or(LocalApiError::MalformedResponse)?),
        };
        if peers.is_some_and(|peers| peers.len() > MAX_PEER_DIRECTORY_ENTRIES) {
            return Err(LocalApiError::MalformedResponse);
        }
        let mut entries = Vec::with_capacity(peers.map_or(0, |peers| peers.len()) + 1);
        if let Some(self_value) = object.get("Self") {
            if let Some(details) = self_value.as_object() {
                if let Some(entry) = Self::parse_peer_directory_entry(details)? {
                    entries.push(entry);
                }
            } else if !self_value.is_null() {
                return Err(LocalApiError::MalformedResponse);
            }
        }
        if let Some(peers) = peers {
            for value in peers.values() {
                let details = value.as_object().ok_or(LocalApiError::MalformedResponse)?;
                if let Some(entry) = Self::parse_peer_directory_entry(details)? {
                    entries.push(entry);
                }
            }
        }
        let mut ids = HashSet::with_capacity(entries.len());
        if entries.iter().any(|entry| !ids.insert(entry.id.clone())) {
            return Err(LocalApiError::MalformedResponse);
        }
        entries.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(entries)
    }

    fn parse_peer_directory_entry(
        details: &serde_json::Map<String, Value>,
    ) -> Result<Option<PeerDirectoryEntry>, LocalApiError> {
        let Some(id) = details.get("ID") else {
            return Ok(None);
        };
        let Some(id) = id.as_str().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let Some(dns_name) = details.get("DNSName") else {
            return Ok(None);
        };
        let Some(dns_name) = dns_name
            .as_str()
            .filter(|name| !name.is_empty() && name.len() <= 512)
            .filter(|name| !name.chars().any(char::is_control))
        else {
            return Ok(None);
        };
        let hostname = dns_name.trim_end_matches('.');
        let display_name = hostname.split('.').next().filter(|name| !name.is_empty());
        let Some(display_name) = display_name else {
            return Ok(None);
        };
        if StablePeerId::from_boundary(id.to_owned()).is_err() {
            return Ok(None);
        }
        Ok(Some(PeerDirectoryEntry {
            id: id.to_owned(),
            display_name: display_name.to_owned(),
        }))
    }

    fn status(&self) -> Result<Value, LocalApiError> {
        let value = self.request("/localapi/v0/status")?;
        let object = value.as_object().ok_or(LocalApiError::MalformedResponse)?;
        if !object.keys().all(|key| {
            matches!(
                key.as_str(),
                "TailscaleIPs"
                    | "BackendState"
                    | "Self"
                    | "Peer"
                    | "User"
                    | "CurrentTailnet"
                    | "Health"
                    | "MagicDNSSuffix"
                    | "CertDomains"
                    | "Version"
                    | "TUN"
                    | "HaveNodeKey"
                    | "AuthURL"
                    | "ExitNodeStatus"
                    | "ExtraRecords"
                    | "ClientVersion"
            )
        }) {
            return Err(LocalApiError::MalformedResponse);
        }
        Ok(value)
    }

    fn who_is(&self, remote: SocketAddr) -> Result<String, LocalApiError> {
        let value = self.request(&format!("/localapi/v0/whois?addr={remote}"))?;
        let object = value.as_object().ok_or(LocalApiError::MalformedResponse)?;
        if !object
            .keys()
            .all(|key| matches!(key.as_str(), "Node" | "UserProfile" | "CapMap"))
        {
            return Err(LocalApiError::MalformedResponse);
        }
        if object
            .get("UserProfile")
            .is_some_and(|value| !value.is_object())
        {
            return Err(LocalApiError::MalformedResponse);
        }
        // `CapMap` is a Go map in the pinned `apitype.WhoIsResponse`, so a peer
        // that carries no capability grant is encoded as JSON `null`, not `{}`.
        // Null is that peer's empty grant set under the same pinned contract,
        // not a later or malformed shape, and it must not cost the peer its
        // identity. Every other field stays pinned; `Node.StableID` below is
        // still what admits the peer.
        if object
            .get("CapMap")
            .is_some_and(|value| !value.is_object() && !value.is_null())
        {
            return Err(LocalApiError::MalformedResponse);
        }
        value
            .get("Node")
            .and_then(Value::as_object)
            .and_then(|node| node.get("StableID"))
            .and_then(Value::as_str)
            .filter(|stable_id| !stable_id.is_empty())
            .map(ToOwned::to_owned)
            .ok_or(LocalApiError::PeerNotFound)
    }

    fn request(&self, target: &str) -> Result<Value, LocalApiError> {
        let mut stream = UnixStream::connect(&self.socket_path).map_err(LocalApiError::from_io)?;
        let timeout = Some(Duration::from_secs(2));
        stream
            .set_read_timeout(timeout)
            .map_err(LocalApiError::from_io)?;
        stream
            .set_write_timeout(timeout)
            .map_err(LocalApiError::from_io)?;
        stream
            .write_all(localapi_request(target).as_bytes())
            .map_err(LocalApiError::from_io)?;
        let mut response = Vec::new();
        stream
            .take((LOCALAPI_RESPONSE_LIMIT + 1) as u64)
            .read_to_end(&mut response)
            .map_err(LocalApiError::from_io)?;
        if response.len() > LOCALAPI_RESPONSE_LIMIT {
            return Err(LocalApiError::MalformedResponse);
        }
        parse_localapi_response(&response)
    }
}

fn localapi_request(target: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: {LOCALAPI_HOST}\r\nConnection: close\r\n\r\n")
}

fn parse_localapi_response(response: &[u8]) -> Result<Value, LocalApiError> {
    let response = std::str::from_utf8(response).map_err(|_| LocalApiError::MalformedResponse)?;
    let (head, encoded_body) = response
        .split_once("\r\n\r\n")
        .ok_or(LocalApiError::MalformedResponse)?;
    let mut lines = head.split("\r\n");
    let status = lines.next().ok_or(LocalApiError::MalformedResponse)?;
    if !status.starts_with("HTTP/1.1 200 ") && !status.starts_with("HTTP/1.0 200 ") {
        return Err(LocalApiError::PeerNotFound);
    }

    let mut transfer_encoding = None;
    let mut content_length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or(LocalApiError::MalformedResponse)?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if transfer_encoding.replace(value).is_some() {
                return Err(LocalApiError::MalformedResponse);
            }
        } else if name.eq_ignore_ascii_case("content-length")
            && content_length.replace(value).is_some()
        {
            return Err(LocalApiError::MalformedResponse);
        }
    }

    let decoded_body;
    let body = if let Some(encoding) = transfer_encoding {
        if content_length.is_some() || !encoding.eq_ignore_ascii_case("chunked") {
            return Err(LocalApiError::MalformedResponse);
        }
        decoded_body = decode_chunked_body(encoded_body.as_bytes())?;
        std::str::from_utf8(&decoded_body).map_err(|_| LocalApiError::MalformedResponse)?
    } else if let Some(length) = content_length {
        let length = length
            .parse::<usize>()
            .map_err(|_| LocalApiError::MalformedResponse)?;
        if encoded_body.len() != length {
            return Err(LocalApiError::MalformedResponse);
        }
        encoded_body
    } else {
        encoded_body
    };

    serde_json::from_str(body).map_err(|_| LocalApiError::MalformedResponse)
}

fn decode_chunked_body(mut encoded: &[u8]) -> Result<Vec<u8>, LocalApiError> {
    let mut decoded = Vec::new();
    loop {
        let (size_line, rest) = split_crlf(encoded)?;
        let size_line =
            std::str::from_utf8(size_line).map_err(|_| LocalApiError::MalformedResponse)?;
        let size = usize::from_str_radix(
            size_line
                .split_once(';')
                .map_or(size_line, |(size, _)| size)
                .trim(),
            16,
        )
        .map_err(|_| LocalApiError::MalformedResponse)?;
        encoded = rest;

        if size == 0 {
            loop {
                let (trailer, rest) = split_crlf(encoded)?;
                encoded = rest;
                if trailer.is_empty() {
                    return if encoded.is_empty() {
                        Ok(decoded)
                    } else {
                        Err(LocalApiError::MalformedResponse)
                    };
                }
                if !trailer.contains(&b':') {
                    return Err(LocalApiError::MalformedResponse);
                }
            }
        }

        let chunk = encoded
            .get(..size)
            .ok_or(LocalApiError::MalformedResponse)?;
        if decoded.len().saturating_add(chunk.len()) > LOCALAPI_RESPONSE_LIMIT {
            return Err(LocalApiError::MalformedResponse);
        }
        decoded.extend_from_slice(chunk);
        encoded = encoded
            .get(size..)
            .and_then(|rest| rest.strip_prefix(b"\r\n"))
            .ok_or(LocalApiError::MalformedResponse)?;
    }
}

fn split_crlf(bytes: &[u8]) -> Result<(&[u8], &[u8]), LocalApiError> {
    let boundary = bytes
        .windows(2)
        .position(|window| window == b"\r\n")
        .ok_or(LocalApiError::MalformedResponse)?;
    Ok((&bytes[..boundary], &bytes[boundary + 2..]))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalApiError {
    Unavailable,
    PermissionDenied,
    PeerNotFound,
    MalformedResponse,
    TimedOut,
}

impl LocalApiError {
    fn from_io(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Self::TimedOut,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            _ => Self::Unavailable,
        }
    }
}

/// A name projection from the host-local Tailscale peer map. The stable ID is
/// the transport identity already present in text history events. The display
/// name is a daemon-provided Tailnet DNS name, never an app-side alias.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerDirectoryEntry {
    pub id: String,
    pub display_name: String,
}

#[derive(Default)]
struct PeerDirectoryCache {
    fetched_at: Option<Instant>,
    retry_after: Option<Instant>,
    entries: Vec<PeerDirectoryEntry>,
}

/// Closed, generic version-1 hub configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgeConfig {
    pub listen_address: SocketAddr,
    pub state_directory: PathBuf,
    pub retention_seconds: u64,
    pub history_max_entries: usize,
    pub max_payload_bytes: usize,
    pub max_connections: usize,
    pub max_connections_per_peer: usize,
    pub publish_tokens_per_minute: u32,
    pub publish_burst: u32,
    pub outbound_queue_messages: usize,
    pub outbound_queue_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    config_version: u8,
    listen_address: String,
    #[serde(default = "system_localapi")]
    tailscale_localapi: String,
    state_directory: String,
    #[serde(default = "default_retention")]
    retention_seconds: u64,
    #[serde(default = "default_history")]
    history_max_entries: usize,
    #[serde(default = "default_payload")]
    max_payload_bytes: usize,
    #[serde(default = "default_connections")]
    max_connections: usize,
    #[serde(default = "default_peer_connections")]
    max_connections_per_peer: usize,
    #[serde(default = "default_publish_tokens")]
    publish_tokens_per_minute: u32,
    #[serde(default = "default_publish_burst")]
    publish_burst: u32,
    #[serde(default = "default_queue_messages")]
    outbound_queue_messages: usize,
    #[serde(default = "default_queue_bytes")]
    outbound_queue_bytes: usize,
}

fn system_localapi() -> String {
    "system".to_owned()
}
fn default_retention() -> u64 {
    604_800
}
fn default_history() -> usize {
    500
}
fn default_payload() -> usize {
    262_144
}
fn default_connections() -> usize {
    64
}
fn default_peer_connections() -> usize {
    2
}
fn default_publish_tokens() -> u32 {
    60
}
fn default_publish_burst() -> u32 {
    10
}
fn default_queue_messages() -> usize {
    64
}
fn default_queue_bytes() -> usize {
    2_097_152
}

impl EdgeConfig {
    pub fn parse_toml(input: &str) -> Result<Self, EdgeError> {
        let raw: RawConfig = toml::from_str(input).map_err(|error| {
            let text = error.to_string();
            if text.contains("unknown field") {
                EdgeError::ConfigUnknownField
            } else if text.contains("missing field") {
                EdgeError::ConfigMissingRequired
            } else {
                EdgeError::ConfigParseFailed
            }
        })?;
        if raw.config_version != 1
            || raw.tailscale_localapi != "system"
            || raw.state_directory.is_empty()
        {
            return Err(EdgeError::ConfigValueInvalid);
        }
        let listen_address = raw
            .listen_address
            .parse()
            .map_err(|_| EdgeError::ConfigValueInvalid)?;
        let config = Self {
            listen_address,
            state_directory: PathBuf::from(raw.state_directory),
            retention_seconds: raw.retention_seconds,
            history_max_entries: raw.history_max_entries,
            max_payload_bytes: raw.max_payload_bytes,
            max_connections: raw.max_connections,
            max_connections_per_peer: raw.max_connections_per_peer,
            publish_tokens_per_minute: raw.publish_tokens_per_minute,
            publish_burst: raw.publish_burst,
            outbound_queue_messages: raw.outbound_queue_messages,
            outbound_queue_bytes: raw.outbound_queue_bytes,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), EdgeError> {
        if self.listen_address.port() == 0
            || self.state_directory.as_os_str().is_empty()
            || !(60..=31_536_000).contains(&self.retention_seconds)
            || !(1..=10_000).contains(&self.history_max_entries)
            || !(1..=1_048_576).contains(&self.max_payload_bytes)
            || !(1..=1024).contains(&self.max_connections)
            || !(1..=8).contains(&self.max_connections_per_peer)
            || self.max_connections_per_peer > self.max_connections
            || !(1..=600).contains(&self.publish_tokens_per_minute)
            || !(1..=100).contains(&self.publish_burst)
            || !(1..=256).contains(&self.outbound_queue_messages)
            || !(self.maximum_message_bytes()..=16_777_216).contains(&self.outbound_queue_bytes)
        {
            return Err(EdgeError::ConfigValueInvalid);
        }
        Ok(())
    }

    pub fn maximum_message_bytes(&self) -> usize {
        4 * self.max_payload_bytes.div_ceil(3) + 4096
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EdgeError {
    ConfigParseFailed,
    ConfigUnknownField,
    ConfigMissingRequired,
    ConfigValueInvalid,
    TailnetBindUnverified,
    TailscaleLocalapiUnavailable,
    TailnetPeerUnverified,
    ConnectionLimitReached,
    RequestRateLimited,
    PublishRateLimited,
    MessageTooLarge,
    MessageRateLimited,
    SlowConsumer,
    HistoryCleared,
    ResumeDeadlineExceeded,
    HeartbeatTimedOut,
    BindFailed,
    ProtocolVersionUnsupported,
    ProtocolSchemaInvalid,
    ResumeRequired,
    ResumeContextIncomplete,
    ResumeCursorWithoutContext,
    CursorAhead,
    SessionContextStale,
    ClearGenerationStale,
    ClearGenerationAhead,
    ClearGenerationExhausted,
    RequestIdConflict,
    MessageIdConflict,
    MessageIdReplay,
    CreatedAtInFuture,
    EventTooOld,
    ContentTypeUnsupported,
    PayloadEmpty,
    PayloadTooLarge,
    PayloadEncodingInvalid,
    PayloadLengthMismatch,
    PayloadHashMismatch,
    HubCursorExhausted,
    AckInvalid,
    StorageUnavailable,
    DatabaseSchemaUnsupported,
    DatabaseIntegrityFailed,
    OutputFailed,
}

impl EdgeError {
    pub fn code(self) -> &'static str {
        match self {
            Self::ConfigParseFailed => "config_parse_failed",
            Self::ConfigUnknownField => "config_unknown_field",
            Self::ConfigMissingRequired => "config_missing_required",
            Self::ConfigValueInvalid => "config_value_invalid",
            Self::TailnetBindUnverified => "tailnet_bind_unverified",
            Self::TailscaleLocalapiUnavailable => "tailscale_localapi_unavailable",
            Self::TailnetPeerUnverified => "tailnet_peer_unverified",
            Self::ConnectionLimitReached => "connection_limit_reached",
            Self::RequestRateLimited => "request_rate_limited",
            Self::PublishRateLimited => "publish_rate_limited",
            Self::MessageTooLarge => "message_too_large",
            Self::MessageRateLimited => "message_rate_limited",
            Self::SlowConsumer => "slow_consumer",
            Self::HistoryCleared => "history_cleared",
            Self::ResumeDeadlineExceeded => "resume_deadline_exceeded",
            Self::HeartbeatTimedOut => "heartbeat_timeout",
            Self::BindFailed => "bind_failed",
            Self::ProtocolVersionUnsupported => "protocol_version_unsupported",
            Self::ProtocolSchemaInvalid => "protocol_schema_invalid",
            Self::ResumeRequired => "resume_required",
            Self::ResumeContextIncomplete => "resume_context_incomplete",
            Self::ResumeCursorWithoutContext => "resume_cursor_without_context",
            Self::CursorAhead => "cursor_ahead",
            Self::SessionContextStale => "session_context_stale",
            Self::ClearGenerationStale => "clear_generation_stale",
            Self::ClearGenerationAhead => "clear_generation_ahead",
            Self::ClearGenerationExhausted => "clear_generation_exhausted",
            Self::RequestIdConflict => "request_id_conflict",
            Self::MessageIdConflict => "message_id_conflict",
            Self::MessageIdReplay => "message_id_replay",
            Self::CreatedAtInFuture => "created_at_in_future",
            Self::EventTooOld => "event_too_old",
            Self::ContentTypeUnsupported => "content_type_unsupported",
            Self::PayloadEmpty => "payload_empty",
            Self::PayloadTooLarge => "payload_too_large",
            Self::PayloadEncodingInvalid => "payload_encoding_invalid",
            Self::PayloadLengthMismatch => "payload_length_mismatch",
            Self::PayloadHashMismatch => "payload_hash_mismatch",
            Self::HubCursorExhausted => "hub_cursor_exhausted",
            Self::AckInvalid => "ack_invalid",
            Self::StorageUnavailable => "storage_unavailable",
            Self::DatabaseSchemaUnsupported => "database_schema_unsupported",
            Self::DatabaseIntegrityFailed => "database_integrity_failed",
            Self::OutputFailed => "storage_unavailable",
        }
    }

    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::TailscaleLocalapiUnavailable
                | Self::TailnetPeerUnverified
                | Self::ConnectionLimitReached
                | Self::RequestRateLimited
                | Self::PublishRateLimited
                | Self::MessageRateLimited
                | Self::SlowConsumer
                | Self::HistoryCleared
                | Self::SessionContextStale
                | Self::ClearGenerationAhead
                | Self::CreatedAtInFuture
                | Self::StorageUnavailable
                | Self::DatabaseIntegrityFailed
        )
    }

    pub fn websocket_close_code(self) -> u16 {
        match self {
            Self::MessageRateLimited | Self::SlowConsumer => 4429,
            Self::ResumeDeadlineExceeded | Self::HeartbeatTimedOut => 4408,
            Self::SessionContextStale
            | Self::ClearGenerationStale
            | Self::ClearGenerationAhead
            | Self::HistoryCleared => 4409,
            Self::TailscaleLocalapiUnavailable
            | Self::StorageUnavailable
            | Self::HubCursorExhausted
            | Self::ClearGenerationExhausted => 4500,
            _ => 4400,
        }
    }
}

#[derive(Debug, Error)]
#[error("clipmesh hub edge failure: {0:?}")]
pub struct EdgeFailure(pub EdgeError);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub header_bytes: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

impl HttpResponse {
    fn error(status: u16, error: EdgeError) -> Self {
        Self {
            status,
            body: format!(
                "{{\"protocol_version\":1,\"error\":{{\"code\":\"{}\",\"retryable\":{}}}}}",
                error.code(),
                error.retryable()
            ),
        }
    }
}

/// Proof that WhoIs has completed for this exact accepted socket.
pub struct AdmittedSocket {
    peer_id: StablePeerId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionHandle {
    pub id: Uuid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpgradeResult {
    Response(HttpResponse),
    Upgraded(SessionHandle),
}

/// A completed decision for one edge-owned accepted socket.
pub enum ServedConnection {
    Rejected(HttpResponse),
    Upgraded {
        session: SessionHandle,
        websocket: WebSocketConnection,
    },
}

#[derive(Default)]
struct Sessions {
    entries: HashMap<Uuid, EdgeSession>,
}

struct EdgeSession {
    files: bool,
    peer_id: StablePeerId,
    opened_at_ms: i64,
    last_activity_ms: i64,
    last_pong_ms: i64,
    awaiting_resume: bool,
    message_window_started_ms: i64,
    message_tokens: u32,
    publish_window_started_ms: i64,
    publish_tokens: u32,
    terminal_error: Option<EdgeError>,
}

#[derive(Default)]
struct Runtime {
    not_ready: Option<EdgeError>,
    connection_attempts: HashMap<StablePeerId, RateBucket>,
    http_requests: HashMap<StablePeerId, RateBucket>,
}

struct RateBucket {
    tokens: u32,
    updated_at_ms: i64,
}

impl RateBucket {
    fn take(&mut self, now_ms: i64, per_minute: u32, burst: u32) -> bool {
        let elapsed_ms = now_ms.saturating_sub(self.updated_at_ms);
        let refill = (elapsed_ms.saturating_mul(i64::from(per_minute)) / 60_000) as u32;
        if refill > 0 {
            let refill_elapsed_ms = i64::from(refill)
                .saturating_mul(60_000)
                .checked_div(i64::from(per_minute))
                .unwrap_or(0);
            let tokens = self.tokens.saturating_add(refill);
            self.tokens = tokens.min(burst);
            // Keep the fractional refill when the bucket is not full. This
            // matters for a 30/minute bucket polled every three seconds:
            // each poll earns 1.5 tokens, not one token with the remaining
            // half silently discarded.
            self.updated_at_ms = if self.tokens == burst {
                now_ms
            } else {
                self.updated_at_ms.saturating_add(refill_elapsed_ms)
            };
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

/// Owns the one configured application listener. It is inert until a caller
/// explicitly invokes [`HubEdge::bind`]; no executable activates it by default.
pub struct HubListener {
    edge: Arc<HubEdge>,
    listener: TcpListener,
}

/// Concrete WebSocket owner. It writes a complete server text frame before a
/// leased core event can be completed, so no caller can retain a payload after
/// the generation seam releases it.
pub struct WebSocketConnection {
    stream: TcpStream,
}

enum InboundFrame {
    Text(String),
    /// A client liveness probe. Answered with a pong carrying the same bytes.
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Debug)]
enum FrameReadFailure {
    Timeout,
    Disconnected,
    Protocol(EdgeError),
}

impl FrameReadFailure {
    fn from_io(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Self::Timeout,
            std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected => Self::Disconnected,
            _ => Self::Protocol(EdgeError::OutputFailed),
        }
    }
}

impl WebSocketConnection {
    fn from_upgraded(stream: TcpStream) -> Self {
        Self { stream }
    }

    fn write_complete_text(&mut self, frame: &str) -> std::io::Result<()> {
        let bytes = frame.as_bytes();
        let mut header = Vec::with_capacity(10);
        header.push(0x81);
        match bytes.len() {
            0..=125 => header.push(bytes.len() as u8),
            126..=65_535 => {
                header.push(126);
                header.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            }
            _ => {
                header.push(127);
                header.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            }
        }
        self.stream.write_all(&header)?;
        self.stream.write_all(bytes)?;
        self.stream.flush()
    }

    fn write_ping(&mut self) -> std::io::Result<()> {
        self.stream.write_all(&[0x89, 0])?;
        self.stream.flush()
    }

    fn write_pong(&mut self, payload: &[u8]) -> std::io::Result<()> {
        // read_complete_frame admits at most 125 control payload bytes.
        self.stream.write_all(&[0x8a, payload.len() as u8])?;
        self.stream.write_all(payload)?;
        self.stream.flush()
    }

    fn write_close(&mut self, error: EdgeError) -> std::io::Result<()> {
        let mut payload = error.websocket_close_code().to_be_bytes().to_vec();
        payload.extend_from_slice(error.code().as_bytes());
        self.stream.write_all(&[0x88, payload.len() as u8])?;
        self.stream.write_all(&payload)?;
        self.stream.flush()
    }

    fn read_complete_frame(
        &mut self,
        maximum_bytes: usize,
    ) -> Result<InboundFrame, FrameReadFailure> {
        let mut header = [0_u8; 2];
        self.stream
            .read_exact(&mut header)
            .map_err(FrameReadFailure::from_io)?;
        if !matches!(header[0], 0x81 | 0x89 | 0x8a | 0x88) || header[1] & 0x80 == 0 {
            return Err(FrameReadFailure::Protocol(EdgeError::ProtocolSchemaInvalid));
        }
        let length = match header[1] & 0x7f {
            value @ 0..=125 => value as usize,
            126 => {
                let mut bytes = [0_u8; 2];
                self.stream
                    .read_exact(&mut bytes)
                    .map_err(FrameReadFailure::from_io)?;
                u16::from_be_bytes(bytes) as usize
            }
            127 => {
                let mut bytes = [0_u8; 8];
                self.stream
                    .read_exact(&mut bytes)
                    .map_err(FrameReadFailure::from_io)?;
                usize::try_from(u64::from_be_bytes(bytes))
                    .map_err(|_| FrameReadFailure::Protocol(EdgeError::MessageTooLarge))?
            }
            _ => unreachable!("WebSocket length uses seven bits"),
        };
        if length > maximum_bytes || (header[0] == 0x89 && length > 125) {
            return Err(FrameReadFailure::Protocol(EdgeError::MessageTooLarge));
        }
        let mut mask = [0_u8; 4];
        self.stream
            .read_exact(&mut mask)
            .map_err(FrameReadFailure::from_io)?;
        let mut payload = vec![0_u8; length];
        self.stream
            .read_exact(&mut payload)
            .map_err(FrameReadFailure::from_io)?;
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % mask.len()];
        }
        match header[0] {
            0x81 => String::from_utf8(payload)
                .map(InboundFrame::Text)
                .map_err(|_| FrameReadFailure::Protocol(EdgeError::ProtocolSchemaInvalid)),
            0x89 => Ok(InboundFrame::Ping(payload)),
            0x8a if payload.is_empty() => Ok(InboundFrame::Pong),
            0x88 => Ok(InboundFrame::Close),
            _ => Err(FrameReadFailure::Protocol(EdgeError::ProtocolSchemaInvalid)),
        }
    }
}

pub struct HubEdge {
    files: Mutex<clipmesh_hub_core::file_store::FileStore>,
    config: EdgeConfig,
    local_api: SystemLocalApi,
    peer_directory: Mutex<PeerDirectoryCache>,
    core: HubCore,
    sessions: Mutex<Sessions>,
    runtime: Mutex<Runtime>,
}

struct SessionCleanupGuard<'a> {
    edge: &'a HubEdge,
    session: SessionHandle,
    armed: bool,
}

impl<'a> SessionCleanupGuard<'a> {
    fn new(edge: &'a HubEdge, session: SessionHandle) -> Self {
        Self {
            edge,
            session,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for SessionCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.edge.close_session(self.session);
        }
    }
}

impl HubEdge {
    /// Validates config and current LocalAPI status before opening hub state.
    /// It does not bind or activate a listener.
    fn prepare(
        config: EdgeConfig,
        local_api: SystemLocalApi,
        database: impl AsRef<Path>,
    ) -> Result<Self, EdgeFailure> {
        config.validate().map_err(EdgeFailure)?;
        let self_addresses = local_api
            .self_addresses()
            .map_err(|_| EdgeFailure(EdgeError::TailscaleLocalapiUnavailable))?;
        if !self_addresses
            .iter()
            .any(|address| *address == config.listen_address.ip())
            || disallowed_bind_ip(config.listen_address.ip())
        {
            return Err(EdgeFailure(EdgeError::TailnetBindUnverified));
        }
        let limits = clipmesh_hub_core::RetentionLimits {
            retention_seconds: config.retention_seconds,
            history_max_entries: config.history_max_entries,
            max_payload_bytes: config.max_payload_bytes,
        };
        let file_database = database.as_ref().with_extension("files.sqlite");
        let core =
            HubCore::open(database, limits).map_err(|error| EdgeFailure(core_error(error)))?;
        let mut files =
            clipmesh_hub_core::file_store::FileStore::open(&file_database, 1024 * 1024 * 1024)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
        files
            .sync_generation(core.clear_generation())
            .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
        Ok(Self {
            files: Mutex::new(files),
            config,
            local_api,
            peer_directory: Mutex::new(PeerDirectoryCache::default()),
            core,
            sessions: Mutex::new(Sessions::default()),
            runtime: Mutex::new(Runtime::default()),
        })
    }

    /// Binds only the LocalAPI-verified configured address and derives both
    /// socket identities internally on every accept.
    pub fn bind(config: EdgeConfig) -> Result<HubListener, EdgeFailure> {
        Self::bind_with_local_api(config, SystemLocalApi::system())
    }

    #[cfg(test)]
    fn bind_for_test(
        config: EdgeConfig,
        local_api: SystemLocalApi,
    ) -> Result<HubListener, EdgeFailure> {
        Self::bind_with_local_api(config, local_api)
    }

    fn bind_with_local_api(
        config: EdgeConfig,
        local_api: SystemLocalApi,
    ) -> Result<HubListener, EdgeFailure> {
        let database = config.state_directory.join("hub.sqlite");
        let edge = Self::prepare(config, local_api, database)?;
        let listener = TcpListener::bind(edge.config.listen_address)
            .map_err(|_| EdgeFailure(EdgeError::BindFailed))?;
        if listener
            .local_addr()
            .map_err(|_| EdgeFailure(EdgeError::BindFailed))?
            != edge.config.listen_address
        {
            return Err(EdgeFailure(EdgeError::BindFailed));
        }
        Ok(HubListener {
            edge: Arc::new(edge),
            listener,
        })
    }

    pub fn config(&self) -> &EdgeConfig {
        &self.config
    }

    /// Calls WhoIs on the peer address observed from an accepted socket.
    fn admit_socket(&self, observed_remote: SocketAddr) -> Result<AdmittedSocket, EdgeFailure> {
        let stable_id = self
            .local_api
            .who_is(observed_remote)
            .map_err(|_| EdgeFailure(EdgeError::TailnetPeerUnverified))?;
        let peer_id = StablePeerId::from_boundary(stable_id)
            .map_err(|_| EdgeFailure(EdgeError::TailnetPeerUnverified))?;
        Ok(AdmittedSocket { peer_id })
    }

    /// Validates an admitted HTTP request in the specified precedence order.
    fn upgrade(&self, admitted: AdmittedSocket, request: &HttpRequest) -> UpgradeResult {
        if let Some(response) = validate_http(request) {
            return UpgradeResult::Response(response);
        }
        let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
        let peer_count = sessions
            .entries
            .values()
            .filter(|session| session.peer_id == admitted.peer_id)
            .count();
        if sessions.entries.len() >= self.config.max_connections
            || peer_count >= self.config.max_connections_per_peer
        {
            return UpgradeResult::Response(HttpResponse::error(
                429,
                EdgeError::ConnectionLimitReached,
            ));
        }
        let hello = self.core.open_session(admitted.peer_id.clone());
        sessions.entries.insert(
            hello.session_id,
            EdgeSession {
                files: request.headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("sec-websocket-protocol")
                        && value == FILE_WEBSOCKET_PROTOCOL
                }),
                peer_id: admitted.peer_id,
                opened_at_ms: 0,
                last_activity_ms: 0,
                last_pong_ms: 0,
                awaiting_resume: true,
                message_window_started_ms: 0,
                message_tokens: 20,
                publish_window_started_ms: 0,
                publish_tokens: self.config.publish_burst,
                terminal_error: None,
            },
        );
        UpgradeResult::Upgraded(SessionHandle {
            id: hello.session_id,
        })
    }

    /// Runs the production WhoIs, HTTP, and WebSocket handshake path for an
    /// already-accepted socket. It calls WhoIs before consuming HTTP bytes and
    /// emits `server_hello` as the first WebSocket text frame.
    fn serve_accepted(
        &self,
        mut stream: TcpStream,
        now_ms: i64,
    ) -> Result<ServedConnection, EdgeFailure> {
        if stream
            .local_addr()
            .map_err(|_| EdgeFailure(EdgeError::TailnetBindUnverified))?
            != self.config.listen_address
        {
            return Err(EdgeFailure(EdgeError::TailnetBindUnverified));
        }
        let observed_remote = stream
            .peer_addr()
            .map_err(|_| EdgeFailure(EdgeError::TailnetPeerUnverified))?;
        let admitted = self.admit_socket(observed_remote)?;
        if !self.consume_connection_attempt(&admitted.peer_id, now_ms) {
            return Err(EdgeFailure(EdgeError::RequestRateLimited));
        }
        let request = read_http_request(&mut stream)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        if !self.consume_http_request(&admitted.peer_id, now_ms) {
            let response = HttpResponse::error(429, EdgeError::RequestRateLimited);
            write_http_response(&mut stream, &response)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            return Ok(ServedConnection::Rejected(response));
        }
        if request.method == "GET" && request.target == "/healthz" {
            let response = self.health();
            write_http_response(&mut stream, &response)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            return Ok(ServedConnection::Rejected(response));
        }
        if request.method == "GET" && request.target == "/readyz" {
            let response = self.readiness();
            write_http_response(&mut stream, &response)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            return Ok(ServedConnection::Rejected(response));
        }
        if let Some(response) = validate_http(&request) {
            write_http_response(&mut stream, &response)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            return Ok(ServedConnection::Rejected(response));
        }
        let path = request
            .target
            .split_once('?')
            .map_or(request.target.as_str(), |(path, _)| path);
        if path == "/v1/source-metadata" {
            let response = match self.require_ready() {
                Ok(()) => self.source_metadata_response(now_ms),
                Err(EdgeFailure(error)) => Err(EdgeFailure(error)),
            };
            let response = match response {
                Ok(response) => response,
                Err(EdgeFailure(error)) => HttpResponse::error(503, error),
            };
            write_http_response(&mut stream, &response)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            return Ok(ServedConnection::Rejected(response));
        }
        self.require_ready()?;
        let session = match self.upgrade(admitted, &request) {
            UpgradeResult::Upgraded(session) => session,
            UpgradeResult::Response(response) => {
                write_http_response(&mut stream, &response)
                    .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                return Ok(ServedConnection::Rejected(response));
            }
        };
        let cleanup = SessionCleanupGuard::new(self, session);
        let key = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
            .map(|(_, value)| value.as_str())
            .ok_or(EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        let files = self
            .sessions
            .lock()
            .expect("edge sessions lock poisoned")
            .entries
            .get(&session.id)
            .expect("session just inserted")
            .files;
        write_upgrade_response(
            &mut stream,
            key,
            if files {
                FILE_WEBSOCKET_PROTOCOL
            } else {
                PROTOCOL
            },
        )
        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
        let mut websocket = WebSocketConnection::from_upgraded(stream);
        if !files {
            websocket
                .write_complete_text(&self.server_hello(session, now_ms)?)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
        }
        let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
        let entry = sessions
            .entries
            .get_mut(&session.id)
            .expect("session just inserted");
        entry.opened_at_ms = now_ms;
        entry.last_activity_ms = now_ms;
        entry.last_pong_ms = now_ms;
        if files {
            entry.awaiting_resume = false;
        }
        drop(sessions);
        cleanup.disarm();
        Ok(ServedConnection::Upgraded { session, websocket })
    }

    pub fn server_hello(&self, session: SessionHandle, now_ms: i64) -> Result<String, EdgeFailure> {
        let peer = self.session_peer(session.id)?;
        let limits = self.core.limits();
        Ok(json!({"protocol_version": 1, "type": "server_hello", "session_id": session.id.to_string(), "self_peer_id": peer.as_boundary_value(), "history_epoch": self.core.history_epoch().to_string(), "clear_generation": self.core.clear_generation().to_string(), "newest_cursor": self.core.newest_cursor().map(|value| value.to_string()), "server_time_ms": now_ms, "limits": {"max_payload_bytes": limits.max_payload_bytes, "retention_seconds": limits.retention_seconds, "history_max_entries": limits.history_max_entries, "max_clock_skew_ms": 120000, "max_websocket_message_bytes": self.config.maximum_message_bytes()}}).to_string())
    }

    /// Parses and applies one complete WebSocket text message. The caller must
    /// reject binary or invalid UTF-8 frames before this method.
    pub fn handle_text(
        &self,
        session: SessionHandle,
        text: &str,
        now_ms: i64,
    ) -> Result<(), EdgeFailure> {
        self.require_ready()?;
        if text.len() > self.config.maximum_message_bytes() {
            return Err(EdgeFailure(EdgeError::MessageTooLarge));
        }
        let value: Value = serde_json::from_str(text)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        if kind != "resume"
            && self
                .sessions
                .lock()
                .expect("edge sessions lock poisoned")
                .entries
                .get(&session.id)
                .ok_or(EdgeFailure(EdgeError::SessionContextStale))?
                .awaiting_resume
        {
            return Err(EdgeFailure(EdgeError::ResumeRequired));
        }
        self.consume_message_token(session.id, now_ms, kind == "publish")?;
        {
            let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
            let entry = sessions
                .entries
                .get_mut(&session.id)
                .ok_or(EdgeFailure(EdgeError::SessionContextStale))?;
            if entry.opened_at_ms == 0 {
                entry.opened_at_ms = now_ms;
                entry.last_pong_ms = now_ms;
            }
            entry.last_activity_ms = now_ms;
        }
        let result = match kind {
            "resume" => self.handle_resume(session.id, text, now_ms),
            "publish" => self.handle_publish(session.id, text, now_ms),
            "ack" => self.handle_ack(session.id, text),
            "clear_history" => self.handle_clear(session.id, text),
            _ => Err(EdgeFailure(EdgeError::ProtocolSchemaInvalid)),
        };
        result?;
        if kind == "resume" {
            self.sessions
                .lock()
                .expect("edge sessions lock poisoned")
                .entries
                .get_mut(&session.id)
                .ok_or(EdgeFailure(EdgeError::SessionContextStale))?
                .awaiting_resume = false;
        }
        self.close_slow_consumers()?;
        Ok(())
    }

    /// Holds the core lease through JSON serialization and the complete output
    /// operation. A clear cannot commit between its generation check and write.
    pub fn write_next_event(
        &self,
        session: SessionHandle,
        output: &mut WebSocketConnection,
    ) -> Result<bool, EdgeFailure> {
        let history_epoch = self.core.history_epoch();
        let Some(lease) = self
            .core
            .lease_next_session_event(session.id)
            .map_err(|error| EdgeFailure(core_error(error)))?
        else {
            return Ok(false);
        };
        let resume_complete = matches!(lease.event(), SessionEvent::ResumeComplete(_));
        let clear_notice = matches!(lease.event(), SessionEvent::ClearNotice(_));
        let frame = event_frame(lease.event(), history_epoch);
        output
            .write_complete_text(&frame)
            .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
        lease.complete();
        if resume_complete {
            self.core
                .complete_resume(session.id)
                .map_err(|error| EdgeFailure(core_error(error)))?;
        }
        if clear_notice {
            self.close_session(session)?;
            return Err(EdgeFailure(EdgeError::HistoryCleared));
        }
        Ok(true)
    }

    /// Reads one complete client WebSocket text frame through the concrete
    /// socket owner, then applies protocol admission before any mutation.
    pub fn read_websocket_text(
        &self,
        session: SessionHandle,
        websocket: &mut WebSocketConnection,
        now_ms: i64,
    ) -> Result<(), EdgeFailure> {
        let InboundFrame::Text(text) = websocket
            .read_complete_frame(self.config.maximum_message_bytes())
            .map_err(|failure| {
                EdgeFailure(match failure {
                    FrameReadFailure::Protocol(error) => error,
                    FrameReadFailure::Timeout | FrameReadFailure::Disconnected => {
                        EdgeError::OutputFailed
                    }
                })
            })?
        else {
            return Err(EdgeFailure(EdgeError::ProtocolSchemaInvalid));
        };
        self.handle_text(session, &text, now_ms)
    }

    pub fn close_session(&self, session: SessionHandle) -> Result<(), EdgeFailure> {
        self.sessions
            .lock()
            .expect("edge sessions lock poisoned")
            .entries
            .remove(&session.id);
        self.core
            .close_session(session.id)
            .map_err(|error| EdgeFailure(core_error(error)))
    }

    /// Enforces the fixed resume and heartbeat deadlines. The owner must stop
    /// the TCP transport after a returned error; state is closed here first.
    pub fn tick(&self, session: SessionHandle, now_ms: i64) -> Result<(), EdgeFailure> {
        let failure = {
            let sessions = self.sessions.lock().expect("edge sessions lock poisoned");
            let entry = sessions
                .entries
                .get(&session.id)
                .ok_or(EdgeFailure(EdgeError::SessionContextStale))?;
            if entry.opened_at_ms != 0
                && entry.awaiting_resume
                && now_ms.saturating_sub(entry.opened_at_ms) > 5_000
            {
                Some(EdgeError::ResumeDeadlineExceeded)
            } else {
                None
            }
        };
        if let Some(failure) = failure {
            self.close_session(session)?;
            return Err(EdgeFailure(failure));
        }
        Ok(())
    }

    /// Records a received WebSocket pong; bytes themselves are not retained.
    pub fn note_pong(&self, session: SessionHandle, now_ms: i64) -> Result<(), EdgeFailure> {
        let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
        let entry = sessions
            .entries
            .get_mut(&session.id)
            .ok_or(EdgeFailure(EdgeError::SessionContextStale))?;
        entry.last_pong_ms = now_ms;
        entry.last_activity_ms = now_ms;
        Ok(())
    }

    pub fn health(&self) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: "{\"status\":\"ok\"}".to_owned(),
        }
    }

    /// Returns the bounded, cached Tailnet peer directory for an admitted
    /// HTTP caller. The cache avoids a LocalAPI round trip for every history
    /// row while allowing renamed or newly joined peers to appear promptly.
    fn cached_peer_directory(&self) -> Result<Vec<PeerDirectoryEntry>, EdgeFailure> {
        {
            let cache = self
                .peer_directory
                .lock()
                .expect("peer directory cache lock poisoned");
            if cache
                .fetched_at
                .is_some_and(|fetched_at| fetched_at.elapsed() < PEER_DIRECTORY_CACHE_TTL)
            {
                return Ok(cache.entries.clone());
            }
            if cache
                .retry_after
                .is_some_and(|retry_after| retry_after > Instant::now())
            {
                return Err(EdgeFailure(EdgeError::TailscaleLocalapiUnavailable));
            }
        }
        let entries = match self.local_api.peer_directory() {
            Ok(entries) => entries,
            Err(_) => {
                self.peer_directory
                    .lock()
                    .expect("peer directory cache lock poisoned")
                    .retry_after = Some(Instant::now() + PEER_DIRECTORY_FAILURE_TTL);
                return Err(EdgeFailure(EdgeError::TailscaleLocalapiUnavailable));
            }
        };
        let mut cache = self
            .peer_directory
            .lock()
            .expect("peer directory cache lock poisoned");
        cache.entries = entries.clone();
        cache.fetched_at = Some(Instant::now());
        cache.retry_after = None;
        Ok(entries)
    }

    fn source_metadata_response(&self, now_ms: i64) -> Result<HttpResponse, EdgeFailure> {
        let text_sources = self
            .core
            .retained_source_peer_ids(now_ms)
            .map_err(|error| EdgeFailure(core_error(error)))?;
        let file_sources = {
            let files = self.files.lock().expect("file store lock poisoned");
            files
                .history_with_sources(now_ms)
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?
        };
        let mut source_ids = text_sources
            .iter()
            .map(|source| source.as_boundary_value().to_owned())
            .collect::<HashSet<_>>();
        source_ids.extend(
            file_sources
                .iter()
                .map(|source| source.source_peer_id.clone()),
        );
        let peers = self
            .cached_peer_directory()?
            .into_iter()
            .filter(|peer| source_ids.contains(&peer.id))
            .collect::<Vec<_>>();
        Ok(HttpResponse {
            status: 200,
            body: json!({
                "protocol_version": 1,
                "type": "source_metadata",
                "peers": peers.iter().map(|peer| json!({
                    "id": peer.id,
                    "display_name": peer.display_name,
                })).collect::<Vec<_>>(),
                "file_sources": file_sources.iter().map(|clip| json!({
                    "clip_id": clip.clip_id.to_string(),
                    "source_peer_id": clip.source_peer_id,
                })).collect::<Vec<_>>(),
            })
            .to_string(),
        })
    }

    pub fn poll_localapi(&self) {
        let loss = match self.local_api.self_addresses() {
            Ok(addresses) if addresses.contains(&self.config.listen_address.ip()) => None,
            Ok(_) | Err(_) => Some(EdgeError::TailscaleLocalapiUnavailable),
        };
        self.runtime
            .lock()
            .expect("edge runtime lock poisoned")
            .not_ready = loss;
    }

    pub fn readiness(&self) -> HttpResponse {
        match self.readiness_reason() {
            None => HttpResponse {
                status: 200,
                body: "{\"status\":\"ready\",\"protocol_version\":1}".to_owned(),
            },
            Some(reason) => HttpResponse {
                status: 503,
                body: format!(
                    "{{\"status\":\"not_ready\",\"reason_code\":\"{}\"}}",
                    reason.code()
                ),
            },
        }
    }

    fn readiness_reason(&self) -> Option<EdgeError> {
        let runtime_reason = self
            .runtime
            .lock()
            .expect("edge runtime lock poisoned")
            .not_ready;
        runtime_reason.or_else(|| self.core.readiness_failure().map(core_failure_code))
    }

    fn session_peer(&self, session_id: Uuid) -> Result<StablePeerId, EdgeFailure> {
        self.sessions
            .lock()
            .expect("edge sessions lock poisoned")
            .entries
            .get(&session_id)
            .map(|session| session.peer_id.clone())
            .ok_or(EdgeFailure(EdgeError::SessionContextStale))
    }

    fn require_ready(&self) -> Result<(), EdgeFailure> {
        self.readiness_reason()
            .map_or(Ok(()), |reason| Err(EdgeFailure(reason)))
    }

    fn consume_message_token(
        &self,
        session_id: Uuid,
        now_ms: i64,
        publish: bool,
    ) -> Result<(), EdgeFailure> {
        let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
        let session = sessions
            .entries
            .get_mut(&session_id)
            .ok_or(EdgeFailure(EdgeError::SessionContextStale))?;
        let elapsed_ms = now_ms.saturating_sub(session.message_window_started_ms);
        // File messages carry bounded chunks, not independent clipboard
        // publications. Permit 16 MiB/s while retaining the publish bucket.
        let (per_minute, burst) = if session.files {
            (3840, 128)
        } else {
            (120, 20)
        };
        let message_refill = (elapsed_ms.saturating_mul(per_minute) / 60_000) as u32;
        if message_refill > 0 {
            session.message_window_started_ms = now_ms;
            session.message_tokens = session
                .message_tokens
                .saturating_add(message_refill)
                .min(burst);
        }
        if session.message_tokens == 0 {
            return Err(EdgeFailure(EdgeError::MessageRateLimited));
        }
        session.message_tokens -= 1;
        if publish {
            let elapsed_ms = now_ms.saturating_sub(session.publish_window_started_ms);
            let refill = (elapsed_ms.saturating_mul(self.config.publish_tokens_per_minute as i64)
                / 60_000) as u32;
            if refill > 0 {
                session.publish_window_started_ms = now_ms;
                session.publish_tokens = session
                    .publish_tokens
                    .saturating_add(refill)
                    .min(self.config.publish_burst);
            }
            if session.publish_tokens == 0 {
                return Err(EdgeFailure(EdgeError::PublishRateLimited));
            }
            session.publish_tokens -= 1;
        }
        Ok(())
    }

    fn consume_connection_attempt(&self, peer_id: &StablePeerId, now_ms: i64) -> bool {
        let mut runtime = self.runtime.lock().expect("edge runtime lock poisoned");
        runtime
            .connection_attempts
            .entry(peer_id.clone())
            .or_insert(RateBucket {
                tokens: 10,
                updated_at_ms: now_ms,
            })
            .take(now_ms, 30, 10)
    }

    fn consume_http_request(&self, peer_id: &StablePeerId, now_ms: i64) -> bool {
        let mut runtime = self.runtime.lock().expect("edge runtime lock poisoned");
        runtime
            .http_requests
            .entry(peer_id.clone())
            .or_insert(RateBucket {
                tokens: 20,
                updated_at_ms: now_ms,
            })
            .take(now_ms, 120, 20)
    }

    fn close_slow_consumers(&self) -> Result<(), EdgeFailure> {
        let session_ids: Vec<_> = self
            .sessions
            .lock()
            .expect("edge sessions lock poisoned")
            .entries
            .keys()
            .copied()
            .collect();
        let over_limit: Vec<_> = session_ids
            .into_iter()
            .filter_map(|id| {
                let metrics = self.core.session_queue_metrics(id).ok()?;
                (metrics.events > self.config.outbound_queue_messages
                    || metrics.wire_upper_bound_bytes > self.config.outbound_queue_bytes)
                    .then_some(id)
            })
            .collect();
        let mut sessions = self.sessions.lock().expect("edge sessions lock poisoned");
        for id in over_limit {
            if let Some(session) = sessions.entries.get_mut(&id) {
                session.terminal_error = Some(EdgeError::SlowConsumer);
            }
        }
        // A recipient is closed after its queue crosses a bound. A completed
        // publisher never receives that recipient's failure: its transaction
        // and acknowledgement are already committed at the core seam.
        Ok(())
    }

    fn take_terminal_error(
        &self,
        session: SessionHandle,
    ) -> Result<Option<EdgeError>, EdgeFailure> {
        self.sessions
            .lock()
            .expect("edge sessions lock poisoned")
            .entries
            .get_mut(&session.id)
            .map(|entry| entry.terminal_error.take())
            .ok_or(EdgeFailure(EdgeError::SessionContextStale))
    }

    fn handle_resume(&self, session_id: Uuid, text: &str, now_ms: i64) -> Result<(), EdgeFailure> {
        let input: ResumeInput = serde_json::from_str(text)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        require_version(input.protocol_version)?;
        let epoch = input.known_history_epoch.map(parse_uuid).transpose()?;
        let generation = input.known_clear_generation.map(parse_u64).transpose()?;
        let cursor = input.after_cursor.map(parse_u64).transpose()?;
        self.core
            .begin_resume(session_id, epoch, generation, cursor, now_ms)
            .map(|_| ())
            .map_err(|error| EdgeFailure(core_error(error)))
    }

    fn handle_publish(&self, session_id: Uuid, text: &str, now_ms: i64) -> Result<(), EdgeFailure> {
        let input: PublishMessage = serde_json::from_str(text)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        require_version(input.protocol_version)?;
        let event = input.event;
        let clear_generation = parse_u64(event.clear_generation)?;
        // Classify the scalar identity before inspecting the opaque content
        // fields.  In particular, a retired message ID remains a replay even
        // when a peer retries it with an unreadable payload.
        let message_id = parse_uuid(event.message_id)?;
        self.core
            .preflight_publish(session_id, clear_generation, message_id, now_ms)
            .map_err(|error| EdgeFailure(core_error(error)))?;
        let content = ClipContentV1::from_wire(
            &event.content_type,
            &event.payload_b64,
            event.payload_bytes,
            &event.content_sha256,
            self.config.max_payload_bytes,
        )
        .map_err(|error| EdgeFailure(core_error(error.into())))?;
        self.core
            .publish(
                session_id,
                PublishInput {
                    message_id,
                    clear_generation,
                    created_at_ms: event.created_at_ms,
                    content,
                },
                now_ms,
            )
            .map(|_| ())
            .map_err(|error| EdgeFailure(core_error(error)))
    }

    fn handle_ack(&self, session_id: Uuid, text: &str) -> Result<(), EdgeFailure> {
        let input: AckInput = serde_json::from_str(text)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        require_version(input.protocol_version)?;
        self.core
            .acknowledge(
                session_id,
                parse_uuid(input.history_epoch)?,
                parse_u64(input.clear_generation)?,
                parse_u64(input.cursor)?,
            )
            .map_err(|error| EdgeFailure(core_error(error)))
    }

    fn handle_clear(&self, session_id: Uuid, text: &str) -> Result<(), EdgeFailure> {
        let input: ClearInput = serde_json::from_str(text)
            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
        require_version(input.protocol_version)?;
        // Serialize clear with file responses, including their socket writes.
        let mut files = self.files.lock().expect("file store lock poisoned");
        self.core
            .clear_history(
                session_id,
                parse_uuid(input.request_id)?,
                parse_u64(input.expected_clear_generation)?,
            )
            .map(|_: ClearAccepted| ())
            .map_err(|error| EdgeFailure(core_error(error)))?;
        files
            .sync_generation(self.core.clear_generation())
            .map_err(|_| EdgeFailure(EdgeError::OutputFailed))
    }
}

impl HubListener {
    /// Accepts one socket from the listener this value owns. Neither the local
    /// address nor the WhoIs input can be supplied by a caller.
    pub fn accept_once(&self, now_ms: i64) -> Result<ServedConnection, EdgeFailure> {
        let (stream, _) = self
            .listener
            .accept()
            .map_err(|_| EdgeFailure(EdgeError::BindFailed))?;
        self.edge.serve_accepted(stream, now_ms)
    }

    /// Runs the production listener. Accepted sockets receive independent
    /// session workers, while this owner continues admission and the periodic
    /// LocalAPI readiness probe.
    pub fn serve(&self) -> Result<(), EdgeFailure> {
        self.serve_until(Duration::from_secs(60), || true)
    }

    fn serve_until(
        &self,
        probe_interval: Duration,
        mut keep_running: impl FnMut() -> bool,
    ) -> Result<(), EdgeFailure> {
        self.listener
            .set_nonblocking(true)
            .map_err(|_| EdgeFailure(EdgeError::BindFailed))?;
        let mut last_probe = Instant::now();
        while keep_running() {
            if last_probe.elapsed() >= probe_interval {
                self.edge.poll_localapi();
                self.edge
                    .files
                    .lock()
                    .expect("file store lock poisoned")
                    .expire(unix_ms()?)
                    .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                last_probe = Instant::now();
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let edge = Arc::clone(&self.edge);
                    thread::Builder::new()
                        .name("clipmesh-hub-session".to_owned())
                        .spawn(move || {
                            let _ = serve_socket(&edge, stream);
                        })
                        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return Err(EdgeFailure(EdgeError::BindFailed)),
            }
        }
        Ok(())
    }

    /// Owns the post-upgrade session lifecycle: output drain, ping interval,
    /// LocalAPI probe, text admission, failure frame, and close frame.
    pub fn accept_and_serve(&self) -> Result<(), EdgeFailure> {
        let (stream, _) = self
            .listener
            .accept()
            .map_err(|_| EdgeFailure(EdgeError::BindFailed))?;
        serve_socket(&self.edge, stream)
    }
}

fn serve_socket(edge: &HubEdge, stream: TcpStream) -> Result<(), EdgeFailure> {
    let started = unix_ms()?;
    let ServedConnection::Upgraded {
        session,
        mut websocket,
    } = edge.serve_accepted(stream, started)?
    else {
        return Ok(());
    };
    let _cleanup = SessionCleanupGuard::new(edge, session);
    let files = edge
        .sessions
        .lock()
        .expect("edge sessions lock poisoned")
        .entries
        .get(&session.id)
        .expect("session just inserted")
        .files;
    websocket
        .stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
    let mut last_outbound = Instant::now();
    let mut last_probe = Instant::now();
    let mut ping_sent = None;
    loop {
        let now_ms = unix_ms()?;
        if let Some(error) = edge.take_terminal_error(session)? {
            return close_with(edge, session, &mut websocket, error, None);
        }
        if let Err(EdgeFailure(error)) = edge.tick(session, now_ms) {
            return close_with(edge, session, &mut websocket, error, None);
        }
        if last_probe.elapsed() >= Duration::from_secs(60) {
            edge.poll_localapi();
            last_probe = Instant::now();
            if let Err(EdgeFailure(error)) = edge.require_ready() {
                return close_with(edge, session, &mut websocket, error, None);
            }
        }
        if !files {
            loop {
                match edge.write_next_event(session, &mut websocket) {
                    Ok(true) => {
                        last_outbound = Instant::now();
                        ping_sent = None;
                    }
                    Ok(false) => break,
                    Err(EdgeFailure(error)) => {
                        return close_with(edge, session, &mut websocket, error, None)
                    }
                }
            }
        }
        if last_outbound.elapsed() >= Duration::from_secs(30) && ping_sent.is_none() {
            websocket
                .write_ping()
                .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
            ping_sent = Some(Instant::now());
            last_outbound = Instant::now();
        }
        if ping_sent.is_some_and(|at| at.elapsed() >= Duration::from_secs(10)) {
            return close_with(
                edge,
                session,
                &mut websocket,
                EdgeError::HeartbeatTimedOut,
                None,
            );
        }
        match websocket.read_complete_frame(if files {
            MAX_FILE_MESSAGE_BYTES
        } else {
            edge.config.maximum_message_bytes()
        }) {
            Ok(InboundFrame::Text(text)) => {
                if files {
                    edge.require_ready()?;
                    let request = FileRequest::decode(text.as_bytes())
                        .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
                    if let Err(EdgeFailure(error)) = edge.consume_message_token(
                        session.id,
                        now_ms,
                        matches!(request, FileRequest::Publish { .. }),
                    ) {
                        if !matches!(
                            error,
                            EdgeError::MessageRateLimited | EdgeError::PublishRateLimited
                        ) {
                            return Err(EdgeFailure(error));
                        }
                        // Rejected before dispatch: retrying this exact request
                        // cannot duplicate a begin or publish operation.
                        let request_value: Value = serde_json::from_str(&text)
                            .map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
                        websocket
                            .write_complete_text(
                                &json!({"type":"rejected",
                            "request_id":request_value["request_id"], "code":"rate_limited"})
                                .to_string(),
                            )
                            .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                        last_outbound = Instant::now();
                        continue;
                    }
                    let peer = edge.session_peer(session.id)?;
                    let expires = now_ms.saturating_add(
                        (edge.config.retention_seconds as i64).saturating_mul(1000),
                    );
                    let mut file_store = edge.files.lock().expect("file store lock poisoned");
                    file_store
                        .sync_generation(edge.core.clear_generation())
                        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                    let reply =
                        file_store.handle(peer.as_boundary_value(), request, now_ms, expires);
                    let encoded = serde_json::to_string(&reply)
                        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                    websocket
                        .write_complete_text(&encoded)
                        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                    last_outbound = Instant::now();
                    continue;
                }
                if let Err(EdgeFailure(error)) = edge.handle_text(session, &text, now_ms) {
                    websocket
                        .write_complete_text(&websocket_failure_frame(Some(&text), error))
                        .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                    if websocket_failure_closes(error) {
                        let _ = websocket.write_close(error);
                        let _ = edge.close_session(session);
                        return Err(EdgeFailure(error));
                    }
                }
            }
            Ok(InboundFrame::Ping(payload)) => {
                websocket
                    .write_pong(&payload)
                    .map_err(|_| EdgeFailure(EdgeError::OutputFailed))?;
                last_outbound = Instant::now();
            }
            Ok(InboundFrame::Pong) => {
                edge.note_pong(session, now_ms)?;
                ping_sent = None;
            }
            Ok(InboundFrame::Close) => {
                edge.close_session(session)?;
                return Ok(());
            }
            Err(FrameReadFailure::Timeout) => continue,
            Err(FrameReadFailure::Disconnected) => {
                edge.close_session(session)?;
                return Ok(());
            }
            Err(FrameReadFailure::Protocol(error)) => {
                return close_with(edge, session, &mut websocket, error, None)
            }
        }
    }
}

fn close_with(
    edge: &HubEdge,
    session: SessionHandle,
    websocket: &mut WebSocketConnection,
    error: EdgeError,
    input: Option<&str>,
) -> Result<(), EdgeFailure> {
    let _ = websocket.write_complete_text(&websocket_failure_frame(input, error));
    let _ = websocket.write_close(error);
    let _ = edge.close_session(session);
    Err(EdgeFailure(error))
}

fn websocket_failure_frame(input: Option<&str>, error: EdgeError) -> String {
    let value = input.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let canonical_uuid = |candidate: Option<&str>| {
        candidate
            .and_then(|candidate| parse_uuid(candidate.to_owned()).ok())
            .map(|parsed| parsed.to_string())
    };
    match value.as_ref().and_then(|value| value.get("type")).and_then(Value::as_str) {
        Some("publish") => json!({
            "protocol_version": 1,
            "type": "publish_rejected",
            "message_id": canonical_uuid(value.as_ref().and_then(|value| value.pointer("/event/message_id")).and_then(Value::as_str)),
            "code": error.code(), "retryable": error.retryable()
        }).to_string(),
        Some("clear_history") => json!({
            "protocol_version": 1,
            "type": "clear_rejected",
            "request_id": canonical_uuid(value.as_ref().and_then(|value| value.get("request_id")).and_then(Value::as_str)),
            "code": error.code(), "retryable": error.retryable()
        }).to_string(),
        _ => json!({"protocol_version": 1, "type": "error", "code": error.code(), "retryable": error.retryable()}).to_string(),
    }
}

fn websocket_failure_closes(error: EdgeError) -> bool {
    matches!(
        error,
        EdgeError::TailscaleLocalapiUnavailable
            | EdgeError::TailnetPeerUnverified
            | EdgeError::MessageTooLarge
            | EdgeError::MessageRateLimited
            | EdgeError::ProtocolVersionUnsupported
            | EdgeError::ProtocolSchemaInvalid
            | EdgeError::ResumeRequired
            | EdgeError::ResumeDeadlineExceeded
            | EdgeError::ResumeContextIncomplete
            | EdgeError::ResumeCursorWithoutContext
            | EdgeError::CursorAhead
            | EdgeError::SessionContextStale
            | EdgeError::AckInvalid
            | EdgeError::StorageUnavailable
            | EdgeError::DatabaseIntegrityFailed
            | EdgeError::OutputFailed
            | EdgeError::HistoryCleared
            | EdgeError::SlowConsumer
            | EdgeError::HeartbeatTimedOut
    )
}

fn unix_ms() -> Result<i64, EdgeFailure> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| EdgeFailure(EdgeError::StorageUnavailable))
        .and_then(|duration| {
            i64::try_from(duration.as_millis())
                .map_err(|_| EdgeFailure(EdgeError::StorageUnavailable))
        })
}

fn disallowed_bind_ip(ip: IpAddr) -> bool {
    #[cfg(test)]
    if ip.is_loopback() {
        return false;
    }
    match ip {
        IpAddr::V4(address) => {
            let octets = address.octets();
            !(octets[0] == 100 && (64..=127).contains(&octets[1]))
        }
        IpAddr::V6(address) => {
            let segments = address.segments();
            segments[..3] != [0xfd7a, 0x115c, 0xa1e0]
        }
    }
}

fn validate_http(request: &HttpRequest) -> Option<HttpResponse> {
    if request.header_bytes > MAX_HEADERS {
        return Some(
            HttpResponse::error(431, EdgeError::ConfigValueInvalid)
                .with_code("request_headers_too_large", false),
        );
    }
    let path = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    let metadata = path == "/v1/source-metadata";
    if path != "/v1/stream" && !metadata {
        return Some(
            HttpResponse::error(404, EdgeError::ConfigValueInvalid)
                .with_code("http_path_not_found", false),
        );
    }
    if request.method != "GET" {
        return Some(
            HttpResponse::error(405, EdgeError::ConfigValueInvalid)
                .with_code("http_method_not_allowed", false),
        );
    }
    if request.target.contains('?') || request.target.contains('@') {
        return Some(
            HttpResponse::error(403, EdgeError::ConfigValueInvalid)
                .with_code("client_identity_claim_forbidden", false),
        );
    }
    if request.headers.iter().any(|(name, _)| {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "authorization" | "x-forwarded-for" | "forwarded"
        ) || name.to_ascii_lowercase().starts_with("x-clipmesh-")
    }) {
        return Some(
            HttpResponse::error(403, EdgeError::ConfigValueInvalid)
                .with_code("client_identity_claim_forbidden", false),
        );
    }
    if metadata {
        if request.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("upgrade")
                || name.eq_ignore_ascii_case("sec-websocket-version")
                || name.eq_ignore_ascii_case("sec-websocket-key")
                || name.eq_ignore_ascii_case("sec-websocket-protocol")
                || (name.eq_ignore_ascii_case("connection")
                    && value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("upgrade")))
        }) {
            return Some(HttpResponse::error(
                400,
                EdgeError::ProtocolVersionUnsupported,
            ));
        }
        return None;
    }
    let protocols: Vec<_> = request
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-protocol"))
        .collect();
    if protocols.len() != 1
        || (protocols[0].1 != PROTOCOL && protocols[0].1 != FILE_WEBSOCKET_PROTOCOL)
    {
        return Some(HttpResponse::error(
            400,
            EdgeError::ProtocolVersionUnsupported,
        ));
    }
    let header = |expected: &str| {
        request
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(expected))
            .collect::<Vec<_>>()
    };
    let upgrades = header("upgrade");
    let connections = header("connection");
    let versions = header("sec-websocket-version");
    let keys = header("sec-websocket-key");
    let connection_upgrade = connections.iter().any(|(_, value)| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    });
    if upgrades.len() != 1
        || !upgrades[0].1.eq_ignore_ascii_case("websocket")
        || !connection_upgrade
        || versions.len() != 1
        || versions[0].1 != "13"
        || keys.len() != 1
        || keys[0].1.is_empty()
    {
        return Some(HttpResponse::error(
            400,
            EdgeError::ProtocolVersionUnsupported,
        ));
    }
    None
}

fn read_http_request(stream: &mut TcpStream) -> std::io::Result<HttpRequest> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while raw.len() <= MAX_HEADERS {
        stream.read_exact(&mut byte)?;
        raw.push(byte[0]);
        if raw.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let header_bytes = raw.len();
    let text = std::str::from_utf8(&raw)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let mut lines = text.trim_end_matches("\r\n").split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let mut parts = request_line.split_ascii_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    let target = parts
        .next()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
    if parts.next().is_none() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
    }
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Ok(HttpRequest {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        header_bytes,
    })
}

fn write_http_response(stream: &mut TcpStream, response: &HttpResponse) -> std::io::Result<()> {
    let status = match response.status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        status,
        response.body.len(),
        response.body
    )?;
    stream.flush()
}

fn write_upgrade_response(
    stream: &mut TcpStream,
    key: &str,
    protocol: &str,
) -> std::io::Result<()> {
    let mut digest = Sha1::new();
    digest.update(key.as_bytes());
    digest.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = STANDARD.encode(digest.finalize());
    write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Protocol: {protocol}\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    )?;
    stream.flush()
}

trait HttpCode {
    fn with_code(self, code: &'static str, retryable: bool) -> Self;
}
impl HttpCode for HttpResponse {
    fn with_code(mut self, code: &'static str, retryable: bool) -> Self {
        self.body = format!("{{\"protocol_version\":1,\"error\":{{\"code\":\"{code}\",\"retryable\":{retryable}}}}}");
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeInput {
    protocol_version: u64,
    #[serde(rename = "type")]
    _kind: String,
    known_history_epoch: Option<String>,
    known_clear_generation: Option<String>,
    after_cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishMessage {
    protocol_version: u64,
    #[serde(rename = "type")]
    _kind: String,
    event: PublishEvent,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishEvent {
    message_id: String,
    clear_generation: String,
    created_at_ms: i64,
    content_type: String,
    payload_bytes: usize,
    content_sha256: String,
    payload_b64: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckInput {
    protocol_version: u64,
    #[serde(rename = "type")]
    _kind: String,
    history_epoch: String,
    clear_generation: String,
    cursor: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClearInput {
    protocol_version: u64,
    #[serde(rename = "type")]
    _kind: String,
    request_id: String,
    expected_clear_generation: String,
}

fn require_version(version: u64) -> Result<(), EdgeFailure> {
    if version == 1 {
        Ok(())
    } else {
        Err(EdgeFailure(EdgeError::ProtocolVersionUnsupported))
    }
}
fn parse_uuid(value: String) -> Result<Uuid, EdgeFailure> {
    let parsed =
        Uuid::parse_str(&value).map_err(|_| EdgeFailure(EdgeError::ProtocolSchemaInvalid))?;
    if parsed.to_string() != value
        || parsed.get_version() != Some(Version::Random)
        || parsed.get_variant() != Variant::RFC4122
    {
        Err(EdgeFailure(EdgeError::ProtocolSchemaInvalid))
    } else {
        Ok(parsed)
    }
}
fn parse_u64(value: String) -> Result<u64, EdgeFailure> {
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(EdgeFailure(EdgeError::ProtocolSchemaInvalid));
    }
    value
        .parse()
        .ok()
        .filter(|value: &u64| *value > 0)
        .ok_or(EdgeFailure(EdgeError::ProtocolSchemaInvalid))
}

fn core_error(error: CoreError) -> EdgeError {
    match error {
        CoreError::Failure(code) => core_failure_code(code),
    }
}

fn core_failure_code(code: CoreFailureCode) -> EdgeError {
    match code {
        CoreFailureCode::ConfigValueInvalid => EdgeError::ConfigValueInvalid,
        CoreFailureCode::TailnetPeerUnverified => EdgeError::TailnetPeerUnverified,
        CoreFailureCode::DatabaseSchemaUnsupported => EdgeError::DatabaseSchemaUnsupported,
        CoreFailureCode::DatabaseIntegrityFailed => EdgeError::DatabaseIntegrityFailed,
        CoreFailureCode::StorageUnavailable => EdgeError::StorageUnavailable,
        CoreFailureCode::SessionContextStale => EdgeError::SessionContextStale,
        CoreFailureCode::ResumeContextIncomplete => EdgeError::ResumeContextIncomplete,
        CoreFailureCode::ResumeCursorWithoutContext => EdgeError::ResumeCursorWithoutContext,
        CoreFailureCode::CursorAhead => EdgeError::CursorAhead,
        CoreFailureCode::ClearGenerationStale => EdgeError::ClearGenerationStale,
        CoreFailureCode::ClearGenerationAhead => EdgeError::ClearGenerationAhead,
        CoreFailureCode::ClearGenerationExhausted => EdgeError::ClearGenerationExhausted,
        CoreFailureCode::RequestIdConflict => EdgeError::RequestIdConflict,
        CoreFailureCode::MessageIdConflict => EdgeError::MessageIdConflict,
        CoreFailureCode::MessageIdReplay => EdgeError::MessageIdReplay,
        CoreFailureCode::CreatedAtInFuture => EdgeError::CreatedAtInFuture,
        CoreFailureCode::EventTooOld => EdgeError::EventTooOld,
        CoreFailureCode::ContentTypeUnsupported => EdgeError::ContentTypeUnsupported,
        CoreFailureCode::PayloadEmpty => EdgeError::PayloadEmpty,
        CoreFailureCode::PayloadTooLarge => EdgeError::PayloadTooLarge,
        CoreFailureCode::PayloadEncodingInvalid => EdgeError::PayloadEncodingInvalid,
        CoreFailureCode::PayloadLengthMismatch => EdgeError::PayloadLengthMismatch,
        CoreFailureCode::PayloadHashMismatch => EdgeError::PayloadHashMismatch,
        CoreFailureCode::HubCursorExhausted => EdgeError::HubCursorExhausted,
        CoreFailureCode::AckInvalid => EdgeError::AckInvalid,
    }
}

fn event_frame(event: &SessionEvent, history_epoch: Uuid) -> String {
    let content = |clip: &RetainedClip| {
        let wire = clip.content.to_wire();
        json!({"message_id":clip.message_id.to_string(),"clear_generation":clip.clear_generation.to_string(),"created_at_ms":clip.created_at_ms,"content_type":wire.content_type,"payload_bytes":wire.payload_bytes,"content_sha256":wire.content_sha256,"payload_b64":wire.payload_b64})
    };
    match event {
        SessionEvent::ResumeStarted(value) => json!({"protocol_version":1,"type":"resume_started","history_epoch":value.history_epoch.to_string(),"clear_generation":value.clear_generation.to_string(),"status":resume_status(value.status),"requested_after_cursor":value.requested_after_cursor.map(|v|v.to_string()),"boundary_cursor":value.boundary_cursor.map(|v|v.to_string()),"lost_through_cursor":value.lost_through_cursor.map(|v|v.to_string())}).to_string(),
        SessionEvent::ResumeClip(clip) | SessionEvent::Live(clip) => json!({"protocol_version":1,"type":"event","history_epoch":history_epoch.to_string(),"clear_generation":clip.clear_generation.to_string(),"cursor":clip.cursor.to_string(),"delivery":if matches!(event, SessionEvent::ResumeClip(_)) {"resume"} else {"live"},"accepted_at_ms":clip.accepted_at_ms,"expires_at_ms":clip.expires_at_ms,"source_peer_id":clip.source_peer_id.as_boundary_value(),"event":content(clip)}).to_string(),
        SessionEvent::ResumeComplete(value) => json!({"protocol_version":1,"type":"resume_complete","history_epoch":value.history_epoch.to_string(),"clear_generation":value.clear_generation.to_string(),"boundary_cursor":value.boundary_cursor.map(|v|v.to_string())}).to_string(),
        SessionEvent::PublishAccepted(value) => json!({"protocol_version":1,"type":"publish_accepted","message_id":value.message_id.to_string(),"cursor":value.cursor.to_string(),"expires_at_ms":value.expires_at_ms,"duplicate":value.duplicate}).to_string(),
        SessionEvent::ClearAccepted(value) => json!({"protocol_version":1,"type":"clear_accepted","request_id":value.request_id.to_string(),"clear_generation":value.clear_generation.to_string(),"cleared_through_cursor":value.cleared_through_cursor.map(|v|v.to_string()),"duplicate":value.duplicate}).to_string(),
        SessionEvent::ClearNotice(value) => json!({"protocol_version":1,"type":"clear_notice","request_id":value.request_id.to_string(),"clear_generation":value.clear_generation.to_string(),"cleared_through_cursor":value.cleared_through_cursor.map(|v|v.to_string())}).to_string(),
    }
}

fn resume_status(status: clipmesh_hub_core::ResumeStatus) -> &'static str {
    match status {
        clipmesh_hub_core::ResumeStatus::Fresh => "fresh",
        clipmesh_hub_core::ResumeStatus::Complete => "complete",
        clipmesh_hub_core::ResumeStatus::Gap => "gap",
        clipmesh_hub_core::ResumeStatus::EpochChanged => "epoch_changed",
        clipmesh_hub_core::ResumeStatus::GenerationChanged => "generation_changed",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        os::unix::net::UnixListener,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        thread,
        time::Duration,
    };

    use super::*;
    use rusqlite::{params, Connection};
    use tempfile::tempdir;

    const NOW: i64 = 1_700_000_000_000;
    const LOCALAPI_COMPATIBILITY_CONTRACT: &str =
        include_str!("../tests/fixtures/r3-localapi-compatibility-v1.json");
    const LOCALAPI_HTTP_FRAMING_FIXTURE: &str =
        include_str!("../tests/fixtures/localapi-http-framing-v1.json");

    fn compatibility_contract() -> Value {
        serde_json::from_str(LOCALAPI_COMPATIBILITY_CONTRACT).unwrap()
    }

    fn http_framing_fixture() -> Value {
        serde_json::from_str(LOCALAPI_HTTP_FRAMING_FIXTURE).unwrap()
    }

    #[derive(Clone)]
    struct LocalApiSimulator {
        state: Arc<Mutex<SimState>>,
        _directory: Arc<tempfile::TempDir>,
    }

    struct SimState {
        available: bool,
        peer: Option<&'static str>,
        address: IpAddr,
        documented_shape: bool,
        malformed_whois_shape: bool,
        null_capability_map: bool,
        requests: Vec<String>,
    }

    impl LocalApiSimulator {
        fn admitted() -> Self {
            let directory = Arc::new(tempdir().unwrap());
            let path = directory.path().join("tailscaled.sock");
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let state = Arc::new(Mutex::new(SimState {
                available: true,
                peer: Some("peer-reserved-example"),
                address: "100.64.0.7".parse().unwrap(),
                documented_shape: false,
                malformed_whois_shape: false,
                null_capability_map: false,
                requests: Vec::new(),
            }));
            let server_state = Arc::clone(&state);
            let server_directory = Arc::clone(&directory);
            thread::spawn(move || loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut request = [0_u8; 1024];
                        let size = stream.read(&mut request).unwrap();
                        let request = String::from_utf8_lossy(&request[..size]);
                        let target = request.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let (status, body) = {
                            let mut state = server_state.lock().unwrap();
                            state.requests.push(target.clone());
                            if !state.available {
                                (503, "{}".to_owned())
                            } else if target.starts_with("/localapi/v0/status") {
                                let body = if state.documented_shape {
                                    let mut contract = compatibility_contract();
                                    contract["status"]["TailscaleIPs"] =
                                        json!([state.address.to_string()]);
                                    contract["status"]["Self"] = json!({
                                        "ID": "self-reserved-example",
                                        "DNSName": "laptop.tail.example."
                                    });
                                    contract["status"]["Peer"] = json!({
                                        "nodekey:peer-reserved-example": {
                                            "ID": state.peer.unwrap_or("peer-reserved-example"),
                                            "DNSName": "desktop.tail.example."
                                        }
                                    });
                                    serde_json::to_string(&contract["status"]).unwrap()
                                } else {
                                    format!(r#"{{"TailscaleIPs":["{}"]}}"#, state.address)
                                };
                                (200, body)
                            } else if let Some(peer) = state.peer {
                                let body = if state.documented_shape {
                                    let mut contract = compatibility_contract();
                                    contract["whois"]["Node"]["StableID"] = json!(peer);
                                    if state.malformed_whois_shape {
                                        contract["whois"]["UserProfile"] = json!("malformed");
                                        contract["whois"]["CapMap"] = json!([]);
                                    }
                                    if state.null_capability_map {
                                        contract["whois"]["CapMap"] = Value::Null;
                                    }
                                    serde_json::to_string(&contract["whois"]).unwrap()
                                } else {
                                    format!(r#"{{"Node":{{"StableID":"{peer}"}}}}"#)
                                };
                                (200, body)
                            } else {
                                (404, "{}".to_owned())
                            }
                        };
                        let response = format!(
                            "HTTP/1.1 {status} ok\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        if stream.flush().is_ok() {
                            continue;
                        }
                        let _ = write!(stream, "HTTP/1.1 {status} ok\\r\\nContent-Length: {}\\r\\nConnection: close\\r\\n\\r\\n{body}", body.len());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Arc::strong_count(&server_directory) == 1 {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            });
            Self {
                state,
                _directory: directory,
            }
        }

        fn client(&self) -> SystemLocalApi {
            SystemLocalApi::from_socket_path(self._directory.path().join("tailscaled.sock"))
        }
    }

    fn config() -> EdgeConfig {
        EdgeConfig {
            listen_address: "100.64.0.7:8123".parse().unwrap(),
            state_directory: PathBuf::from("/tmp/clipmesh-r3-test-state"),
            retention_seconds: 60,
            history_max_entries: 500,
            max_payload_bytes: 262_144,
            max_connections: 64,
            max_connections_per_peer: 2,
            publish_tokens_per_minute: 60,
            publish_burst: 10,
            outbound_queue_messages: 64,
            outbound_queue_bytes: 2_097_152,
        }
    }

    fn edge() -> (tempfile::TempDir, LocalApiSimulator, HubEdge) {
        let directory = tempdir().unwrap();
        let database = directory.path().join("hub.sqlite");
        let daemon = LocalApiSimulator::admitted();
        let edge = HubEdge::prepare(config(), daemon.client(), database).unwrap();
        (directory, daemon, edge)
    }

    fn edge_with_counter_at_max(column: &str) -> (tempfile::TempDir, LocalApiSimulator, HubEdge) {
        let directory = tempdir().unwrap();
        let database = directory.path().join("hub.sqlite");
        drop(HubCore::open(&database, clipmesh_hub_core::RetentionLimits::default()).unwrap());
        let connection = Connection::open(&database).unwrap();
        let maximum = format!("{:020}", u64::MAX);
        match column {
            "cursor_high_water" => {
                connection
                    .execute(
                        "UPDATE hub_meta SET cursor_high_water=?1 WHERE singleton=1",
                        params![maximum],
                    )
                    .unwrap();
            }
            "clear_generation" => {
                connection
                    .execute(
                        "UPDATE hub_meta SET clear_generation=?1 WHERE singleton=1",
                        params![maximum],
                    )
                    .unwrap();
            }
            _ => unreachable!("test counter is closed"),
        }
        drop(connection);
        let daemon = LocalApiSimulator::admitted();
        let edge = HubEdge::prepare(config(), daemon.client(), database).unwrap();
        (directory, daemon, edge)
    }

    fn request() -> HttpRequest {
        HttpRequest {
            method: "GET".to_owned(),
            target: "/v1/stream".to_owned(),
            headers: vec![
                ("Upgrade".to_owned(), "websocket".to_owned()),
                ("Connection".to_owned(), "Upgrade".to_owned()),
                ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
                (
                    "Sec-WebSocket-Key".to_owned(),
                    "dGhlIHNhbXBsZSBub25jZQ==".to_owned(),
                ),
                ("Sec-WebSocket-Protocol".to_owned(), PROTOCOL.to_owned()),
            ],
            header_bytes: 64,
        }
    }

    fn session(edge: &HubEdge) -> SessionHandle {
        let admitted = edge
            .admit_socket("100.64.0.9:12345".parse().unwrap())
            .unwrap();
        match edge.upgrade(admitted, &request()) {
            UpgradeResult::Upgraded(session) => session,
            UpgradeResult::Response(response) => panic!("unexpected response: {response:?}"),
        }
    }

    fn drain(edge: &HubEdge, session: SessionHandle) -> Vec<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut reader = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        let mut writer = WebSocketConnection::from_upgraded(server);
        let mut count = 0;
        loop {
            match edge.write_next_event(session, &mut writer) {
                Ok(true) => count += 1,
                Ok(false) => break,
                Err(EdgeFailure(EdgeError::HistoryCleared)) => {
                    count += 1;
                    break;
                }
                Err(error) => panic!("unexpected drain failure: {error:?}"),
            }
        }
        let mut frames = Vec::new();
        for _ in 0..count {
            let mut header = [0_u8; 2];
            reader.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 0x81);
            let length = match header[1] & 0x7f {
                size @ 0..=125 => size as usize,
                126 => {
                    let mut value = [0_u8; 2];
                    reader.read_exact(&mut value).unwrap();
                    u16::from_be_bytes(value) as usize
                }
                _ => panic!("fixture does not emit enormous frames"),
            };
            let mut frame = vec![0_u8; length];
            reader.read_exact(&mut frame).unwrap();
            frames.push(String::from_utf8(frame).unwrap());
        }
        frames
    }

    fn masked_text_frame(text: &str) -> Vec<u8> {
        assert!(text.len() <= 125, "fixture uses a compact WebSocket frame");
        let mask = [0x13, 0x37, 0xca, 0xfe];
        let mut frame = vec![0x81, 0x80 | text.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(
            text.bytes()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        frame
    }

    fn connect_websocket(address: SocketAddr) -> TcpStream {
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        client.write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.v1\r\n\r\n").unwrap();
        let mut response = Vec::new();
        while !response
            .windows(b"server_hello".len())
            .any(|window| window == b"server_hello")
        {
            let mut chunk = [0_u8; 1024];
            let size = client.read(&mut chunk).unwrap();
            assert_ne!(size, 0, "connection closed before server_hello");
            response.extend_from_slice(&chunk[..size]);
        }
        client
    }

    #[test]
    fn file_channel_negotiates_and_serves_history_over_a_real_socket() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let edge = Arc::new(
            HubEdge::prepare(
                configured,
                daemon.client(),
                directory.path().join("hub.sqlite"),
            )
            .unwrap(),
        );
        let server_edge = Arc::clone(&edge);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve_socket(&server_edge, stream)
        });
        let mut client = TcpStream::connect(address).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client.write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.files.v1\r\n\r\n").unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            response.push(byte[0]);
        }
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 101"));
        assert!(response.contains("Sec-WebSocket-Protocol: clipmesh.files.v1"));
        client
            .write_all(&masked_text_frame(
                r#"{"type":"history","request_id":"00000000-0000-4000-8000-000000000001"}"#,
            ))
            .unwrap();
        let mut header = [0; 2];
        client.read_exact(&mut header).unwrap();
        assert_eq!(header[0], 0x81);
        assert!(header[1] < 126);
        let mut payload = vec![0; header[1] as usize];
        client.read_exact(&mut payload).unwrap();
        let reply: clipmesh_protocol::files::FileReply = serde_json::from_slice(&payload).unwrap();
        assert!(
            matches!(reply,clipmesh_protocol::files::FileReply::History {clips,..} if clips.is_empty())
        );
        drop(client);
        assert!(server.join().unwrap().is_ok());
        assert!(edge.sessions.lock().unwrap().entries.is_empty());
    }

    fn live(edge: &HubEdge) -> SessionHandle {
        let session = session(edge);
        edge.handle_text(session, r#"{"protocol_version":1,"type":"resume","known_history_epoch":null,"known_clear_generation":null,"after_cursor":null}"#, NOW).unwrap();
        let frames = drain(edge, session);
        assert_eq!(frames.len(), 2);
        session
    }

    #[test]
    fn counter_exhaustion_returns_terminal_codes_and_changes_readiness() {
        let (_directory, _daemon, edge) = edge_with_counter_at_max("cursor_high_water");
        let session = live(&edge);
        let publish = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000041","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#;
        assert!(matches!(
            edge.handle_text(session, publish, NOW),
            Err(EdgeFailure(EdgeError::HubCursorExhausted))
        ));
        assert_eq!(
            edge.readiness(),
            HttpResponse {
                status: 503,
                body: "{\"status\":\"not_ready\",\"reason_code\":\"hub_cursor_exhausted\"}"
                    .to_owned(),
            }
        );
        assert!(matches!(
            edge.handle_text(session, publish, NOW),
            Err(EdgeFailure(EdgeError::HubCursorExhausted))
        ));
        let connection = Connection::open(edge.core.database_path()).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM clips", [], |row| row
                    .get::<_, usize>(0))
                .unwrap(),
            0
        );

        let (_directory, _daemon, edge) = edge_with_counter_at_max("clear_generation");
        let session = live(&edge);
        let clear = format!(
            r#"{{"protocol_version":1,"type":"clear_history","request_id":"00000000-0000-4000-8000-000000000042","expected_clear_generation":"{}"}}"#,
            u64::MAX
        );
        assert!(matches!(
            edge.handle_text(session, &clear, NOW),
            Err(EdgeFailure(EdgeError::ClearGenerationExhausted))
        ));
        assert_eq!(
            edge.readiness(),
            HttpResponse {
                status: 503,
                body: "{\"status\":\"not_ready\",\"reason_code\":\"clear_generation_exhausted\"}"
                    .to_owned(),
            }
        );
        assert!(matches!(
            edge.handle_text(session, &clear, NOW),
            Err(EdgeFailure(EdgeError::ClearGenerationExhausted))
        ));
        let connection = Connection::open(edge.core.database_path()).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM clear_receipts", [], |row| {
                    row.get::<_, usize>(0)
                })
                .unwrap(),
            0
        );
    }

    #[test]
    fn rejects_unverified_peer_before_http_and_tailnet_bind_is_exact() {
        let directory = tempdir().unwrap();
        let failing = LocalApiSimulator::admitted();
        failing.state.lock().unwrap().peer = None;
        let edge = HubEdge::prepare(
            config(),
            failing.client(),
            directory.path().join("hub.sqlite"),
        )
        .unwrap();
        assert!(matches!(
            edge.admit_socket("100.64.0.8:1".parse().unwrap()),
            Err(EdgeFailure(EdgeError::TailnetPeerUnverified))
        ));

        let mut invalid = config();
        invalid.listen_address = "192.0.2.1:8123".parse().unwrap();
        assert!(matches!(
            HubEdge::prepare(
                invalid,
                LocalApiSimulator::admitted().client(),
                directory.path().join("other.sqlite")
            ),
            Err(EdgeFailure(EdgeError::TailnetBindUnverified))
        ));
    }

    #[test]
    fn config_parser_distinguishes_missing_and_unknown_startup_fields() {
        let valid = "config_version = 1\nlisten_address = '100.64.0.7:8123'\nstate_directory = '/tmp/clipmesh'\n";
        assert!(EdgeConfig::parse_toml(valid).is_ok());
        assert_eq!(
            EdgeConfig::parse_toml("config_version = 1\nstate_directory = '/tmp/clipmesh'\n")
                .unwrap_err(),
            EdgeError::ConfigMissingRequired
        );
        assert_eq!(
            EdgeConfig::parse_toml(&(valid.to_owned() + "unexpected = true\n")).unwrap_err(),
            EdgeError::ConfigUnknownField
        );
    }

    #[test]
    fn documented_multifield_localapi_success_shapes_are_admitted() {
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().documented_shape = true;
        let local_api = daemon.client();
        assert_eq!(
            local_api.self_addresses().unwrap(),
            vec!["100.64.0.7".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            local_api
                .who_is("100.64.0.9:12345".parse().unwrap())
                .unwrap(),
            "peer-reserved-example"
        );
        assert_eq!(
            local_api.peer_directory().unwrap(),
            vec![
                PeerDirectoryEntry {
                    id: "peer-reserved-example".to_owned(),
                    display_name: "desktop".to_owned(),
                },
                PeerDirectoryEntry {
                    id: "self-reserved-example".to_owned(),
                    display_name: "laptop".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn source_metadata_uses_retained_sources_and_never_changes_v1_events() {
        let (_directory, daemon, edge) = edge();
        daemon.state.lock().unwrap().documented_shape = true;
        let source = live(&edge);
        let publish = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000051","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#;
        edge.handle_text(source, publish, NOW).unwrap();
        let response = edge.source_metadata_response(NOW).unwrap();
        let body: Value = serde_json::from_str(&response.body).unwrap();
        assert_eq!(body["type"], "source_metadata");
        assert_eq!(
            body["peers"],
            json!([{
                "id": "peer-reserved-example",
                "display_name": "desktop"
            }])
        );
        assert_eq!(body["file_sources"], json!([]));
    }

    #[test]
    fn source_metadata_http_validation_accepts_plain_get_only() {
        let plain = HttpRequest {
            method: "GET".to_owned(),
            target: "/v1/source-metadata".to_owned(),
            headers: vec![("Connection".to_owned(), "keep-alive".to_owned())],
            header_bytes: 32,
        };
        assert!(validate_http(&plain).is_none());
        let websocket_claim = HttpRequest {
            headers: vec![("Upgrade".to_owned(), "websocket".to_owned())],
            ..plain
        };
        assert_eq!(validate_http(&websocket_claim).unwrap().status, 400);
    }

    #[test]
    fn source_metadata_http_is_served_after_socket_admission() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        daemon.state.lock().unwrap().documented_shape = true;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let edge = Arc::new(
            HubEdge::prepare(
                configured,
                daemon.client(),
                directory.path().join("hub.sqlite"),
            )
            .unwrap(),
        );
        let server_edge = Arc::clone(&edge);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server_edge.serve_accepted(stream, NOW)
        });
        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(b"GET /v1/source-metadata HTTP/1.1\r\nHost: simulator\r\n\r\n")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains(r#""type":"source_metadata""#));
        assert!(matches!(
            server.join().unwrap(),
            Ok(ServedConnection::Rejected(HttpResponse { status: 200, .. }))
        ));
        let requests = &daemon.state.lock().unwrap().requests;
        assert!(requests
            .iter()
            .any(|target| target.starts_with("/localapi/v0/whois?addr=127.0.0.1:")));
    }

    #[test]
    fn localapi_uses_the_accepted_host_and_decodes_chunked_success_responses() {
        let fixture = http_framing_fixture();
        let request = localapi_request("/localapi/v0/status");
        assert!(request.contains(&format!(
            "\r\nHost: {}\r\n",
            fixture["request_host"].as_str().unwrap()
        )));

        let status =
            parse_localapi_response(fixture["status_response"].as_str().unwrap().as_bytes())
                .unwrap();
        assert_eq!(status["TailscaleIPs"], json!(["100.64.0.7"]));

        let whois = parse_localapi_response(fixture["whois_response"].as_str().unwrap().as_bytes())
            .unwrap();
        assert_eq!(whois["Node"]["StableID"], "peer-reserved-example");
    }

    #[test]
    fn malformed_whois_profile_or_capabilities_fail_the_pinned_contract() {
        let daemon = LocalApiSimulator::admitted();
        let mut state = daemon.state.lock().unwrap();
        state.documented_shape = true;
        state.malformed_whois_shape = true;
        drop(state);
        assert_eq!(
            daemon.client().who_is("100.64.0.9:12345".parse().unwrap()),
            Err(LocalApiError::MalformedResponse)
        );
    }

    /// Explicit synthetic parser regression, not a captured LocalAPI response.
    /// It varies exactly one field of the pinned WhoIs shape, the way
    /// `malformed_whois_profile_or_capabilities_fail_the_pinned_contract`
    /// does. A real sanitized WhoIs capture stays a post-MVP sanity check.
    #[test]
    fn a_null_capability_map_still_identifies_the_whois_peer() {
        let daemon = LocalApiSimulator::admitted();
        let mut state = daemon.state.lock().unwrap();
        state.documented_shape = true;
        state.null_capability_map = true;
        drop(state);
        assert_eq!(
            daemon
                .client()
                .who_is("100.64.0.9:12345".parse().unwrap())
                .unwrap(),
            "peer-reserved-example"
        );

        // A null capability map must not buy a peer past identity validation.
        daemon.state.lock().unwrap().peer = Some("");
        assert_eq!(
            daemon.client().who_is("100.64.0.9:12345".parse().unwrap()),
            Err(LocalApiError::PeerNotFound)
        );
    }

    #[test]
    fn localapi_compatibility_contract_pins_the_upstream_release_and_revision() {
        let contract = compatibility_contract();
        assert_eq!(
            contract["upstream"]["release"],
            TAILSCALE_LOCALAPI_COMPATIBILITY_VERSION
        );
        assert_eq!(
            contract["upstream"]["revision"],
            TAILSCALE_LOCALAPI_COMPATIBILITY_REVISION
        );
        assert_eq!(contract["upstream"]["status_type"], "ipnstate.Status");
        assert_eq!(contract["upstream"]["whois_type"], "apitype.WhoIsResponse");
    }

    #[test]
    fn websocket_failures_use_typed_v1_outcomes_and_exact_close_policy() {
        let publish = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000099"}}"#;
        let rejected = websocket_failure_frame(Some(publish), EdgeError::PublishRateLimited);
        assert!(rejected.contains(r#""type":"publish_rejected""#));
        assert!(rejected.contains(r#""code":"publish_rate_limited""#));
        assert!(!websocket_failure_closes(EdgeError::PublishRateLimited));
        let secret =
            r#"{"protocol_version":1,"type":"publish","event":{"message_id":"clipboard-secret"}}"#;
        assert!(
            websocket_failure_frame(Some(secret), EdgeError::ProtocolSchemaInvalid)
                .contains(r#""message_id":null"#)
        );

        let clear = r#"{"protocol_version":1,"type":"clear_history","request_id":"00000000-0000-4000-8000-000000000098"}"#;
        assert!(
            websocket_failure_frame(Some(clear), EdgeError::RequestIdConflict)
                .contains(r#""type":"clear_rejected""#)
        );
        assert!(!websocket_failure_closes(EdgeError::RequestIdConflict));

        let terminal = websocket_failure_frame(None, EdgeError::ResumeRequired);
        assert!(terminal.contains(r#""type":"error""#));
        assert!(websocket_failure_closes(EdgeError::ResumeRequired));
    }

    #[test]
    fn http_precedence_is_content_free_and_exact() {
        let (_directory, _daemon, edge) = edge();
        let admitted = edge.admit_socket("100.64.0.9:1".parse().unwrap()).unwrap();
        let oversized = HttpRequest {
            header_bytes: MAX_HEADERS + 1,
            ..request()
        };
        let UpgradeResult::Response(response) = edge.upgrade(admitted, &oversized) else {
            panic!("must reject")
        };
        assert_eq!(response.status, 431);
        assert_eq!(response.body, "{\"protocol_version\":1,\"error\":{\"code\":\"request_headers_too_large\",\"retryable\":false}}");

        let admitted = edge.admit_socket("100.64.0.9:2".parse().unwrap()).unwrap();
        let forbidden = HttpRequest {
            headers: vec![("X-ClipMesh-Peer".to_owned(), "ignored".to_owned())],
            ..request()
        };
        let UpgradeResult::Response(response) = edge.upgrade(admitted, &forbidden) else {
            panic!("must reject")
        };
        assert_eq!(response.status, 403);
        assert!(!response.body.contains("ignored"));

        let admitted = edge.admit_socket("100.64.0.9:3".parse().unwrap()).unwrap();
        let query = HttpRequest {
            target: "/v1/stream?peer=ignored".to_owned(),
            ..request()
        };
        let UpgradeResult::Response(response) = edge.upgrade(admitted, &query) else {
            panic!("must reject")
        };
        assert_eq!(response.status, 403);
        assert_eq!(response.body, "{\"protocol_version\":1,\"error\":{\"code\":\"client_identity_claim_forbidden\",\"retryable\":false}}");
    }

    #[test]
    fn clear_retracts_unfinished_old_generation_output_before_a_later_write() {
        let (_directory, _daemon, edge) = edge();
        let source = live(&edge);
        let target = live(&edge);
        edge.handle_text(source, r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000001","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#, NOW).unwrap();
        edge.handle_text(source, r#"{"protocol_version":1,"type":"clear_history","request_id":"00000000-0000-4000-8000-000000000002","expected_clear_generation":"1"}"#, NOW).unwrap();
        let target_frames = drain(&edge, target);
        assert!(target_frames
            .iter()
            .any(|frame| frame.contains("clear_notice")));
        assert!(target_frames
            .iter()
            .all(|frame| !frame.contains("Zml4dHVyZSB0ZXh0")));
    }

    #[test]
    fn duplicate_json_field_and_oversize_text_close_before_state_mutation() {
        let (_directory, _daemon, edge) = edge();
        let session = session(&edge);
        let duplicate = r#"{"protocol_version":1,"type":"resume","type":"resume","known_history_epoch":null,"known_clear_generation":null,"after_cursor":null}"#;
        assert_eq!(
            edge.handle_text(session, duplicate, NOW).unwrap_err().0,
            EdgeError::ProtocolSchemaInvalid
        );
        assert_eq!(
            edge.handle_text(
                session,
                &"x".repeat(edge.config().maximum_message_bytes() + 1),
                NOW
            )
            .unwrap_err()
            .0,
            EdgeError::MessageTooLarge
        );
    }

    #[test]
    fn stale_generation_precedes_payload_decoding() {
        let (_directory, _daemon, edge) = edge();
        let session = live(&edge);
        edge.handle_text(session, r#"{"protocol_version":1,"type":"clear_history","request_id":"00000000-0000-4000-8000-000000000003","expected_clear_generation":"1"}"#, NOW).unwrap();
        let stale_bad_payload = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000004","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":1,"content_sha256":"0000000000000000000000000000000000000000000000000000000000000000","payload_b64":"!"}}"#;
        assert_eq!(
            edge.handle_text(session, stale_bad_payload, NOW)
                .unwrap_err()
                .0,
            EdgeError::ClearGenerationStale
        );
    }

    #[test]
    fn publish_preflight_classifies_identity_and_tombstones_before_payload_decoding() {
        let (_directory, _daemon, edge) = edge();
        let source = live(&edge);
        let message_id = "00000000-0000-4000-8000-000000000006";
        edge.handle_text(
            source,
            &format!(r#"{{"protocol_version":1,"type":"publish","event":{{"message_id":"{message_id}","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}}}"#),
            NOW,
        )
        .unwrap();
        edge.handle_text(source, r#"{"protocol_version":1,"type":"clear_history","request_id":"00000000-0000-4000-8000-000000000007","expected_clear_generation":"1"}"#, NOW).unwrap();
        let retry = live(&edge);
        let replay_with_bad_payload = format!(
            r#"{{"protocol_version":1,"type":"publish","event":{{"message_id":"{message_id}","clear_generation":"2","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":1,"content_sha256":"0000000000000000000000000000000000000000000000000000000000000000","payload_b64":"!"}}}}"#
        );
        assert_eq!(
            edge.handle_text(retry, &replay_with_bad_payload, NOW)
                .unwrap_err()
                .0,
            EdgeError::MessageIdReplay
        );

        let malformed_id_with_bad_payload = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"not-a-uuid","clear_generation":"2","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":1,"content_sha256":"0000000000000000000000000000000000000000000000000000000000000000","payload_b64":"!"}}"#;
        assert_eq!(
            edge.handle_text(retry, malformed_id_with_bad_payload, NOW)
                .unwrap_err()
                .0,
            EdgeError::ProtocolSchemaInvalid
        );
    }

    #[test]
    fn rate_bucket_and_localapi_loss_stop_mutation_and_readiness() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        let mut limits = config();
        limits.publish_burst = 1;
        let edge =
            HubEdge::prepare(limits, daemon.client(), directory.path().join("hub.sqlite")).unwrap();
        let session = live(&edge);
        let message = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000005","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#;
        edge.handle_text(session, message, NOW).unwrap();
        assert_eq!(
            edge.handle_text(session, message, NOW).unwrap_err().0,
            EdgeError::PublishRateLimited
        );

        daemon.state.lock().unwrap().available = false;
        edge.poll_localapi();
        assert_eq!(edge.readiness().status, 503);
        assert_eq!(
            edge.handle_text(session, message, NOW).unwrap_err().0,
            EdgeError::TailscaleLocalapiUnavailable
        );
    }

    #[test]
    fn file_chunks_have_a_bounded_bucket_separate_from_text() {
        let (_directory, _daemon, edge) = edge();
        let file = session(&edge);
        edge.sessions
            .lock()
            .unwrap()
            .entries
            .get_mut(&file.id)
            .unwrap()
            .files = true;
        for _ in 0..128 {
            edge.consume_message_token(file.id, NOW, false).unwrap();
        }
        assert!(matches!(
            edge.consume_message_token(file.id, NOW, false),
            Err(EdgeFailure(EdgeError::MessageRateLimited))
        ));
        for _ in 0..64 {
            edge.consume_message_token(file.id, NOW + 1000, false)
                .unwrap();
        }
        assert!(edge
            .consume_message_token(file.id, NOW + 1000, false)
            .is_err());
        let text = session(&edge);
        for _ in 0..20 {
            edge.consume_message_token(text.id, NOW, false).unwrap();
        }
        assert!(edge.consume_message_token(text.id, NOW, false).is_err());
    }

    #[test]
    fn peer_connection_and_http_buckets_refill_at_the_specified_rates() {
        let (_directory, _daemon, edge) = edge();
        let peer = StablePeerId::from_boundary("peer-reserved-example".to_owned()).unwrap();
        for _ in 0..10 {
            assert!(edge.consume_connection_attempt(&peer, NOW));
        }
        assert!(!edge.consume_connection_attempt(&peer, NOW));
        assert!(edge.consume_connection_attempt(&peer, NOW + 2_000));

        for _ in 0..20 {
            assert!(edge.consume_http_request(&peer, NOW));
        }
        assert!(!edge.consume_http_request(&peer, NOW));
        assert!(edge.consume_http_request(&peer, NOW + 500));
    }

    #[test]
    fn rate_bucket_preserves_fractional_refill_between_requests() {
        let mut bucket = RateBucket {
            tokens: 0,
            updated_at_ms: NOW,
        };
        assert!(bucket.take(NOW + 3_000, 30, 10));
        // The first request earned 1.5 tokens. After it consumed one, the
        // remaining half combines with the next second of refill to make the
        // request at t=4s admissible. A floor-and-reset implementation would
        // incorrectly reject it.
        assert!(bucket.take(NOW + 4_000, 30, 10));
    }

    #[test]
    fn depleted_connection_bucket_shares_three_second_poll_credit() {
        let (_directory, _daemon, edge) = edge();
        let peer = StablePeerId::from_boundary("peer-reserved-example".to_owned()).unwrap();
        for _ in 0..10 {
            assert!(edge.consume_connection_attempt(&peer, NOW));
        }
        // This models the desktop file poll followed one second later by a
        // fresh mobile launch. With fractional refill, both can progress even
        // after the initial burst has been consumed.
        for cycle in 1..=4 {
            let desktop_poll = NOW + cycle * 3_000;
            assert!(edge.consume_connection_attempt(&peer, desktop_poll));
            // The spare request is deliberately every other poll, which is
            // the available 10/minute headroom after the desktop's 20/minute
            // cadence. Asking every poll would exceed the configured 30/min
            // rate and should remain rejected.
            if cycle % 2 == 1 {
                assert!(edge.consume_connection_attempt(&peer, desktop_poll + 1_000));
            }
        }
    }

    #[test]
    fn connection_bucket_caps_long_idle_refill_at_burst() {
        let (_directory, _daemon, edge) = edge();
        let peer = StablePeerId::from_boundary("peer-reserved-example".to_owned()).unwrap();
        for _ in 0..10 {
            assert!(edge.consume_connection_attempt(&peer, NOW));
        }
        assert!(edge.consume_connection_attempt(&peer, NOW + 60_000));
        for _ in 0..9 {
            assert!(edge.consume_connection_attempt(&peer, NOW + 60_000));
        }
        assert!(!edge.consume_connection_attempt(&peer, NOW + 60_000));
        // Once the saturated bucket has been drained, normal refill resumes
        // from the time it reached its cap rather than from the old timestamp.
        assert!(edge.consume_connection_attempt(&peer, NOW + 62_000));
    }

    #[test]
    fn mismatched_accepted_socket_is_rejected_before_http_or_whois() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        let edge = Arc::new(
            HubEdge::prepare(
                config(),
                daemon.client(),
                directory.path().join("hub.sqlite"),
            )
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_edge = Arc::clone(&edge);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server_edge.serve_accepted(stream, NOW)
        });
        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.v1\r\n\r\n")
            .unwrap();
        // Rejection may close the socket before the client half-closes it.
        if let Err(error) = client.shutdown(std::net::Shutdown::Write) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
        }
        let mut response = Vec::new();
        let _ = client.read_to_end(&mut response);
        assert!(matches!(
            server.join().unwrap(),
            Err(EdgeFailure(EdgeError::TailnetBindUnverified))
        ));
        let requests = &daemon.state.lock().unwrap().requests;
        assert!(requests
            .iter()
            .all(|target| target == "/localapi/v0/status"));
    }

    #[test]
    fn owned_bind_and_accept_loop_succeeds_with_only_local_test_sockets() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let listener = HubEdge::bind_for_test(configured, daemon.client()).unwrap();
        let server = thread::spawn(move || listener.accept_and_serve());
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.v1\r\n\r\n").unwrap();
        // WebSocket frames can follow the handshake in the same read, so
        // inspect only the HTTP header block.
        let mut response = Vec::new();
        let mut chunk = [0_u8; 1024];
        let header_end = loop {
            if let Some(end) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                break end;
            }
            let size = client.read(&mut chunk).unwrap();
            assert!(size > 0, "connection closed before the handshake completed");
            response.extend_from_slice(&chunk[..size]);
        };
        assert!(std::str::from_utf8(&response[..header_end])
            .unwrap()
            .contains("101 Switching Protocols"));
        client.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        assert!(server.join().unwrap().is_ok());
    }

    #[test]
    fn handshake_output_failure_releases_the_registered_session() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        configured.max_connections = 1;
        configured.max_connections_per_peer = 1;
        let edge = Arc::new(
            HubEdge::prepare(
                configured,
                daemon.client(),
                directory.path().join("hub.sqlite"),
            )
            .unwrap(),
        );
        let server_edge = Arc::clone(&edge);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            server_edge.serve_accepted(stream, NOW)
        });
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.v1\r\n\r\n").unwrap();
        assert!(matches!(
            server.join().unwrap(),
            Err(EdgeFailure(EdgeError::OutputFailed))
        ));
        assert!(edge.sessions.lock().unwrap().entries.is_empty());

        let admitted = edge
            .admit_socket("127.0.0.1:12345".parse().unwrap())
            .unwrap();
        let replacement = match edge.upgrade(admitted, &request()) {
            UpgradeResult::Upgraded(session) => session,
            UpgradeResult::Response(response) => {
                panic!("failed output retained the connection slot: {response:?}")
            }
        };
        edge.close_session(replacement).unwrap();
    }

    #[test]
    fn production_loop_serves_concurrent_peers_and_isolates_session_failure() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let listener = HubEdge::bind_for_test(configured, daemon.client()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = thread::spawn(move || {
            listener.serve_until(Duration::from_secs(60), || {
                !server_stop.load(Ordering::SeqCst)
            })
        });

        let mut first = connect_websocket(address);
        let mut second = connect_websocket(address);
        first.write_all(&[0x81, 0x00]).unwrap();
        let mut third = connect_websocket(address);

        second.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        third.write_all(&[0x88, 0x80, 0, 0, 0, 0]).unwrap();
        stop.store(true, Ordering::SeqCst);
        assert!(server.join().unwrap().is_ok());
    }

    #[test]
    fn production_loop_probes_localapi_while_idle() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let listener = HubEdge::bind_for_test(configured, daemon.client()).unwrap();
        let edge = Arc::clone(&listener.edge);
        daemon.state.lock().unwrap().available = false;
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server = thread::spawn(move || {
            listener.serve_until(Duration::from_millis(20), || {
                !server_stop.load(Ordering::SeqCst)
            })
        });

        for _ in 0..100 {
            if edge.readiness().status == 503 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(edge.readiness().status, 503);
        stop.store(true, Ordering::SeqCst);
        assert!(server.join().unwrap().is_ok());
    }

    #[test]
    fn concrete_readiness_http_reports_terminal_counter_failure() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let database = directory.path().join("hub.sqlite");
        drop(HubCore::open(&database, clipmesh_hub_core::RetentionLimits::default()).unwrap());
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE hub_meta SET cursor_high_water=?1 WHERE singleton=1",
                params![format!("{:020}", u64::MAX)],
            )
            .unwrap();
        drop(connection);
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let edge = Arc::new(HubEdge::prepare(configured, daemon.client(), database).unwrap());
        let session = live(&edge);
        let publish = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000043","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#;
        assert!(matches!(
            edge.handle_text(session, publish, NOW),
            Err(EdgeFailure(EdgeError::HubCursorExhausted))
        ));
        let server_edge = Arc::clone(&edge);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server_edge.serve_accepted(stream, NOW)
        });
        let mut client = TcpStream::connect(address).unwrap();
        client
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: simulator\r\n\r\n")
            .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 503"));
        assert!(response.contains(r#"{"status":"not_ready","reason_code":"hub_cursor_exhausted"}"#));
        assert!(matches!(
            server.join().unwrap(),
            Ok(ServedConnection::Rejected(HttpResponse { status: 503, .. }))
        ));
    }

    #[test]
    fn owned_accept_loop_releases_the_session_on_tcp_eof() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        daemon.state.lock().unwrap().address = "127.0.0.1".parse().unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut configured = config();
        configured.listen_address = address;
        configured.state_directory = directory.path().to_path_buf();
        let listener = HubEdge::bind_for_test(configured, daemon.client()).unwrap();
        let server = thread::spawn(move || listener.accept_and_serve());
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"GET /v1/stream HTTP/1.1\r\nHost: simulator\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: clipmesh.v1\r\n\r\n").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut response = Vec::new();
        while !response
            .windows(b"server_hello".len())
            .any(|window| window == b"server_hello")
        {
            let mut chunk = [0_u8; 1024];
            let size = client.read(&mut chunk).unwrap();
            response.extend_from_slice(&chunk[..size]);
        }
        drop(client);
        assert!(server.join().unwrap().is_ok());
    }

    #[test]
    fn concrete_websocket_reader_accepts_only_masked_complete_text() {
        let (_directory, _daemon, edge) = edge();
        let session = session(&edge);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        let mut websocket = WebSocketConnection::from_upgraded(server);
        let resume = r#"{"protocol_version":1,"type":"resume","known_history_epoch":null,"known_clear_generation":null,"after_cursor":null}"#;
        client.write_all(&masked_text_frame(resume)).unwrap();
        edge.read_websocket_text(session, &mut websocket, NOW)
            .unwrap();
        assert_eq!(drain(&edge, session).len(), 2);
        client.write_all(&[0x8a, 0x80, 0, 0, 0, 0]).unwrap();
        assert!(matches!(
            websocket
                .read_complete_frame(edge.config().maximum_message_bytes())
                .unwrap(),
            InboundFrame::Pong
        ));
        client
            .write_all(&[0x89, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
            .unwrap();
        let InboundFrame::Ping(payload) = websocket
            .read_complete_frame(edge.config().maximum_message_bytes())
            .unwrap()
        else {
            panic!("client ping was not admitted");
        };
        assert_eq!(payload, b"hi");
        websocket.write_pong(&payload).unwrap();
        let mut pong = [0_u8; 4];
        client.read_exact(&mut pong).unwrap();
        assert_eq!(pong, [0x8a, 2, b'h', b'i']);
        let mut oversized = vec![0x89, 0x80 | 126, 0, 126, 0, 0, 0, 0];
        oversized.extend_from_slice(&[0; 126]);
        client.write_all(&oversized).unwrap();
        assert!(matches!(
            websocket.read_complete_frame(edge.config().maximum_message_bytes()),
            Err(FrameReadFailure::Protocol(EdgeError::MessageTooLarge))
        ));
        client.write_all(&[0x82, 0x80, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            edge.read_websocket_text(session, &mut websocket, NOW)
                .unwrap_err()
                .0,
            EdgeError::ProtocolSchemaInvalid
        );
    }

    #[test]
    fn negative_schema_and_lifecycle_boundaries_close_without_payload_capture() {
        let (_directory, _daemon, edge) = edge();
        let session = session(&edge);
        assert_eq!(
            edge.handle_text(
                session,
                r#"{"protocol_version":1,"type":"resume","unknown":true}"#,
                NOW
            )
            .unwrap_err()
            .0,
            EdgeError::ProtocolSchemaInvalid
        );

        {
            let mut sessions = edge.sessions.lock().unwrap();
            let entry = sessions.entries.get_mut(&session.id).unwrap();
            entry.opened_at_ms = NOW;
            entry.last_pong_ms = NOW;
        }
        assert_eq!(
            edge.tick(session, NOW + 5_001).unwrap_err().0,
            EdgeError::ResumeDeadlineExceeded
        );
        assert_eq!(
            edge.session_peer(session.id).unwrap_err().0,
            EdgeError::SessionContextStale
        );

        let heartbeat = super::tests::session(&edge);
        {
            let mut sessions = edge.sessions.lock().unwrap();
            let entry = sessions.entries.get_mut(&heartbeat.id).unwrap();
            entry.opened_at_ms = NOW;
            entry.awaiting_resume = false;
            entry.last_pong_ms = NOW;
        }
        edge.note_pong(heartbeat, NOW + 44_000).unwrap();
        edge.tick(heartbeat, NOW + 45_000).unwrap();
    }

    #[test]
    fn retained_history_does_not_trip_live_backlog_limit() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        let mut limits = config();
        limits.outbound_queue_messages = 2;
        let edge =
            HubEdge::prepare(limits, daemon.client(), directory.path().join("hub.sqlite")).unwrap();
        let source = live(&edge);
        let publish = |id: usize| {
            format!(
                r#"{{"protocol_version":1,"type":"publish","event":{{"message_id":"00000000-0000-4000-8000-{id:012}","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}}}"#
            )
        };
        for id in 1..=4 {
            edge.handle_text(source, &publish(id), NOW).unwrap();
            drain(&edge, source);
        }
        let target = session(&edge);
        edge.handle_text(target, r#"{"protocol_version":1,"type":"resume","known_history_epoch":null,"known_clear_generation":null,"after_cursor":null}"#, NOW).unwrap();
        assert_eq!(edge.take_terminal_error(target).unwrap(), None);
        assert_eq!(drain(&edge, target).len(), 6);
        assert_eq!(edge.take_terminal_error(target).unwrap(), None);
        edge.close_session(target).unwrap();

        // Replay must not exempt newly arriving live traffic from protection.
        let target = session(&edge);
        edge.handle_text(target, r#"{"protocol_version":1,"type":"resume","known_history_epoch":null,"known_clear_generation":null,"after_cursor":null}"#, NOW).unwrap();
        for id in 5..=7 {
            edge.handle_text(source, &publish(id), NOW).unwrap();
            drain(&edge, source);
        }
        assert_eq!(
            edge.take_terminal_error(target).unwrap(),
            Some(EdgeError::SlowConsumer)
        );
    }

    #[test]
    fn outbound_queue_limit_closes_the_slow_consumer() {
        let directory = tempdir().unwrap();
        let daemon = LocalApiSimulator::admitted();
        let mut limits = config();
        limits.outbound_queue_messages = 2;
        let edge =
            HubEdge::prepare(limits, daemon.client(), directory.path().join("hub.sqlite")).unwrap();
        let source = live(&edge);
        let target = live(&edge);
        let first = r#"{"protocol_version":1,"type":"publish","event":{"message_id":"00000000-0000-4000-8000-000000000011","clear_generation":"1","created_at_ms":1700000000000,"content_type":"text/plain","payload_bytes":12,"content_sha256":"5cb72f90e968922d30557d0af8f719d21f61792becaa87eb32477767d739dc0b","payload_b64":"Zml4dHVyZSB0ZXh0"}}"#;
        edge.handle_text(source, first, NOW).unwrap();
        drain(&edge, source);
        let second = first.replace("000000000011", "000000000012");
        edge.handle_text(source, &second, NOW).unwrap();
        drain(&edge, source);
        let third = first.replace("000000000011", "000000000013");
        edge.handle_text(source, &third, NOW).unwrap();
        assert_eq!(
            edge.take_terminal_error(target).unwrap(),
            Some(EdgeError::SlowConsumer)
        );
        edge.close_session(target).unwrap();
    }
}
