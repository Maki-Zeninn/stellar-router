use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub rpc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SimulateRequest {
    /// Target contract address (56-char Stellar contract ID starting with C)
    #[serde(default)]
    pub target: String,
    /// Function name to invoke
    #[serde(default)]
    pub function: String,
    /// Transaction amount in stroops (used for fee estimation)
    #[serde(default = "default_amount")]
    pub amount: i64,
    /// Fee rate in basis points (default 30 = 0.30%)
    /// Note: This field is currently unused and reserved for future use.
    /// Fee estimation currently uses hardcoded constants.
    #[serde(default = "default_fee_bps")]
    pub fee_bps: u32,
    /// Network load in basis points for surge pricing (0–10000)
    #[serde(default)]
    pub network_load_bps: u32,
    /// Optional route metadata (name, version, expected outputs).
    /// Note: This field is currently unused and reserved for future use.
    /// It is accepted for forward compatibility but not yet consumed by the
    /// simulate handler.
    #[serde(default)]
    pub route_details: Option<RouteDetails>,
    /// Optional transaction ID. When set, the simulation outcome is published
    /// as a `status_update` to WebSocket clients subscribed to this ID on `/ws`.
    #[serde(default)]
    pub tx_id: Option<String>,
}

fn default_amount() -> i64 {
    1_000_000
}

fn default_fee_bps() -> u32 {
    30
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RouteDetails {
    /// The registered route name this simulation is for, matching the
    /// `name` a route is registered under via router-core (see
    /// `RouteEntry::name`, returned by `GET /routes` and `GET /routes/:name`).
    pub name: String,
    /// Optional route configuration version the caller expects, intended to
    /// let a client detect that a route's target contract has since been
    /// redeployed/reconfigured.
    /// Note: This field is currently unused and reserved for future use.
    /// The simulate handler does not read or validate it against the
    /// registered route.
    #[serde(default)]
    pub version: Option<u32>,
    /// Optional list of output values (as strings) the caller expects the
    /// simulated call to produce, intended as a client-provided assertion
    /// for flagging an unexpected simulation result.
    /// Note: This field is currently unused and reserved for future use.
    /// The simulate handler does not compare it against the actual
    /// simulation output.
    #[serde(default)]
    pub expected_outputs: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SimulateResponse {
    pub success: bool,
    pub estimated_fees: FeeEstimate,
    pub simulation: SimulationDetail,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FeeEstimate {
    pub base_fee: i64,
    pub resource_fee: i64,
    pub total_fee: i64,
    pub surge_multiplier: u32,
    pub high_load: bool,
    pub fee_estimated: bool,
    pub simulated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SimulationDetail {
    pub target: String,
    pub function: String,
    pub would_succeed: bool,
    /// Diagnostic/contract events returned by the RPC simulation (usually
    /// base64 XDR). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

/// Machine-readable error codes for API error responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    ValidationError,
    RpcError,
    ContractError,
    NotFound,
    InternalError,
    PayloadTooLarge,
    CircuitOpen,
}

/// Structured error detail embedded in every error response.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorDetail {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

/// Top-level error response body: `{ "error": { "code": "...", "message": "..." } }`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

impl ErrorResponse {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ErrorDetail {
                code,
                message: message.into(),
                field: None,
            },
        }
    }

    pub fn with_field(
        code: ErrorCode,
        message: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            error: ErrorDetail {
                code,
                message: message.into(),
                field: Some(field.into()),
            },
        }
    }
}

/// Response for GET /routes/:name — mirrors router-core::RouteEntry
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RouteEntryResponse {
    pub address: String,
    pub name: String,
    pub paused: bool,
    pub updated_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<RouteMetadataResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RouteMetadataResponse {
    pub description: String,
    pub tags: Vec<String>,
    pub owner: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RouteListResponse {
    pub routes: Vec<String>,
}

/// Transaction status event (used by WebSocket)
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TransactionStatusEvent {
    pub tx_id: String,
    pub status: TransactionStatus,
    pub timestamp: String,
    #[serde(default)]
    pub message: Option<String>,
}

/// Lifecycle state of a transaction being simulated/tracked, broadcast to
/// WebSocket subscribers via [`TransactionStatusEvent`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum TransactionStatus {
    /// A simulation for this `tx_id` has started; no result yet.
    Pending,
    /// Reserved for a transaction that has been submitted to the network.
    /// Not currently emitted by the simulate flow (which only ever moves
    /// from `Pending` to `Confirmed` or `Failed`).
    Submitted,
    /// The RPC simulation completed and indicates the transaction would
    /// succeed.
    Confirmed,
    /// Either the RPC simulation call itself errored, or it completed and
    /// indicates the transaction would fail.
    Failed,
}

/// Client -> server message on the `/ws` WebSocket.
///
/// Example: `{"action": "subscribe", "tx_id": "abc123"}`
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeMessage {
    /// Either `"subscribe"` or `"unsubscribe"`.
    #[schema(example = "subscribe")]
    pub action: String,
    /// Transaction ID to (un)subscribe from.
    pub tx_id: String,
}
