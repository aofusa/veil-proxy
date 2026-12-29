//! Envoy の xDS v3 のうち、Istio の istiod が生成する設定を読むのに要るメッセージの部分集合（F-222）。
//!
//! `vds_grpc` と同じく prost の derive で手書きする（veil のビルドに protoc と Envoy の proto 一式を要求しない）。
//! フィールド番号は Envoy の data-plane-api（envoy-types 0.7.7 の生成物で照合）と同じ。使わないフィールドは
//! 定義しない（prost は未知のフィールドを読み飛ばす）。
//!
//! F-431: 受ける型は `WireKnown` を持ち、定義の無い番号は `mesh::wire` の走査が見つける。定義が在る欄は「読んでいる」
//! とみなすので、使わない欄は定義せずに `#[wire(...)]` で宣言する（`refuse` = 断る型・`warn` = 警告の型）。

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// google.protobuf / google.rpc
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("the payload is checked where it is decoded"))]
pub struct Any {
    #[prost(string, tag = "1")]
    pub type_url: String,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct Duration {
    #[prost(int64, tag = "1")]
    pub seconds: i64,
    #[prost(int32, tag = "2")]
    #[wire(values(any, "a number, not an enum"))]
    pub nanos: i32,
}

impl Duration {
    pub fn to_std(&self) -> std::time::Duration {
        if self.seconds < 0 {
            return std::time::Duration::ZERO;
        }
        std::time::Duration::new(self.seconds as u64, self.nanos.max(0) as u32)
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct UInt32Value {
    #[prost(uint32, tag = "1")]
    pub value: u32,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct BoolValue {
    #[prost(bool, tag = "1")]
    pub value: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("free-form value"))]
pub struct Struct {
    #[prost(map = "string, message", tag = "1")]
    pub fields: HashMap<String, Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("free-form value"))]
pub struct Value {
    #[prost(oneof = "value::Kind", tags = "1, 2, 3, 4, 5, 6")]
    pub kind: Option<value::Kind>,
}

pub mod value {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Kind {
        #[prost(int32, tag = "1")]
        #[wire(values(
            any,
            "`NULL_VALUE` is the only value, and free-form values are not walked"
        ))]
        NullValue(i32),
        #[prost(double, tag = "2")]
        NumberValue(f64),
        #[prost(string, tag = "3")]
        StringValue(String),
        #[prost(bool, tag = "4")]
        BoolValue(bool),
        #[prost(message, tag = "5")]
        StructValue(super::Struct),
        #[prost(message, tag = "6")]
        ListValue(super::ListValue),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("free-form value"))]
pub struct ListValue {
    #[prost(message, repeated, tag = "1")]
    pub values: Vec<Value>,
}

impl Value {
    pub fn string(s: impl Into<String>) -> Self {
        Value {
            kind: Some(value::Kind::StringValue(s.into())),
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            Some(value::Kind::StringValue(s)) => Some(s),
            _ => None,
        }
    }
    pub fn as_struct(&self) -> Option<&Struct> {
        match &self.kind {
            Some(value::Kind::StructValue(s)) => Some(s),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&ListValue> {
        match &self.kind {
            Some(value::Kind::ListValue(l)) => Some(l),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match &self.kind {
            Some(value::Kind::BoolValue(b)) => Some(*b),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match &self.kind {
            Some(value::Kind::NumberValue(n)) => Some(*n),
            _ => None,
        }
    }
}

impl Struct {
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.fields.get(key).and_then(|v| v.as_str())
    }
    pub fn get_struct(&self, key: &str) -> Option<&Struct> {
        self.fields.get(key).and_then(|v| v.as_struct())
    }
}

/// `google.rpc.Status`（NACK の `error_detail`）。
#[derive(Clone, PartialEq, prost::Message)]
pub struct Status {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub message: String,
}

/// `udpa.type.v1.TypedStruct` / `xds.type.v3.TypedStruct`（Istio の拡張フィルタの設定）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct TypedStruct {
    #[prost(string, tag = "1")]
    pub type_url: String,
    #[prost(message, optional, tag = "2")]
    pub value: Option<Struct>,
}

// ---------------------------------------------------------------------------
// envoy.service.discovery.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct DeltaDiscoveryRequest {
    #[prost(message, optional, tag = "1")]
    pub node: Option<Node>,
    #[prost(string, tag = "2")]
    pub type_url: String,
    #[prost(string, repeated, tag = "3")]
    pub resource_names_subscribe: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    pub resource_names_unsubscribe: Vec<String>,
    #[prost(map = "string, string", tag = "5")]
    pub initial_resource_versions: HashMap<String, String>,
    #[prost(string, tag = "6")]
    pub response_nonce: String,
    #[prost(message, optional, tag = "7")]
    pub error_detail: Option<Status>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, ignore(7, "control_plane", "names the control plane instance"))]
pub struct DeltaDiscoveryResponse {
    #[prost(string, tag = "1")]
    pub system_version_info: String,
    #[prost(message, repeated, tag = "2")]
    pub resources: Vec<Resource>,
    #[prost(string, tag = "4")]
    pub type_url: String,
    #[prost(string, repeated, tag = "6")]
    pub removed_resources: Vec<String>,
    #[prost(string, tag = "5")]
    pub nonce: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(
    warn,
    ignore(4, "aliases", "veil subscribes by resource name, not by alias")
)]
pub struct Resource {
    #[prost(string, tag = "3")]
    pub name: String,
    #[prost(string, tag = "1")]
    pub version: String,
    #[prost(message, optional, tag = "2")]
    pub resource: Option<Any>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DiscoveryRequest {
    #[prost(string, tag = "1")]
    pub version_info: String,
    #[prost(message, optional, tag = "2")]
    pub node: Option<Node>,
    #[prost(string, repeated, tag = "3")]
    pub resource_names: Vec<String>,
    #[prost(string, tag = "4")]
    pub type_url: String,
    #[prost(string, tag = "5")]
    pub response_nonce: String,
    #[prost(message, optional, tag = "6")]
    pub error_detail: Option<Status>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, ignore(6, "control_plane", "names the control plane instance"))]
pub struct DiscoveryResponse {
    #[prost(string, tag = "1")]
    pub version_info: String,
    #[prost(message, repeated, tag = "2")]
    pub resources: Vec<Any>,
    #[prost(string, tag = "4")]
    pub type_url: String,
    #[prost(string, tag = "5")]
    pub nonce: String,
}

// ---------------------------------------------------------------------------
// envoy.config.core.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct Node {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(string, tag = "2")]
    pub cluster: String,
    #[prost(message, optional, tag = "3")]
    pub metadata: Option<Struct>,
    #[prost(message, optional, tag = "4")]
    pub locality: Option<Locality>,
    #[prost(string, tag = "6")]
    pub user_agent_name: String,
    #[prost(string, tag = "7")]
    pub user_agent_version: String,
    #[prost(string, repeated, tag = "10")]
    pub client_features: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct Locality {
    #[prost(string, tag = "1")]
    pub region: String,
    #[prost(string, tag = "2")]
    pub zone: String,
    #[prost(string, tag = "3")]
    pub sub_zone: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("routing and observability metadata; veil reads only some keys of it"))]
pub struct Metadata {
    #[prost(map = "string, message", tag = "1")]
    pub filter_metadata: HashMap<String, Struct>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct Address {
    #[prost(oneof = "address::Address", tags = "1, 2, 3")]
    pub address: Option<address::Address>,
}

pub mod address {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Address {
        #[prost(message, tag = "1")]
        SocketAddress(super::SocketAddress),
        #[prost(message, tag = "2")]
        Pipe(super::Pipe),
        /// Envoy の内部リスナー（ambient の waypoint）
        #[prost(message, tag = "3")]
        EnvoyInternalAddress(super::EnvoyInternalAddress),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct EnvoyInternalAddress {
    #[prost(string, tag = "1")]
    pub server_listener_name: String,
    #[prost(string, tag = "2")]
    pub endpoint_id: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, ignore_default(1, "protocol", warn))]
pub struct SocketAddress {
    #[prost(string, tag = "2")]
    pub address: String,
    #[prost(uint32, tag = "3")]
    pub port_value: u32,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct Pipe {
    #[prost(string, tag = "1")]
    pub path: String,
}

impl Address {
    /// `SocketAddress` を `std::net::SocketAddr` にする（IP リテラルのみ。名前は扱わない）。
    pub fn socket_addr(&self) -> Option<std::net::SocketAddr> {
        match &self.address {
            Some(address::Address::SocketAddress(sa)) => {
                let ip: std::net::IpAddr = sa.address.parse().ok()?;
                // 16 ビットに切り詰めると、別のポートになる
                let port = u16::try_from(sa.port_value).ok()?;
                Some(std::net::SocketAddr::new(ip, port))
            }
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct TransportSocket {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "3")]
    pub typed_config: Option<Any>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(warn(5, "watched_directory"))]
pub struct DataSource {
    #[prost(oneof = "data_source::Specifier", tags = "1, 2, 3, 4")]
    pub specifier: Option<data_source::Specifier>,
}

pub mod data_source {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Specifier {
        #[prost(string, tag = "1")]
        Filename(String),
        #[prost(bytes = "vec", tag = "2")]
        InlineBytes(Vec<u8>),
        #[prost(string, tag = "3")]
        InlineString(String),
        #[prost(string, tag = "4")]
        EnvironmentVariable(String),
    }
}

impl DataSource {
    /// インラインのデータ（ファイル参照は `None`）。
    pub fn inline(&self) -> Option<&[u8]> {
        match &self.specifier {
            Some(data_source::Specifier::InlineBytes(b)) => Some(b),
            Some(data_source::Specifier::InlineString(s)) => Some(s.as_bytes()),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct HeaderValue {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
    #[prost(bytes = "vec", tag = "3")]
    pub raw_value: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct HeaderValueOption {
    #[prost(message, optional, tag = "1")]
    pub header: Option<HeaderValue>,
    #[prost(message, optional, tag = "2")]
    pub append: Option<BoolValue>,
    /// 0 = APPEND_IF_EXISTS_OR_ADD, 1 = ADD_IF_ABSENT, 2 = OVERWRITE_IF_EXISTS_OR_ADD, 3 = OVERWRITE_IF_EXISTS
    #[prost(int32, tag = "3")]
    #[wire(values(0..=3))]
    pub append_action: i32,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct CidrRange {
    #[prost(string, tag = "1")]
    pub address_prefix: String,
    #[prost(message, optional, tag = "2")]
    pub prefix_len: Option<UInt32Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(5, "extra_source_addresses"))]
pub struct BindConfig {
    #[prost(message, optional, tag = "1")]
    pub source_address: Option<SocketAddress>,
}

/// `envoy.type.v3.FractionalPercent`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct FractionalPercent {
    #[prost(uint32, tag = "1")]
    pub numerator: u32,
    /// 0 = HUNDRED, 1 = TEN_THOUSAND, 2 = MILLION
    #[prost(int32, tag = "2")]
    #[wire(values(0..=2))]
    pub denominator: i32,
}

impl FractionalPercent {
    /// 百万分率にする。
    pub fn per_million(&self) -> u32 {
        let n = self.numerator as u64;
        let v = match self.denominator {
            1 => n * 100,
            2 => n,
            _ => n * 10_000,
        };
        v.min(1_000_000) as u32
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(2, "runtime_key"))]
pub struct RuntimeFractionalPercent {
    #[prost(message, optional, tag = "1")]
    pub default_value: Option<FractionalPercent>,
}

// ---------------------------------------------------------------------------
// envoy.config.listener.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
// veil の検出の時間切れは固定で、この 2 欄の指定どおりには動かない（B-1186）
#[wire(warn(15, "listener_filters_timeout"))]
#[wire(warn(17, "continue_on_listener_filters_timeout"))]
#[wire(ignore(
    20,
    "connection_balance_config",
    "only how accepted connections are spread over workers"
))]
#[wire(warn(22, "access_log"))]
#[wire(ignore(
    34,
    "max_connections_to_accept_per_socket_event",
    "only how connections are accepted"
))]
#[wire(warn(5, "per_connection_buffer_limit_bytes"))]
#[wire(warn(6, "metadata"))]
#[wire(warn(7, "deprecated_v1"))]
#[wire(warn(8, "drain_type"))]
#[wire(warn(10, "transparent"))]
#[wire(warn(11, "freebind"))]
#[wire(warn(12, "tcp_fast_open_queue_length"))]
#[wire(warn(13, "socket_options"))]
#[wire(warn(18, "udp_listener_config"))]
#[wire(warn(19, "api_listener"))]
#[wire(warn(21, "reuse_port"))]
#[wire(warn(24, "tcp_backlog_size"))]
#[wire(warn(28, "stat_prefix"))]
#[wire(warn(29, "enable_reuse_port"))]
#[wire(warn(30, "enable_mptcp"))]
#[wire(warn(31, "ignore_global_conn_limit"))]
#[wire(warn(33, "additional_addresses"))]
#[wire(warn(35, "bypass_overload_manager"))]
// フィルタの鎖の取り先が別に在る指定。読まないと鎖の選び方が変わる（`config_discovery` と同じく断る）
#[wire(deny(36, "fcds_config"))]
#[wire(warn(37, "tcp_keepalive"))]
#[wire(warn(38, "per_connection_buffer_high_watermark_timeout"))]
pub struct Listener {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "2")]
    pub address: Option<Address>,
    #[prost(message, repeated, tag = "3")]
    pub filter_chains: Vec<FilterChain>,
    #[prost(message, optional, tag = "4")]
    pub use_original_dst: Option<BoolValue>,
    #[prost(message, optional, tag = "25")]
    pub default_filter_chain: Option<FilterChain>,
    #[prost(message, repeated, tag = "9")]
    pub listener_filters: Vec<ListenerFilter>,
    /// 0 = UNSPECIFIED, 1 = INBOUND, 2 = OUTBOUND
    #[prost(int32, tag = "16")]
    #[wire(values(0..=2), deny)]
    pub traffic_direction: i32,
    #[prost(message, optional, tag = "26")]
    pub bind_to_port: Option<BoolValue>,
    /// 内部リスナー（`listener_specifier` の `internal_listener`）
    #[prost(message, optional, tag = "27")]
    pub internal_listener: Option<Empty>,
    /// フィルタチェーンの選択の matcher（`filter_chain_matcher`。ambient の waypoint）
    #[prost(message, optional, tag = "32")]
    pub filter_chain_matcher: Option<XdsMatcher>,
}

// ---------------------------------------------------------------------------
// xds.type.matcher.v3（フィルタチェーンの選択に使う形だけ）
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct XdsMatcher {
    #[prost(oneof = "xds_matcher::MatcherType", tags = "1, 2")]
    pub matcher_type: Option<xds_matcher::MatcherType>,
    #[prost(message, optional, boxed, tag = "3")]
    pub on_no_match: Option<Box<XdsOnMatch>>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, ignore_default(3, "keep_matching", deny))]
pub struct XdsOnMatch {
    #[prost(oneof = "xds_matcher::OnMatch", tags = "1, 2")]
    pub on_match: Option<xds_matcher::OnMatch>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct XdsMatcherTree {
    #[prost(message, optional, tag = "1")]
    pub input: Option<TypedExtensionConfig>,
    #[prost(oneof = "xds_matcher::TreeType", tags = "2, 3, 4")]
    pub tree_type: Option<xds_matcher::TreeType>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct XdsMatchMap {
    #[prost(map = "string, message", tag = "1")]
    pub map: HashMap<String, XdsOnMatch>,
}

/// `xds.type.matcher.v3.IPMatcher`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct XdsIpMatcher {
    #[prost(message, repeated, tag = "1")]
    pub range_matchers: Vec<XdsIpRangeMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, ignore_default(3, "exclusive", deny))]
pub struct XdsIpRangeMatcher {
    #[prost(message, repeated, tag = "1")]
    pub ranges: Vec<CidrRange>,
    #[prost(message, optional, tag = "2")]
    pub on_match: Option<XdsOnMatch>,
}

pub mod xds_matcher {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum MatcherType {
        /// `matcher_list`（使わない。来たら変換でエラーにする）
        #[prost(message, tag = "1")]
        MatcherList(super::Unparsed),
        #[prost(message, tag = "2")]
        MatcherTree(super::XdsMatcherTree),
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum OnMatch {
        #[prost(message, tag = "1")]
        Matcher(Box<super::XdsMatcher>),
        #[prost(message, tag = "2")]
        Action(super::TypedExtensionConfig),
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum TreeType {
        #[prost(message, tag = "2")]
        ExactMatchMap(super::XdsMatchMap),
        #[prost(message, tag = "3")]
        PrefixMatchMap(super::XdsMatchMap),
        #[prost(message, tag = "4")]
        CustomMatch(super::TypedExtensionConfig),
    }
}

/// `envoy.extensions.transport_sockets.internal_upstream.v3.InternalUpstreamTransport`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    1,
    "passthrough_metadata",
    "veil hands the destination over in the connection context"
))]
pub struct InternalUpstreamTransport {
    #[prost(message, optional, tag = "3")]
    pub transport_socket: Option<TransportSocket>,
}

/// `Cluster.OriginalDstLbConfig`
// `duplicated_attributes` は、2 つの `ignore_default` の同じ重さの語を重複と数える（属性は別の欄の宣言）
#[allow(clippy::duplicated_attributes)]
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore_default(1, "use_http_header", deny))]
#[wire(ignore_default(2, "http_header_name", deny))]
#[wire(ignore(
    4,
    "metadata_key",
    "veil hands the destination over in the connection context"
))]
pub struct OriginalDstLbConfig {
    #[prost(message, optional, tag = "3")]
    pub upstream_port_override: Option<UInt32Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(5, "metadata", "observability metadata"))]
#[wire(warn(9, "transport_socket_connect_timeout"))]
#[wire(deny(4, "use_proxy_proto"))]
pub struct FilterChain {
    #[prost(message, optional, tag = "1")]
    pub filter_chain_match: Option<FilterChainMatch>,
    #[prost(message, repeated, tag = "3")]
    pub filters: Vec<Filter>,
    #[prost(message, optional, tag = "6")]
    pub transport_socket: Option<TransportSocket>,
    #[prost(string, tag = "7")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(4, "address_suffix"))]
#[wire(deny(5, "suffix_len"))]
#[wire(deny(12, "source_type"))]
#[wire(deny(13, "direct_source_prefix_ranges"))]
pub struct FilterChainMatch {
    #[prost(message, optional, tag = "8")]
    pub destination_port: Option<UInt32Value>,
    #[prost(message, repeated, tag = "3")]
    pub prefix_ranges: Vec<CidrRange>,
    #[prost(message, repeated, tag = "6")]
    pub source_prefix_ranges: Vec<CidrRange>,
    #[prost(uint32, repeated, packed = "false", tag = "7")]
    pub source_ports: Vec<u32>,
    #[prost(string, repeated, tag = "11")]
    pub server_names: Vec<String>,
    #[prost(string, tag = "9")]
    pub transport_protocol: String,
    #[prost(string, repeated, tag = "10")]
    pub application_protocols: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(5, "config_discovery"))]
pub struct Filter {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "4")]
    pub typed_config: Option<Any>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
// veil はポートごとの検査の要否を読まず、全部の接続で検出する（B-1186）
#[wire(refuse, warn(4, "filter_disabled"))]
#[wire(deny(5, "config_discovery"))]
pub struct ListenerFilter {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "3")]
    pub typed_config: Option<Any>,
}

// ---------------------------------------------------------------------------
// envoy.config.cluster.v3 / endpoint.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(16, "dns_refresh_rate", "veil does its own DNS resolution"))]
#[wire(warn(17, "dns_lookup_family"))]
#[wire(ignore(
    20,
    "cleanup_interval",
    "only when idle original destination hosts are dropped"
))]
#[wire(warn(23, "ring_hash_lb_config"))]
#[wire(ignore_default(27, "common_lb_config", warn))]
#[wire(ignore(28, "alt_stat_name", "a name for statistics only"))]
#[wire(warn(37, "least_request_lb_config"))]
#[wire(ignore(39, "respect_dns_ttl", "veil does its own DNS resolution"))]
#[wire(warn(41, "load_balancing_policy"))]
#[wire(ignore(55, "typed_dns_resolver_config", "veil does its own DNS resolution"))]
#[wire(warn(56, "round_robin_lb_config"))]
#[wire(ignore(58, "dns_jitter", "veil does its own DNS resolution"))]
#[wire(warn(30, "upstream_connection_options"))]
#[wire(warn(52, "maglev_lb_config"))]
#[wire(deny(59, "transport_socket_matcher"))]
pub struct Cluster {
    #[prost(string, tag = "1")]
    pub name: String,
    /// 0 = STATIC, 1 = STRICT_DNS, 2 = LOGICAL_DNS, 3 = EDS, 4 = ORIGINAL_DST
    #[prost(int32, tag = "2")]
    #[wire(values(0..=4))]
    pub r#type: i32,
    #[prost(message, optional, tag = "3")]
    pub eds_cluster_config: Option<EdsClusterConfig>,
    #[prost(message, optional, tag = "4")]
    pub connect_timeout: Option<Duration>,
    /// 0 = ROUND_ROBIN, 1 = LEAST_REQUEST, 2 = RING_HASH, 3 = RANDOM, 5 = MAGLEV, 6 = CLUSTER_PROVIDED
    #[prost(int32, tag = "6")]
    #[wire(values(0..=3, 5, 6))]
    pub lb_policy: i32,
    #[prost(message, optional, tag = "33")]
    pub load_assignment: Option<ClusterLoadAssignment>,
    #[prost(message, optional, tag = "10")]
    pub circuit_breakers: Option<CircuitBreakers>,
    #[prost(map = "string, message", tag = "36")]
    pub typed_extension_protocol_options: HashMap<String, Any>,
    #[prost(message, optional, tag = "19")]
    pub outlier_detection: Option<OutlierDetection>,
    #[prost(message, optional, tag = "21")]
    pub upstream_bind_config: Option<BindConfig>,
    #[prost(message, optional, tag = "24")]
    pub transport_socket: Option<TransportSocket>,
    #[prost(message, optional, tag = "25")]
    pub metadata: Option<Metadata>,
    #[prost(message, repeated, tag = "43")]
    pub transport_socket_matches: Vec<TransportSocketMatch>,
    #[prost(message, optional, tag = "34")]
    pub original_dst_lb_config: Option<OriginalDstLbConfig>,
    /// 上流のネットワークフィルタ。veil が自分でする istio の metadata exchange のほかは、指摘する（`translate::cluster`）
    #[prost(message, repeated, tag = "40")]
    pub filters: Vec<UpstreamFilter>,
    /// 拡張のクラスタの種類。在れば `type` は送られない（`translate::cluster`）
    #[prost(message, optional, tag = "38")]
    pub cluster_type: Option<CustomClusterType>,
}

/// `envoy.config.cluster.v3.Cluster.CustomClusterType`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(
    warn,
    ignore(2, "typed_config", "veil does not run extension clusters")
)]
pub struct CustomClusterType {
    #[prost(string, tag = "1")]
    pub name: String,
}

/// `envoy.config.cluster.v3.Filter`。受け口の [`Filter`] とは番号が違う（`typed_config` はこちらが 2、受け口は 4）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, ignore(1, "name", "the filter is identified by its type URL"))]
#[wire(deny(3, "config_discovery"))]
pub struct UpstreamFilter {
    #[prost(message, optional, tag = "2")]
    pub typed_config: Option<Any>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, ignore(1, "eds_config", "veil subscribes to endpoints over ADS"))]
pub struct EdsClusterConfig {
    #[prost(string, tag = "2")]
    pub service_name: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, ignore(1, "name", "a label; endpoints are matched by `match`"))]
pub struct TransportSocketMatch {
    #[prost(message, optional, tag = "2")]
    pub r#match: Option<Struct>,
    #[prost(message, optional, tag = "3")]
    pub transport_socket: Option<TransportSocket>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct CircuitBreakers {
    #[prost(message, repeated, tag = "1")]
    pub thresholds: Vec<Thresholds>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(6, "track_remaining", "only statistics of the remaining budget"))]
#[wire(warn(8, "retry_budget"))]
pub struct Thresholds {
    #[prost(int32, tag = "1")]
    #[wire(values(0..=1))]
    pub priority: i32,
    #[prost(message, optional, tag = "2")]
    pub max_connections: Option<UInt32Value>,
    #[prost(message, optional, tag = "3")]
    pub max_pending_requests: Option<UInt32Value>,
    #[prost(message, optional, tag = "4")]
    pub max_requests: Option<UInt32Value>,
    #[prost(message, optional, tag = "5")]
    pub max_retries: Option<UInt32Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    5,
    "enforcing_consecutive_5xx",
    "veil ejects on the consecutive count alone"
))]
#[wire(ignore(6, "enforcing_success_rate", "veil has no success rate ejection"))]
#[wire(ignore(
    11,
    "enforcing_consecutive_gateway_failure",
    "veil ejects on the consecutive count alone"
))]
#[wire(ignore(
    12,
    "split_external_local_origin_errors",
    "veil counts both kinds of failure together"
))]
#[wire(ignore(
    13,
    "consecutive_local_origin_failure",
    "veil counts both kinds of failure together"
))]
#[wire(warn(14, "enforcing_consecutive_local_origin_failure"))]
#[wire(warn(15, "enforcing_local_origin_success_rate"))]
pub struct OutlierDetection {
    #[prost(message, optional, tag = "1")]
    pub consecutive_5xx: Option<UInt32Value>,
    #[prost(message, optional, tag = "2")]
    pub interval: Option<Duration>,
    #[prost(message, optional, tag = "3")]
    pub base_ejection_time: Option<Duration>,
    #[prost(message, optional, tag = "4")]
    pub max_ejection_percent: Option<UInt32Value>,
    #[prost(message, optional, tag = "10")]
    pub consecutive_gateway_failure: Option<UInt32Value>,
    /// 外す時間の上限（既定は 300 秒と `base_ejection_time` の大きい方。B-728）
    #[prost(message, optional, tag = "21")]
    pub max_ejection_time: Option<Duration>,
    /// 外す時間に足すゆらぎの上限（既定 0。B-728）
    #[prost(message, optional, tag = "22")]
    pub max_ejection_time_jitter: Option<Duration>,
    /// 外れているものが無ければ上限を超えても 1 つは外す（既定 false。B-733）
    #[prost(message, optional, tag = "25")]
    pub always_eject_one_host: Option<BoolValue>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct ClusterLoadAssignment {
    #[prost(string, tag = "1")]
    pub cluster_name: String,
    #[prost(message, repeated, tag = "2")]
    pub endpoints: Vec<LocalityLbEndpoints>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
// locality の重みは locality weighted LB の時だけ意味を持ち、その指定は `Cluster.common_lb_config` の警告に出る
#[wire(warn)]
#[wire(ignore(
    3,
    "load_balancing_weight",
    "only used with locality weighted load balancing, which Cluster.common_lb_config shows"
))]
pub struct LocalityLbEndpoints {
    #[prost(message, optional, tag = "1")]
    pub locality: Option<Locality>,
    #[prost(message, repeated, tag = "2")]
    pub lb_endpoints: Vec<LbEndpoint>,
    #[prost(uint32, tag = "5")]
    pub priority: u32,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct LbEndpoint {
    #[prost(message, optional, tag = "1")]
    pub endpoint: Option<Endpoint>,
    /// 0 = UNKNOWN, 1 = HEALTHY, 2 = UNHEALTHY, 3 = DRAINING, 4 = TIMEOUT, 5 = DEGRADED
    #[prost(int32, tag = "2")]
    #[wire(values(0..=5))]
    pub health_status: i32,
    #[prost(message, optional, tag = "3")]
    pub metadata: Option<Metadata>,
    #[prost(message, optional, tag = "4")]
    pub load_balancing_weight: Option<UInt32Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, warn(3, "hostname"))]
#[wire(warn(4, "additional_addresses"))]
pub struct Endpoint {
    #[prost(message, optional, tag = "1")]
    pub address: Option<Address>,
}

/// `envoy.extensions.upstreams.http.v3.HttpProtocolOptions`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(deny(6, "http_filters"))]
pub struct HttpProtocolOptions {
    #[prost(message, optional, tag = "1")]
    pub common_http_protocol_options: Option<CommonHttpProtocolOptions>,
    /// auto_sni・auto_san_validation（B-375）
    #[prost(message, optional, tag = "2")]
    pub upstream_http_protocol_options: Option<UpstreamHttpProtocolOptions>,
    #[prost(
        oneof = "http_protocol_options::UpstreamProtocolOptions",
        tags = "3, 4, 5"
    )]
    pub upstream_protocol_options: Option<http_protocol_options::UpstreamProtocolOptions>,
}

pub mod http_protocol_options {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum UpstreamProtocolOptions {
        #[prost(message, tag = "3")]
        ExplicitHttpConfig(super::ExplicitHttpConfig),
        #[prost(message, tag = "4")]
        UseDownstreamProtocolConfig(super::UseDownstreamHttpConfig),
        #[prost(message, tag = "5")]
        AutoConfig(super::AutoHttpConfig),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    1,
    "http_protocol_options",
    "HTTP/1.1 is chosen when http2_protocol_options is absent; no HTTP/1.1 setting is applied"
))]
pub struct ExplicitHttpConfig {
    /// 在れば上流は HTTP/2（中の設定は使わない）
    #[prost(message, optional, tag = "2")]
    pub http2_protocol_options: Option<Http2ProtocolOptions>,
}

/// 中の欄はどれも読まない（上流の版は、要求の版に合わせる）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    1,
    "http_protocol_options",
    "veil has no HTTP/1.1 settings for upstreams"
))]
#[wire(ignore_default(2, "http2_protocol_options", warn))]
pub struct UseDownstreamHttpConfig {}

/// `HttpProtocolOptions.AutoHttpConfig`（ALPN で版を選ぶ指定。veil は要求の版に合わせる）
// `duplicated_attributes` は、2 つの `ignore_default` の同じ重さの語を重複と数える（属性は別の欄の宣言）
#[allow(clippy::duplicated_attributes)]
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore_default(1, "http_protocol_options", warn))]
#[wire(ignore_default(2, "http2_protocol_options", warn))]
pub struct AutoHttpConfig {}

/// `envoy.config.core.v3.Http2ProtocolOptions`（中の設定は使わないので、在る事だけを読む）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    5,
    "allow_connect",
    "veil does not open extended CONNECT streams to upstreams"
))]
#[wire(warn(2, "max_concurrent_streams"))]
#[wire(warn(3, "initial_stream_window_size"))]
#[wire(warn(4, "initial_connection_window_size"))]
#[wire(warn(15, "connection_keepalive"))]
pub struct Http2ProtocolOptions {}

/// `envoy.config.core.v3.UpstreamHttpProtocolOptions`（B-375。`override_auto_sni_header` は読まないので断る側）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(deny(3, "override_auto_sni_header"))]
pub struct UpstreamHttpProtocolOptions {
    #[prost(bool, tag = "1")]
    pub auto_sni: bool,
    #[prost(bool, tag = "2")]
    pub auto_san_validation: bool,
}

/// `envoy.config.core.v3.HttpProtocolOptions`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(2, "max_headers_count"))]
#[wire(warn(3, "max_connection_duration"))]
#[wire(warn(4, "max_stream_duration"))]
#[wire(warn(5, "headers_with_underscores_action"))]
#[wire(warn(7, "max_response_headers_kb"))]
#[wire(warn(8, "max_connection_duration_jitter"))]
pub struct CommonHttpProtocolOptions {
    #[prost(message, optional, tag = "1")]
    pub idle_timeout: Option<Duration>,
    #[prost(message, optional, tag = "6")]
    pub max_requests_per_connection: Option<UInt32Value>,
}

/// `envoy.extensions.filters.network.mongo_proxy.v3.MongoProxy`。読むのは、要求の扱いを変える欄だけ
/// （`translate::observing_mongo_proxy`）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(1, "stat_prefix", "a name for statistics only"))]
#[wire(ignore(2, "access_log", "the path of an observability log"))]
#[wire(ignore(5, "commands", "names for statistics only"))]
pub struct MongoProxy {
    #[prost(message, optional, tag = "3")]
    pub delay: Option<Unparsed>,
    #[prost(bool, tag = "4")]
    pub emit_dynamic_metadata: bool,
}

/// 中身の無いメッセージ（`google.protobuf.Empty` と同じ形。存在だけを見る）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct Empty {}

/// 中身を読まないメッセージ: 在る事だけを見て、設定を断るか安全な側へ倒す欄の型（中の欄を指摘しても、何も足されない）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(opaque("veil only checks that it is present, then refuses it or takes the safe side"))]
pub struct Unparsed {}

// ---------------------------------------------------------------------------
// envoy.config.route.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(7, "validate_clusters", "an unknown cluster answers 503"))]
#[wire(ignore(
    11,
    "max_direct_response_body_size_bytes",
    "veil does not limit direct response bodies"
))]
#[wire(deny(3, "internal_only_headers"))]
#[wire(deny(9, "vhds"))]
#[wire(warn(10, "most_specific_header_mutations_wins"))]
#[wire(warn(12, "cluster_specifier_plugins"))]
#[wire(warn(13, "request_mirror_policies"))]
#[wire(deny(15, "ignore_path_parameters_in_path_matching"))]
#[wire(deny(16, "typed_per_filter_config"))]
#[wire(ignore(17, "metadata", "observability metadata"))]
#[wire(deny(18, "vhost_header"))]
pub struct RouteConfiguration {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, repeated, tag = "2")]
    pub virtual_hosts: Vec<VirtualHost>,
    #[prost(message, repeated, tag = "4")]
    pub response_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "5")]
    pub response_headers_to_remove: Vec<String>,
    #[prost(message, repeated, tag = "6")]
    pub request_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "8")]
    pub request_headers_to_remove: Vec<String>,
    #[prost(bool, tag = "14")]
    pub ignore_port_in_host_matching: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(5, "virtual_clusters", "statistics only"))]
#[wire(warn(6, "rate_limits"))]
#[wire(warn(17, "hedge_policy"))]
#[wire(warn(18, "per_request_buffer_limit_bytes"))]
#[wire(ignore(
    19,
    "include_attempt_count_in_response",
    "only adds a response header with the attempt count"
))]
#[wire(warn(20, "retry_policy_typed_config"))]
#[wire(deny(21, "matcher"))]
#[wire(warn(22, "request_mirror_policies"))]
#[wire(ignore(
    23,
    "include_is_timeout_retry_header",
    "only adds a request header that tells about a timeout retry"
))]
#[wire(ignore(24, "metadata", "observability metadata"))]
#[wire(warn(25, "request_body_buffer_limit"))]
pub struct VirtualHost {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, repeated, tag = "2")]
    pub domains: Vec<String>,
    #[prost(message, repeated, tag = "3")]
    pub routes: Vec<Route>,
    /// `TlsRequirementType`（0 = NONE・1 = EXTERNAL_ONLY・2 = ALL）
    #[prost(int32, tag = "4")]
    #[wire(values(0..=2))]
    pub require_tls: i32,
    #[prost(message, repeated, tag = "7")]
    pub request_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "13")]
    pub request_headers_to_remove: Vec<String>,
    #[prost(message, repeated, tag = "10")]
    pub response_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "11")]
    pub response_headers_to_remove: Vec<String>,
    #[prost(message, optional, tag = "8")]
    pub cors: Option<CorsPolicy>,
    #[prost(map = "string, message", tag = "15")]
    pub typed_per_filter_config: HashMap<String, Any>,
    #[prost(bool, tag = "14")]
    pub include_request_attempt_count: bool,
    #[prost(message, optional, tag = "16")]
    pub retry_policy: Option<RetryPolicy>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, ignore(4, "metadata", "observability metadata"))]
#[wire(ignore(15, "tracing", "observability only"))]
#[wire(warn(16, "per_request_buffer_limit_bytes"))]
#[wire(deny(17, "filter_action"))]
#[wire(ignore(19, "stat_prefix", "a name for statistics only"))]
#[wire(warn(20, "request_body_buffer_limit"))]
pub struct Route {
    #[prost(string, tag = "14")]
    pub name: String,
    #[prost(message, optional, tag = "1")]
    pub r#match: Option<RouteMatch>,
    #[prost(message, optional, tag = "5")]
    pub decorator: Option<Decorator>,
    #[prost(map = "string, message", tag = "13")]
    pub typed_per_filter_config: HashMap<String, Any>,
    #[prost(message, repeated, tag = "9")]
    pub request_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "12")]
    pub request_headers_to_remove: Vec<String>,
    #[prost(message, repeated, tag = "10")]
    pub response_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "11")]
    pub response_headers_to_remove: Vec<String>,
    #[prost(oneof = "route::Action", tags = "2, 3, 7, 18")]
    pub action: Option<route::Action>,
}

pub mod route {
    // 理由付き allow: prost の oneof（Envoy の Route.action の写し）。設定の受信時に 1 回デコードするだけで、
    // 箱に入れると生成コードの形（prost の oneof の型）と食い違う。
    #[allow(clippy::large_enum_variant)]
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Action {
        #[prost(message, tag = "2")]
        Route(super::RouteAction),
        #[prost(message, tag = "3")]
        Redirect(super::RedirectAction),
        #[prost(message, tag = "7")]
        DirectResponse(super::DirectResponseAction),
        #[prost(message, tag = "18")]
        NonForwardingAction(super::Empty),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct Decorator {
    #[prost(string, tag = "1")]
    pub operation: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct RouteMatch {
    #[prost(message, optional, tag = "4")]
    pub case_sensitive: Option<BoolValue>,
    #[prost(message, optional, tag = "9")]
    pub runtime_fraction: Option<RuntimeFractionalPercent>,
    #[prost(message, repeated, tag = "6")]
    pub headers: Vec<HeaderMatcher>,
    #[prost(message, repeated, tag = "7")]
    pub query_parameters: Vec<QueryParameterMatcher>,
    #[prost(message, optional, tag = "8")]
    pub grpc: Option<Empty>,
    /// 読むのは検証済みの JWT の payload への条件だけ（`super::rbac::claim_match`。B-1023）
    #[prost(message, repeated, tag = "13")]
    pub dynamic_metadata: Vec<super::rbac::MetadataMatcher>,
    // 読めない条件。在る事だけを見て、設定を断る（`super::translate::path_match`。B-1023）
    #[prost(message, optional, tag = "11")]
    pub tls_context: Option<Unparsed>,
    #[prost(message, repeated, tag = "16")]
    pub filter_state: Vec<Unparsed>,
    #[prost(message, repeated, tag = "17")]
    pub cookies: Vec<Unparsed>,
    #[prost(oneof = "route_match::PathSpecifier", tags = "1, 2, 10, 12, 14, 15")]
    pub path_specifier: Option<route_match::PathSpecifier>,
}

pub mod route_match {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum PathSpecifier {
        #[prost(string, tag = "1")]
        Prefix(String),
        #[prost(string, tag = "2")]
        Path(String),
        #[prost(message, tag = "10")]
        SafeRegex(super::RegexMatcher),
        #[prost(message, tag = "12")]
        ConnectMatcher(super::Empty),
        #[prost(string, tag = "14")]
        PathSeparatedPrefix(String),
        /// 読めない（在れば設定を断る）
        #[prost(message, tag = "15")]
        PathMatchPolicy(super::Unparsed),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct HeaderMatcher {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(bool, tag = "8")]
    pub invert_match: bool,
    #[prost(bool, tag = "14")]
    pub treat_missing_header_as_empty: bool,
    #[prost(
        oneof = "header_matcher::Specifier",
        tags = "4, 6, 11, 7, 9, 10, 12, 13"
    )]
    pub specifier: Option<header_matcher::Specifier>,
}

pub mod header_matcher {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Specifier {
        #[prost(string, tag = "4")]
        ExactMatch(String),
        #[prost(message, tag = "6")]
        RangeMatch(super::Int64Range),
        #[prost(message, tag = "11")]
        SafeRegexMatch(super::RegexMatcher),
        #[prost(bool, tag = "7")]
        PresentMatch(bool),
        #[prost(string, tag = "9")]
        PrefixMatch(String),
        #[prost(string, tag = "10")]
        SuffixMatch(String),
        #[prost(string, tag = "12")]
        ContainsMatch(String),
        #[prost(message, tag = "13")]
        StringMatch(super::StringMatcher),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct QueryParameterMatcher {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(oneof = "query_parameter_matcher::Specifier", tags = "5, 6")]
    pub specifier: Option<query_parameter_matcher::Specifier>,
}

pub mod query_parameter_matcher {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Specifier {
        #[prost(message, tag = "5")]
        StringMatch(super::StringMatcher),
        #[prost(bool, tag = "6")]
        PresentMatch(bool),
    }
}

/// `envoy.type.v3.Int64Range`（`start <= 値 < end`）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct Int64Range {
    #[prost(int64, tag = "1")]
    pub start: i64,
    #[prost(int64, tag = "2")]
    pub end: i64,
}

/// `envoy.type.matcher.v3.StringMatcher`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct StringMatcher {
    #[prost(bool, tag = "6")]
    pub ignore_case: bool,
    #[prost(oneof = "string_matcher::Pattern", tags = "1, 2, 3, 5, 7, 8")]
    pub pattern: Option<string_matcher::Pattern>,
}

pub mod string_matcher {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Pattern {
        #[prost(string, tag = "1")]
        Exact(String),
        #[prost(string, tag = "2")]
        Prefix(String),
        #[prost(string, tag = "3")]
        Suffix(String),
        #[prost(message, tag = "5")]
        SafeRegex(super::RegexMatcher),
        #[prost(string, tag = "7")]
        Contains(String),
        /// 読めない（在れば設定を断る。B-1023）
        #[prost(message, tag = "8")]
        Custom(super::Unparsed),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(1, "google_re2", "a deprecated engine choice that has no effect"))]
pub struct RegexMatcher {
    #[prost(string, tag = "2")]
    pub regex: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore_default(23, "max_grpc_timeout", warn))]
#[wire(warn(36, "max_stream_duration"))]
#[wire(warn(38, "append_x_forwarded_host"))]
// 変換しても読む所が無かった（B-1217）。実装するまで読まない欄として扱う
#[wire(warn(7, "auto_host_rewrite"))]
#[wire(deny(4, "metadata_match"))]
#[wire(warn(11, "priority"))]
#[wire(warn(13, "rate_limits"))]
#[wire(warn(14, "include_vh_rate_limits"))]
#[wire(deny(26, "internal_redirect_action"))]
#[wire(warn(27, "hedge_policy"))]
#[wire(warn(28, "grpc_timeout_offset"))]
#[wire(deny(29, "host_rewrite_header"))]
#[wire(ignore(
    31,
    "max_internal_redirects",
    "veil never follows a redirect itself, whatever this limit says"
))]
#[wire(warn(33, "retry_policy_typed_config"))]
#[wire(deny(34, "internal_redirect_policy"))]
#[wire(deny(35, "host_rewrite_path_regex"))]
#[wire(deny(37, "cluster_specifier_plugin"))]
#[wire(deny(39, "inline_cluster_specifier_plugin"))]
#[wire(warn(40, "early_data_policy"))]
#[wire(deny(41, "path_rewrite_policy"))]
#[wire(warn(42, "flush_timeout"))]
#[wire(deny(44, "host_rewrite"))]
#[wire(deny(45, "path_rewrite"))]
pub struct RouteAction {
    #[prost(oneof = "route_action::ClusterSpecifier", tags = "1, 2, 3")]
    pub cluster_specifier: Option<route_action::ClusterSpecifier>,
    #[prost(string, tag = "5")]
    pub prefix_rewrite: String,
    #[prost(message, optional, tag = "32")]
    pub regex_rewrite: Option<RegexMatchAndSubstitute>,
    #[prost(message, optional, tag = "8")]
    pub timeout: Option<Duration>,
    #[prost(message, optional, tag = "24")]
    pub idle_timeout: Option<Duration>,
    #[prost(message, optional, tag = "9")]
    pub retry_policy: Option<RetryPolicy>,
    #[prost(message, repeated, tag = "30")]
    pub request_mirror_policies: Vec<RequestMirrorPolicy>,
    #[prost(message, repeated, tag = "15")]
    pub hash_policy: Vec<HashPolicy>,
    #[prost(message, optional, tag = "17")]
    pub cors: Option<CorsPolicy>,
    #[prost(message, repeated, tag = "25")]
    pub upgrade_configs: Vec<UpgradeConfig>,
    /// クラスタが無いときの応答（0 = 503、1 = 404、2 = 500。Istio は Gateway API の無効な backendRef に 500）
    #[prost(int32, tag = "20")]
    #[wire(values(0..=2))]
    pub cluster_not_found_response_code: i32,
    #[prost(oneof = "route_action::HostRewrite", tags = "6")]
    pub host_rewrite: Option<route_action::HostRewrite>,
}

pub mod route_action {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum ClusterSpecifier {
        #[prost(string, tag = "1")]
        Cluster(String),
        #[prost(string, tag = "2")]
        ClusterHeader(String),
        #[prost(message, tag = "3")]
        WeightedClusters(super::WeightedCluster),
    }

    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum HostRewrite {
        #[prost(string, tag = "6")]
        HostRewriteLiteral(String),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct RegexMatchAndSubstitute {
    #[prost(message, optional, tag = "1")]
    pub pattern: Option<RegexMatcher>,
    #[prost(string, tag = "2")]
    pub substitution: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(2, "runtime_key_prefix", "veil has no runtime"))]
#[wire(warn(4, "header_name"))]
#[wire(warn(5, "use_hash_policy"))]
pub struct WeightedCluster {
    #[prost(message, repeated, tag = "1")]
    pub clusters: Vec<ClusterWeight>,
    #[prost(message, optional, tag = "3")]
    pub total_weight: Option<UInt32Value>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "metadata_match"))]
#[wire(deny(10, "typed_per_filter_config"))]
#[wire(deny(12, "cluster_header"))]
pub struct ClusterWeight {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "2")]
    pub weight: Option<UInt32Value>,
    #[prost(message, repeated, tag = "4")]
    pub request_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "9")]
    pub request_headers_to_remove: Vec<String>,
    #[prost(message, repeated, tag = "5")]
    pub response_headers_to_add: Vec<HeaderValueOption>,
    #[prost(string, repeated, tag = "6")]
    pub response_headers_to_remove: Vec<String>,
    // B-1187: oneof `host_rewrite_specifier` の唯一の項目（空は指定なし）。istiod は、重みつき宛先の
    // `headers.request.set` の `Host`・`:authority` をここに入れる
    #[prost(string, tag = "11")]
    pub host_rewrite_literal: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore(
    5,
    "retry_host_predicate",
    "veil avoids the hosts it has already tried"
))]
#[wire(ignore(
    6,
    "host_selection_retry_max_attempts",
    "veil avoids the hosts it has already tried"
))]
#[wire(warn(4, "retry_priority"))]
#[wire(warn(8, "retry_back_off"))]
pub struct RetryPolicy {
    #[prost(string, tag = "1")]
    pub retry_on: String,
    #[prost(message, optional, tag = "2")]
    pub num_retries: Option<UInt32Value>,
    #[prost(message, optional, tag = "3")]
    pub per_try_timeout: Option<Duration>,
    #[prost(uint32, repeated, tag = "7")]
    pub retriable_status_codes: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(
    warn,
    ignore(4, "trace_sampled", "only the tracing of mirrored requests")
)]
pub struct RequestMirrorPolicy {
    #[prost(string, tag = "1")]
    pub cluster: String,
    #[prost(message, optional, tag = "3")]
    pub runtime_fraction: Option<RuntimeFractionalPercent>,
    /// Host に `-shadow` を付けない（Istio は true）
    #[prost(bool, tag = "6")]
    pub disable_shadow_host_suffix_append: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, warn(4, "terminal"))]
pub struct HashPolicy {
    #[prost(oneof = "hash_policy::Specifier", tags = "1, 2, 3, 5")]
    pub specifier: Option<hash_policy::Specifier>,
}

pub mod hash_policy {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(warn)]
    pub struct Header {
        #[prost(string, tag = "1")]
        pub header_name: String,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(warn)]
    #[wire(warn(2, "ttl"))]
    #[wire(warn(3, "path"))]
    #[wire(warn(4, "attributes"))]
    pub struct Cookie {
        #[prost(string, tag = "1")]
        pub name: String,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(warn)]
    pub struct ConnectionProperties {
        #[prost(bool, tag = "1")]
        pub source_ip: bool,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(warn)]
    pub struct QueryParameter {
        #[prost(string, tag = "1")]
        pub name: String,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum Specifier {
        #[prost(message, tag = "1")]
        Header(Header),
        #[prost(message, tag = "2")]
        Cookie(Cookie),
        #[prost(message, tag = "3")]
        ConnectionProperties(ConnectionProperties),
        #[prost(message, tag = "5")]
        QueryParameter(QueryParameter),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct UpgradeConfig {
    #[prost(string, tag = "1")]
    pub upgrade_type: String,
    #[prost(message, optional, tag = "2")]
    pub enabled: Option<BoolValue>,
    /// CONNECT を終端する（中身は使わない）
    #[prost(message, optional, tag = "3")]
    pub connect_config: Option<ConnectConfig>,
}

/// `RouteAction.UpgradeConfig.ConnectConfig`（在る事だけを読む。istiod は `{}` を送る）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(1, "proxy_protocol_config"))]
#[wire(deny(2, "allow_post"))]
pub struct ConnectConfig {}

/// `envoy.config.route.v3.CorsPolicy`（`VirtualHost.cors`・`RouteAction.cors`）。`typed_per_filter_config` で来る
/// [`CorsFilterPolicy`] とは番号が違うので、型を分ける（B-1174）。
///
/// `filter_enabled` は、値を見て扱う（`translate` の `cors_enabled`。1〜99% は効かせず、NACK の理由に載せる）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(10, "shadow_enabled"))]
#[wire(warn(12, "allow_private_network_access"))]
pub struct CorsPolicy {
    #[prost(message, repeated, tag = "11")]
    pub allow_origin_string_match: Vec<StringMatcher>,
    #[prost(string, tag = "2")]
    pub allow_methods: String,
    #[prost(string, tag = "3")]
    pub allow_headers: String,
    #[prost(string, tag = "4")]
    pub expose_headers: String,
    #[prost(string, tag = "5")]
    pub max_age: String,
    #[prost(message, optional, tag = "6")]
    pub allow_credentials: Option<BoolValue>,
    #[prost(message, optional, tag = "9")]
    pub filter_enabled: Option<RuntimeFractionalPercent>,
    #[prost(message, optional, tag = "13")]
    pub forward_not_matching_preflights: Option<BoolValue>,
}

/// `envoy.config.route.v3.FilterConfig`（`typed_per_filter_config` の値の包み。フィルタを切る・任意の指定にする）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct RouteFilterConfig {
    #[prost(message, optional, tag = "1")]
    pub config: Option<Any>,
    #[prost(bool, tag = "2")]
    pub is_optional: bool,
    #[prost(bool, tag = "3")]
    pub disabled: bool,
}

/// `envoy.extensions.filters.http.cors.v3.CorsPolicy`（istiod が `typed_per_filter_config` で送る形）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(8, "shadow_enabled"))]
#[wire(warn(9, "allow_private_network_access"))]
pub struct CorsFilterPolicy {
    #[prost(message, repeated, tag = "1")]
    pub allow_origin_string_match: Vec<StringMatcher>,
    #[prost(string, tag = "2")]
    pub allow_methods: String,
    #[prost(string, tag = "3")]
    pub allow_headers: String,
    #[prost(string, tag = "4")]
    pub expose_headers: String,
    #[prost(string, tag = "5")]
    pub max_age: String,
    #[prost(message, optional, tag = "6")]
    pub allow_credentials: Option<BoolValue>,
    #[prost(message, optional, tag = "7")]
    pub filter_enabled: Option<RuntimeFractionalPercent>,
    #[prost(message, optional, tag = "10")]
    pub forward_not_matching_preflights: Option<BoolValue>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(9, "regex_rewrite"))]
#[wire(deny(10, "path_rewrite"))]
pub struct RedirectAction {
    #[prost(string, tag = "1")]
    pub host_redirect: String,
    #[prost(uint32, tag = "8")]
    pub port_redirect: u32,
    /// 0 = 301, 1 = 302, 2 = 303, 3 = 307, 4 = 308
    #[prost(int32, tag = "3")]
    #[wire(values(0..=4))]
    pub response_code: i32,
    #[prost(bool, tag = "6")]
    pub strip_query: bool,
    #[prost(bool, tag = "4")]
    pub https_redirect: bool,
    #[prost(string, tag = "7")]
    pub scheme_redirect: String,
    #[prost(string, tag = "2")]
    pub path_redirect: String,
    #[prost(string, tag = "5")]
    pub prefix_rewrite: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "body_format"))]
pub struct DirectResponseAction {
    #[prost(uint32, tag = "1")]
    pub status: u32,
    #[prost(message, optional, tag = "2")]
    pub body: Option<DataSource>,
}

// ---------------------------------------------------------------------------
// envoy.extensions.filters.network.*
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(ignore_default(9, "http2_protocol_options", warn))]
#[wire(ignore(18, "proxy_100_continue", "veil answers 100-continue itself"))]
#[wire(warn(25, "internal_address_config"))]
#[wire(warn(28, "request_timeout"))]
#[wire(warn(34, "server_header_transformation"))]
#[wire(ignore(36, "request_id_extension", "veil generates x-request-id itself"))]
#[wire(warn(41, "request_headers_timeout"))]
#[wire(warn(51, "append_x_forwarded_port"))]
#[wire(warn(6, "add_user_agent"))]
#[wire(warn(8, "http_protocol_options"))]
#[wire(warn(12, "drain_timeout"))]
#[wire(warn(20, "represent_ipv4_remote_address_as_ipv4_mapped_ipv6"))]
#[wire(warn(21, "skip_xff_append"))]
#[wire(warn(22, "via"))]
#[wire(warn(26, "delayed_close_timeout"))]
#[wire(warn(29, "max_request_headers_kb"))]
#[wire(deny(31, "scoped_routes"))]
#[wire(warn(32, "preserve_external_request_id"))]
#[wire(warn(37, "always_set_request_id_in_response"))]
#[wire(warn(38, "local_reply_config"))]
#[wire(deny(39, "strip_matching_host_port"))]
#[wire(warn(40, "stream_error_on_invalid_http_message"))]
#[wire(deny(42, "strip_any_host_port"))]
// フィルタとルートの前にパスを替える指定。認可が見るパスが変わるので、読まないまま通さない
#[wire(deny(43, "path_normalization_options"))]
#[wire(warn(44, "http3_protocol_options"))]
#[wire(deny(46, "original_ip_detection_extensions"))]
#[wire(deny(47, "strip_trailing_host_dot"))]
#[wire(warn(48, "scheme_header_transformation"))]
#[wire(warn(49, "proxy_status_config"))]
#[wire(deny(50, "typed_header_validation_config"))]
#[wire(deny(52, "early_header_mutation_extensions"))]
#[wire(warn(53, "add_proxy_protocol_connection_state"))]
#[wire(warn(54, "access_log_flush_interval"))]
#[wire(warn(55, "flush_access_log_on_new_request"))]
#[wire(warn(56, "access_log_options"))]
#[wire(warn(57, "append_local_overload"))]
#[wire(warn(58, "http1_safe_max_connection_duration"))]
#[wire(warn(59, "stream_flush_timeout"))]
#[wire(deny(60, "forward_client_cert_matcher"))]
#[wire(warn(61, "forward_proto_config"))]
#[wire(warn(62, "drain_timeout_jitter"))]
pub struct HttpConnectionManager {
    /// 0 = AUTO, 1 = HTTP1, 2 = HTTP2
    #[prost(int32, tag = "1")]
    #[wire(values(0..=2), deny)]
    pub codec_type: i32,
    #[prost(message, repeated, tag = "13")]
    pub access_log: Vec<crate::mesh::accesslog::AccessLogProto>,
    #[prost(string, tag = "2")]
    pub stat_prefix: String,
    #[prost(message, repeated, tag = "5")]
    pub http_filters: Vec<HttpFilter>,
    #[prost(message, optional, tag = "7")]
    pub tracing: Option<crate::mesh::tracing::HcmTracingFull>,
    #[prost(string, tag = "10")]
    pub server_name: String,
    #[prost(message, optional, tag = "24")]
    pub stream_idle_timeout: Option<Duration>,
    #[prost(message, optional, tag = "14")]
    pub use_remote_address: Option<BoolValue>,
    /// X-Forwarded-For の右から信頼するホップの数（F-236 の F3）
    #[prost(uint32, tag = "19")]
    pub xff_num_trusted_hops: u32,
    /// RFC 3986 のパスの正規化（F-236 の F5）
    #[prost(message, optional, tag = "30")]
    pub normalize_path: Option<BoolValue>,
    #[prost(bool, tag = "33")]
    pub merge_slashes: bool,
    /// 0 = IMPLEMENTATION_SPECIFIC_DEFAULT, 1 = KEEP_UNCHANGED, 2 = REJECT_REQUEST,
    /// 3 = UNESCAPE_AND_REDIRECT, 4 = UNESCAPE_AND_FORWARD
    #[prost(int32, tag = "45")]
    #[wire(values(0..=4), deny)]
    pub path_with_escaped_slashes_action: i32,
    #[prost(message, optional, tag = "15")]
    pub generate_request_id: Option<BoolValue>,
    /// 0 = SANITIZE, 1 = FORWARD_ONLY, 2 = APPEND_FORWARD, 3 = SANITIZE_SET, 4 = ALWAYS_FORWARD_ONLY
    #[prost(int32, tag = "16")]
    #[wire(values(0..=4))]
    pub forward_client_cert_details: i32,
    #[prost(message, optional, tag = "17")]
    pub set_current_client_cert_details: Option<SetCurrentClientCertDetails>,
    #[prost(message, repeated, tag = "23")]
    pub upgrade_configs: Vec<HcmUpgradeConfig>,
    #[prost(oneof = "hcm::RouteSpecifier", tags = "3, 4")]
    pub route_specifier: Option<hcm::RouteSpecifier>,
    /// 読むのは `headers_with_underscores_action` だけ（ほかの欄は、走査が 1 つずつ名前で警告する）
    #[prost(message, optional, tag = "35")]
    pub common_http_protocol_options: Option<HcmHttpProtocolOptions>,
}

/// `HttpConnectionManager.UpgradeConfig`。ルートの [`UpgradeConfig`] とは番号が違う（`enabled` はこちらが 3、ルートは 2。
/// B-1184）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct HcmUpgradeConfig {
    #[prost(string, tag = "1")]
    pub upgrade_type: String,
    /// upgrade の種類ごとのフィルタの鎖。veil は扱えないので、在れば設定を断る（在る事だけを見る）
    #[prost(message, repeated, tag = "2")]
    pub filters: Vec<Unparsed>,
    #[prost(message, optional, tag = "3")]
    pub enabled: Option<BoolValue>,
}

/// HCM の `common_http_protocol_options`。クラスタの側（[`CommonHttpProtocolOptions`]）と型を分ける: 同じ型にすると、
/// クラスタで読む欄が、HCM でも読んでいるように見える。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(1, "idle_timeout"))]
#[wire(warn(2, "max_headers_count"))]
#[wire(warn(3, "max_connection_duration"))]
#[wire(warn(4, "max_stream_duration"))]
#[wire(warn(6, "max_requests_per_connection"))]
#[wire(warn(7, "max_response_headers_kb"))]
#[wire(warn(8, "max_connection_duration_jitter"))]
pub struct HcmHttpProtocolOptions {
    /// 0 = ALLOW, 1 = REJECT_REQUEST, 2 = DROP_HEADER。安全上の設定なので、知らない値は断る
    #[prost(int32, tag = "5")]
    #[wire(values(0..=2), deny)]
    pub headers_with_underscores_action: i32,
}

pub mod hcm {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum RouteSpecifier {
        #[prost(message, tag = "3")]
        Rds(super::Rds),
        #[prost(message, tag = "4")]
        RouteConfig(super::RouteConfiguration),
    }
}

/// `envoy.type.v3.Percent`（0〜100 の double）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct Percent {
    #[prost(double, tag = "1")]
    pub value: f64,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, warn(3, "cert"), warn(6, "chain"))]
#[wire(warn(7, "format"))]
pub struct SetCurrentClientCertDetails {
    #[prost(message, optional, tag = "1")]
    pub subject: Option<BoolValue>,
    #[prost(bool, tag = "4")]
    pub dns: bool,
    #[prost(bool, tag = "5")]
    pub uri: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn, ignore(1, "config_source", "veil subscribes to routes over ADS"))]
pub struct Rds {
    #[prost(string, tag = "2")]
    pub route_config_name: String,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct HttpFilter {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "4")]
    pub typed_config: Option<Any>,
    /// ECDS（Istio の WasmPlugin）。`config_source` は ADS 固定なので読まない
    #[prost(message, optional, tag = "5")]
    pub config_discovery: Option<ExtensionConfigSource>,
    #[prost(bool, tag = "6")]
    pub is_optional: bool,
    #[prost(bool, tag = "7")]
    pub disabled: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(
    3,
    "apply_default_config_without_warming",
    "veil applies the default config until ECDS delivers"
))]
#[wire(ignore(4, "type_urls", "veil checks the type URL of what is delivered"))]
#[wire(ignore(1, "config_source", "veil subscribes to extension configs over ADS"))]
pub struct ExtensionConfigSource {
    #[prost(message, optional, tag = "2")]
    pub default_config: Option<Any>,
}

/// ECDS のリソース（`envoy.config.core.v3.TypedExtensionConfig`）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct TypedExtensionConfig {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "2")]
    pub typed_config: Option<Any>,
}

/// `envoy.extensions.filters.http.wasm.v3.Wasm`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct WasmFilter {
    #[prost(message, optional, tag = "1")]
    pub config: Option<WasmPluginConfig>,
}

/// `envoy.extensions.wasm.v3.PluginConfig`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse, warn(1, "name"), deny(6, "capability_restriction_config"))]
#[wire(warn(8, "reload_config"))]
#[wire(warn(9, "allow_on_headers_stop_iteration"))]
pub struct WasmPluginConfig {
    #[prost(string, tag = "2")]
    pub root_id: String,
    #[prost(message, optional, tag = "3")]
    pub vm_config: Option<WasmVmConfig>,
    #[prost(message, optional, tag = "4")]
    pub configuration: Option<Any>,
    #[prost(bool, tag = "5")]
    pub fail_open: bool,
    /// `envoy.extensions.wasm.v3.FailurePolicy`: 0 = UNSPECIFIED（`fail_open` に従う）, 1 = FAIL_RELOAD,
    /// 2 = FAIL_CLOSED, 3 = FAIL_OPEN
    #[prost(int32, tag = "7")]
    #[wire(values(0..=3))]
    pub failure_policy: i32,
}

/// `envoy.extensions.wasm.v3.VmConfig`
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(1, "vm_id", "veil does not share a VM between plugins"))]
#[wire(ignore(2, "runtime", "veil runs every module with its own engine"))]
#[wire(warn(4, "configuration"))]
#[wire(warn(7, "environment_variables"))]
#[wire(warn(5, "allow_precompiled"))]
#[wire(deny(6, "nack_on_code_cache_miss"))]
pub struct WasmVmConfig {
    #[prost(message, optional, tag = "3")]
    pub code: Option<AsyncDataSource>,
}

/// `envoy.config.core.v3.AsyncDataSource`（`remote` は pilot-agent がローカルのファイルに書き換えるので読まない）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(2, "remote"))]
pub struct AsyncDataSource {
    #[prost(message, optional, tag = "1")]
    pub local: Option<DataSource>,
}

/// `google.protobuf.StringValue` / `BytesValue`（Wasm の `configuration`）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct StringValue {
    #[prost(string, tag = "1")]
    pub value: String,
}
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct BytesValue {
    #[prost(bytes = "vec", tag = "1")]
    pub value: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(3, "downstream_idle_timeout"))]
#[wire(warn(4, "upstream_idle_timeout"))]
#[wire(warn(7, "max_connect_attempts"))]
#[wire(deny(9, "metadata_match"))]
#[wire(warn(11, "hash_policy"))]
#[wire(warn(13, "max_downstream_connection_duration"))]
#[wire(warn(14, "on_demand"))]
#[wire(warn(15, "access_log_flush_interval"))]
#[wire(warn(16, "flush_access_log_on_connected"))]
#[wire(warn(17, "access_log_options"))]
#[wire(warn(18, "backoff_options"))]
#[wire(deny(19, "proxy_protocol_tlvs"))]
#[wire(warn(20, "max_downstream_connection_duration_jitter_percentage"))]
#[wire(warn(21, "upstream_connect_mode"))]
#[wire(warn(22, "max_early_data_bytes"))]
#[wire(warn(23, "proxy_protocol_tlv_merge_policy"))]
#[wire(warn(24, "check_drain_close"))]
pub struct TcpProxy {
    #[prost(string, tag = "1")]
    pub stat_prefix: String,
    #[prost(message, repeated, tag = "5")]
    pub access_log: Vec<crate::mesh::accesslog::AccessLogProto>,
    #[prost(message, optional, tag = "8")]
    pub idle_timeout: Option<Duration>,
    #[prost(oneof = "tcp_proxy::ClusterSpecifier", tags = "2, 10")]
    pub cluster_specifier: Option<tcp_proxy::ClusterSpecifier>,
    /// HTTP/2 CONNECT のトンネル（ambient の HBONE）
    #[prost(message, optional, tag = "12")]
    pub tunneling_config: Option<tcp_proxy::TunnelingConfig>,
}

pub mod tcp_proxy {
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(warn, warn(3, "headers_to_add"))]
    #[wire(warn(4, "propagate_response_headers"))]
    #[wire(warn(5, "post_path"))]
    #[wire(warn(6, "propagate_response_trailers"))]
    #[wire(warn(7, "request_id_extension"))]
    #[wire(warn(8, "request_id_header"))]
    #[wire(warn(9, "request_id_metadata_key"))]
    #[wire(warn(10, "formatters"))]
    pub struct TunnelingConfig {
        #[prost(string, tag = "1")]
        pub hostname: String,
        #[prost(bool, tag = "2")]
        pub use_post: bool,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    pub struct WeightedCluster {
        #[prost(message, repeated, tag = "1")]
        pub clusters: Vec<ClusterWeight>,
    }
    #[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
    #[wire(refuse)]
    #[wire(deny(3, "metadata_match"))]
    pub struct ClusterWeight {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(uint32, tag = "2")]
        pub weight: u32,
    }
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum ClusterSpecifier {
        #[prost(string, tag = "2")]
        Cluster(String),
        #[prost(message, tag = "10")]
        WeightedClusters(WeightedCluster),
    }
}

// ---------------------------------------------------------------------------
// envoy.extensions.filters.http.fault.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(deny(3, "upstream_cluster"))]
#[wire(deny(5, "downstream_nodes"))]
#[wire(warn(6, "max_active_faults"))]
#[wire(warn(7, "response_rate_limit"))]
#[wire(ignore(8, "delay_percent_runtime", "veil has no runtime"))]
#[wire(ignore(9, "abort_percent_runtime", "veil has no runtime"))]
#[wire(ignore(10, "delay_duration_runtime", "veil has no runtime"))]
#[wire(ignore(11, "abort_http_status_runtime", "veil has no runtime"))]
#[wire(ignore(12, "max_active_faults_runtime", "veil has no runtime"))]
#[wire(ignore(13, "response_rate_limit_percent_runtime", "veil has no runtime"))]
#[wire(ignore(14, "abort_grpc_status_runtime", "veil has no runtime"))]
#[wire(ignore(15, "disable_downstream_cluster_stats", "statistics only"))]
#[wire(ignore(16, "filter_metadata", "observability metadata"))]
pub struct HttpFault {
    #[prost(message, optional, tag = "1")]
    pub delay: Option<FaultDelay>,
    #[prost(message, optional, tag = "2")]
    pub abort: Option<FaultAbort>,
    #[prost(message, repeated, tag = "4")]
    pub headers: Vec<HeaderMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct FaultDelay {
    #[prost(message, optional, tag = "4")]
    pub percentage: Option<FractionalPercent>,
    #[prost(message, optional, tag = "3")]
    pub fixed_delay: Option<Duration>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
pub struct FaultAbort {
    #[prost(message, optional, tag = "3")]
    pub percentage: Option<FractionalPercent>,
    #[prost(uint32, tag = "2")]
    pub http_status: u32,
    #[prost(uint32, tag = "5")]
    pub grpc_status: u32,
}

// ---------------------------------------------------------------------------
// envoy.extensions.transport_sockets.tls.v3
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore_default(3, "require_sni", deny))]
#[wire(deny(4, "session_ticket_keys"))]
#[wire(deny(5, "session_ticket_keys_sds_secret_config"))]
#[wire(warn(6, "session_timeout"))]
#[wire(warn(7, "disable_stateless_session_resumption"))]
#[wire(warn(8, "ocsp_staple_policy"))]
#[wire(warn(9, "full_scan_certs_on_sni_mismatch"))]
#[wire(warn(10, "disable_stateful_session_resumption"))]
pub struct DownstreamTlsContext {
    #[prost(message, optional, tag = "1")]
    pub common_tls_context: Option<CommonTlsContext>,
    #[prost(message, optional, tag = "2")]
    pub require_client_certificate: Option<BoolValue>,
    /// 真なら、`tls_params` のスイートの一覧が在っても、受け側はクライアントの順で選ぶ
    #[prost(bool, tag = "11")]
    pub prefer_client_ciphers: bool,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(warn(3, "allow_renegotiation"))]
#[wire(warn(4, "max_session_keys"))]
#[wire(warn(5, "enforce_rsa_key_usage"))]
#[wire(deny(6, "auto_host_sni"))]
pub struct UpstreamTlsContext {
    #[prost(message, optional, tag = "1")]
    pub common_tls_context: Option<CommonTlsContext>,
    #[prost(string, tag = "2")]
    pub sni: String,
    /// SNI の名前で証明書の SAN を検査する。効かせられない形では拒否する（B-1025）
    #[prost(bool, tag = "7")]
    pub auto_sni_san_validation: bool,
}

/// 検証の指定（`validation_context_type`）の種類を足した Envoy の版に上げるときは、`tls.proto` の oneof の番号と
/// 下の `tags` を比べる。無い番号は prost が捨てるので、「指定が無い」= 検証なしに見える（B-1025）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(2, "tls_certificates"))]
#[wire(deny(9, "tls_certificate_certificate_provider"))]
#[wire(deny(11, "tls_certificate_certificate_provider_instance"))]
#[wire(deny(14, "tls_certificate_provider_instance"))]
#[wire(warn(15, "key_log"))]
#[wire(deny(16, "custom_tls_certificate_selector"))]
pub struct CommonTlsContext {
    #[prost(message, optional, tag = "1")]
    pub tls_params: Option<TlsParameters>,
    #[prost(message, repeated, tag = "6")]
    pub tls_certificate_sds_secret_configs: Vec<SdsSecretConfig>,
    #[prost(string, repeated, tag = "4")]
    pub alpn_protocols: Vec<String>,
    #[prost(
        oneof = "common_tls_context::ValidationContextType",
        tags = "3, 7, 8, 10, 12"
    )]
    pub validation_context_type: Option<common_tls_context::ValidationContextType>,
    /// ハンドシェイクの処理を差し替える拡張。扱わないので、あれば拒否する（B-1025）
    #[prost(message, optional, tag = "13")]
    pub custom_handshaker: Option<Unparsed>,
}

/// TLS の版・暗号スイート・鍵交換の群の指定（B-1027）。ほかの欄は守れないので、在れば拒否する。`compliance_policies`
/// は絞りを強める指定なので `deny` で宣言し、当てた版を残さずに閉じる（宣言の無い番号は、当てた版が在れば残る）
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(6, "compliance_policies"))]
pub struct TlsParameters {
    /// `TlsProtocol`（0 = `TLS_AUTO`・1 = 1.0・2 = 1.1・3 = 1.2・4 = 1.3）。範囲の外の値は、ここで指摘せず
    /// `tls_restriction` が断る（指摘すると、当てた版が残る側になる）
    #[prost(int32, tag = "1")]
    #[wire(values(any, "checked in tls_restriction"))]
    pub tls_minimum_protocol_version: i32,
    #[prost(int32, tag = "2")]
    #[wire(values(any, "checked in tls_restriction"))]
    pub tls_maximum_protocol_version: i32,
    #[prost(string, repeated, tag = "3")]
    pub cipher_suites: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    pub ecdh_curves: Vec<String>,
    #[prost(string, repeated, tag = "5")]
    pub signature_algorithms: Vec<String>,
}

pub mod common_tls_context {
    #[derive(Clone, PartialEq, prost::Oneof, veil_macros::WireKnown)]
    pub enum ValidationContextType {
        #[prost(message, tag = "3")]
        ValidationContext(super::CertificateValidationContext),
        #[prost(message, tag = "7")]
        ValidationContextSdsSecretConfig(super::SdsSecretConfig),
        #[prost(message, tag = "8")]
        CombinedValidationContext(super::CombinedCertificateValidationContext),
        /// 証明書の提供者（10・12。廃止された形）。扱わないので拒否する（中身は見ない。B-1025）
        #[prost(message, tag = "10")]
        ValidationContextCertificateProvider(super::Unparsed),
        #[prost(message, tag = "12")]
        ValidationContextCertificateProviderInstance(super::Unparsed),
    }
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct CombinedCertificateValidationContext {
    #[prost(message, optional, tag = "1")]
    pub default_validation_context: Option<CertificateValidationContext>,
    #[prost(message, optional, tag = "2")]
    pub validation_context_sds_secret_config: Option<SdsSecretConfig>,
    /// 証明書の提供者（廃止された形）。扱わないので、あれば拒否する（B-1025）
    #[prost(message, optional, tag = "3")]
    pub validation_context_certificate_provider: Option<Unparsed>,
    #[prost(message, optional, tag = "4")]
    pub validation_context_certificate_provider_instance: Option<Unparsed>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
pub struct SdsSecretConfig {
    #[prost(string, tag = "1")]
    pub name: String,
    /// 秘密の取り方。読むのは `initial_fetch_timeout`（準備の判定で待つ上限。B-706）だけ
    #[prost(message, optional, tag = "2")]
    pub sds_config: Option<ConfigSource>,
}

/// `config.core.v3.ConfigSource` のうち `initial_fetch_timeout` だけ（取り方〈ADS・gRPC〉は読まない）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(ignore(
    2,
    "api_config_source",
    "veil fetches secrets from the SDS socket or over ADS"
))]
#[wire(ignore(3, "ads", "veil fetches these secrets over its ADS stream"))]
#[wire(ignore(6, "resource_api_version", "veil reads only v3"))]
#[wire(deny(1, "path"))]
#[wire(deny(5, "self"))]
#[wire(deny(7, "authorities"))]
#[wire(deny(8, "path_config_source"))]
pub struct ConfigSource {
    /// 最初の取得を待つ上限。無ければ 15 秒、0 は上限なし（Envoy の文書）
    #[prost(message, optional, tag = "4")]
    pub initial_fetch_timeout: Option<Duration>,
}

/// 検証を緩める欄（`allow_expired_certificate` = 8・`trust_chain_verification` = 10）は読まない: 期限と連鎖を検査し
/// 続けるだけで、緩くはならない（B-1025）。指定どおりには動かないので警告する（`suppress_client_ca_list` = 18 も）。
#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(warn(8, "allow_expired_certificate"))]
#[wire(warn(10, "trust_chain_verification"))]
#[wire(warn(18, "suppress_client_ca_list"))]
#[wire(ignore(19, "name", "a name for statistics only"))]
pub struct CertificateValidationContext {
    #[prost(message, optional, tag = "1")]
    pub trusted_ca: Option<DataSource>,
    /// 証明書のハッシュ・SPKI のピン留め。検査しないので、あれば拒否する（黙って捨てると検証が外れる。B-442）
    #[prost(string, repeated, tag = "2")]
    pub verify_certificate_hash: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    pub verify_certificate_spki: Vec<String>,
    /// 証明書の透明性（SCT）の要求。検査しないので、真なら拒否する（B-442）
    #[prost(message, optional, tag = "6")]
    pub require_signed_certificate_timestamp: Option<BoolValue>,
    /// 信頼アンカーの他の与え方（ディレクトリの監視・独自の検証器・証明書の提供者・システムのルート）。扱わないので、
    /// あれば拒否する（中身は見ないので空のメッセージとして読む。B-442）
    #[prost(message, optional, tag = "11")]
    pub watched_directory: Option<Unparsed>,
    #[prost(message, optional, tag = "12")]
    pub custom_validator_config: Option<Unparsed>,
    #[prost(message, optional, tag = "13")]
    pub ca_certificate_provider_instance: Option<Unparsed>,
    #[prost(message, optional, tag = "17")]
    pub system_root_certs: Option<Unparsed>,
    /// 失効リスト（PEM。F-377）。空の内容は失効リストなし。中身があれば、受けた証明書と上流の証明書の両方で
    /// 失効を検査する（B-323 までは検査せずに拒否していた）
    #[prost(message, optional, tag = "7")]
    pub crl: Option<DataSource>,
    /// 失効リストで葉の証明書だけを検査する（偽なら連鎖の全部。F-377）
    #[prost(bool, tag = "14")]
    pub only_verify_leaf_cert_crl: bool,
    /// 連鎖の長さの上限（葉を除き、信頼アンカーを含む）。webpki の上限より厳しい値は拒否する（B-1025）
    #[prost(message, optional, tag = "16")]
    pub max_verify_depth: Option<UInt32Value>,
    #[prost(message, repeated, tag = "9")]
    pub match_subject_alt_names: Vec<StringMatcher>,
    #[prost(message, repeated, tag = "15")]
    pub match_typed_subject_alt_names: Vec<SubjectAltNameMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "oid"))]
pub struct SubjectAltNameMatcher {
    /// 1 = EMAIL, 2 = DNS, 3 = URI, 4 = IP_ADDRESS, 5 = OTHER_NAME（照合できるのは 2 と 3 だけ）
    #[prost(int32, tag = "1")]
    #[wire(values(0..=5))]
    pub san_type: i32,
    #[prost(message, optional, tag = "2")]
    pub matcher: Option<StringMatcher>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "session_ticket_keys"))]
#[wire(deny(5, "generic_secret"))]
pub struct Secret {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "2")]
    pub tls_certificate: Option<TlsCertificate>,
    #[prost(message, optional, tag = "4")]
    pub validation_context: Option<CertificateValidationContext>,
}

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(refuse)]
#[wire(deny(3, "password"))]
#[wire(warn(4, "ocsp_staple"))]
#[wire(warn(5, "signed_certificate_timestamp"))]
#[wire(deny(6, "private_key_provider"))]
#[wire(warn(7, "watched_directory"))]
#[wire(deny(8, "pkcs12"))]
pub struct TlsCertificate {
    #[prost(message, optional, tag = "1")]
    pub certificate_chain: Option<DataSource>,
    #[prost(message, optional, tag = "2")]
    pub private_key: Option<DataSource>,
}

// ---------------------------------------------------------------------------
// type URL
// ---------------------------------------------------------------------------

pub const TYPE_LISTENER: &str = "type.googleapis.com/envoy.config.listener.v3.Listener";
pub const TYPE_CLUSTER: &str = "type.googleapis.com/envoy.config.cluster.v3.Cluster";
pub const TYPE_ROUTE: &str = "type.googleapis.com/envoy.config.route.v3.RouteConfiguration";
pub const TYPE_ENDPOINT: &str =
    "type.googleapis.com/envoy.config.endpoint.v3.ClusterLoadAssignment";
pub const TYPE_SECRET: &str =
    "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret";
pub const TYPE_ECDS: &str = "type.googleapis.com/envoy.config.core.v3.TypedExtensionConfig";

pub const T_HCM: &str = "type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager";
pub const T_TCP_PROXY: &str =
    "type.googleapis.com/envoy.extensions.filters.network.tcp_proxy.v3.TcpProxy";
pub const T_DOWNSTREAM_TLS: &str =
    "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext";
pub const T_UPSTREAM_TLS: &str =
    "type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext";
pub const T_METADATA_EXCHANGE: &str =
    "type.googleapis.com/envoy.tcp.metadataexchange.config.MetadataExchange";
/// waypoint の EDS のクラスタに istiod が足す、相手の観測のラベル（baggage）を読むフィルタ
/// （`upstream_hbone_peer_metadata`。istio 1.31.1 の `pilot/pkg/xds/filters/filters.go`）
// 受け口の側のネットワークフィルタ（[`T_PEER_METADATA_NETWORK`]）は、下流のデータの先頭に相手の情報を差し込み、クラスタの
// 側のこのフィルタがそれを取り除く組。veil はどちらも実行せず、組で読み飛ばす（片方だけを実行するとデータが壊れる）。
// 名前の部分一致でなく型 URL の全体で比べる（B-1238）
pub const T_PEER_METADATA_UPSTREAM: &str =
    "type.googleapis.com/envoy.extensions.network_filters.peer_metadata.UpstreamConfig";
/// waypoint の受け口の側の同じ組のフィルタ（Istio の `AMBIENT_ENABLE_BAGGAGE`）。欄は filter state の鍵の名前だけで、
/// 通す・断るを決めない
pub const T_PEER_METADATA_NETWORK: &str =
    "type.googleapis.com/envoy.extensions.network_filters.peer_metadata.Config";
// B-1254: 働きを変える欄が無ければ読み飛ばすフィルタの型
pub const T_MONGO_PROXY: &str =
    "type.googleapis.com/envoy.extensions.filters.network.mongo_proxy.v3.MongoProxy";
pub const T_GRPC_WEB: &str =
    "type.googleapis.com/envoy.extensions.filters.http.grpc_web.v3.GrpcWeb";
pub const T_DFP_HTTP: &str =
    "type.googleapis.com/envoy.extensions.filters.http.dynamic_forward_proxy.v3.FilterConfig";
pub const T_HTTP_PROTOCOL_OPTIONS: &str =
    "type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions";
pub const T_INTERNAL_UPSTREAM: &str =
    "type.googleapis.com/envoy.extensions.transport_sockets.internal_upstream.v3.InternalUpstreamTransport";
pub const T_IP_MATCHER: &str = "type.googleapis.com/xds.type.matcher.v3.IPMatcher";
pub const T_WASM: &str = "type.googleapis.com/envoy.extensions.filters.http.wasm.v3.Wasm";
pub const T_FAULT: &str = "type.googleapis.com/envoy.extensions.filters.http.fault.v3.HTTPFault";
pub const T_TYPED_STRUCT_UDPA: &str = "type.googleapis.com/udpa.type.v1.TypedStruct";
pub const T_TYPED_STRUCT_XDS: &str = "type.googleapis.com/xds.type.v3.TypedStruct";

/// `Any` を指定の型としてデコードする（型が違えば `None`）。読まない欄の走査はしない: 管理 API の表示（受けた時に
/// 走査済み）と試験だけが使う。制御プレーンから受けた物は `mesh::wire::decode_any` で読む（F-431）。
pub fn decode_any_raw<M: prost::Message + Default>(any: &Any, type_url: &str) -> Option<M> {
    if any.type_url != type_url {
        return None;
    }
    M::decode(any.value.as_slice()).ok()
}

/// WDS（Istio の workload discovery。`istio.workload.Workload` のうち送信元の特定に使う項目）。
pub const TYPE_WORKLOAD: &str = "type.googleapis.com/istio.workload.Workload";

#[derive(Clone, PartialEq, prost::Message, veil_macros::WireKnown)]
#[wire(warn)]
#[wire(warn(4, "network"))]
#[wire(warn(5, "tunnel_protocol"))]
#[wire(warn(8, "waypoint"))]
#[wire(warn(9, "node"))]
#[wire(warn(12, "workload_type"))]
#[wire(warn(14, "native_tunnel"))]
#[wire(warn(16, "authorization_policies"))]
#[wire(warn(17, "status"))]
#[wire(warn(19, "network_gateway"))]
#[wire(warn(21, "hostname"))]
#[wire(warn(22, "services"))]
#[wire(warn(23, "application_tunnel"))]
#[wire(warn(24, "locality"))]
#[wire(warn(25, "network_mode"))]
#[wire(warn(26, "extensions"))]
#[wire(warn(27, "capacity"))]
pub struct WdsWorkload {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub namespace: String,
    #[prost(bytes = "vec", repeated, tag = "3")]
    pub addresses: Vec<Vec<u8>>,
    #[prost(string, tag = "6")]
    pub trust_domain: String,
    #[prost(string, tag = "7")]
    pub service_account: String,
    #[prost(string, tag = "10")]
    pub canonical_name: String,
    #[prost(string, tag = "11")]
    pub canonical_revision: String,
    #[prost(string, tag = "13")]
    pub workload_name: String,
    #[prost(string, tag = "18")]
    pub cluster_id: String,
    #[prost(string, tag = "20")]
    pub uid: String,
}
